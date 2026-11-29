//! 播放引擎：用 rodio 播放 libresoda 解密后的本地文件。
//!
//! 设计：`OutputStream` 在 rodio 0.20 里是 `!Send`，所以**音频对象全部留在专属线程**，
//! UI 侧只通过命令通道操作、通过 `Arc<Mutex<PlaybackSnapshot>>` 读状态。
//!
//! 没有可用音频设备时**不 panic**：把错误写进快照，界面照常能跑（用户可能没接耳机）。

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use crate::models::TrackItem;

/// 播放器状态快照（UI 每帧读这个，加锁时间极短）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub track_id: String,
    pub title: String,
    pub playing: bool,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub volume: f32,
    /// 当前曲目**实际拉到的流**音质（例：`无损 871k`）。
    pub quality: String,
    /// 最近一次错误（设备不可用、解码失败…），UI 直接展示
    pub error: String,
    /// 当前曲目是否已播完（UI 据此自动切下一首）
    pub finished: bool,
    /// 播完序号：每播完一次 +1。UI 用它做「处理过了吗」的判断 ——
    /// 之前用 track_id 比较，遇到循环同一首或 id 重复就会漏切。
    pub finished_seq: u64,
    /// 最近一次音频线程刷新播放位置的时间点，供 60fps 歌词动画平滑外插。
    pub synced_at: Option<std::time::Instant>,
}

impl PlaybackSnapshot {
    /// 平滑插值后的当前播放秒数（播放中按 `synced_at` 连续推进，避免歌词逐字跳跃）。
    pub fn interpolated_position_seconds(&self) -> f64 {
        if !self.playing || self.finished {
            return self.position_seconds.max(0.0);
        }
        let elapsed = self
            .synced_at
            .map(|t| t.elapsed().as_secs_f64().clamp(0.0, 0.25))
            .unwrap_or(0.0);
        let pos = (self.position_seconds + elapsed).max(0.0);
        if self.duration_seconds > 0.0 {
            pos.min(self.duration_seconds)
        } else {
            pos
        }
    }

    /// 播放进度比例（0.0~1.0），时长未知时返回 0。
    pub fn progress_fraction(&self) -> f32 {
        if self.duration_seconds <= 0.0 {
            return 0.0;
        }
        (self.interpolated_position_seconds() / self.duration_seconds).clamp(0.0, 1.0) as f32
    }

    /// 当前播放位置 `mm:ss`。
    pub fn position_label(&self) -> String {
        format_seconds(self.position_seconds)
    }

    /// 总时长 `mm:ss`。
    pub fn duration_label(&self) -> String {
        format_seconds(self.duration_seconds)
    }

    /// `mm:ss / mm:ss` 形式的进度文案。
    pub fn progress_label(&self) -> String {
        format!("{} / {}", self.position_label(), self.duration_label())
    }
}

enum Command {
    Load {
        track: Box<TrackItem>,
        path: PathBuf,
        /// 这次实际拉到的流音质（显示用）
        quality: String,
    },
    Toggle,
    Play,
    Pause,
    Stop,
    SetVolume(f32),
    /// ReplayGain / 响度标准化增益，与用户音量独立。
    SetGain(f32),
    /// 曲目衔接策略。
    SetTransition {
        gapless: bool,
        crossfade_seconds: u32,
    },
    /// 跳转到指定秒数
    Seek(f64),
}

/// 播放引擎句柄（可以在任意线程调用，内部只有发命令与读快照）。
pub struct PlaybackEngine {
    tx: Sender<Command>,
    snapshot: Arc<Mutex<PlaybackSnapshot>>,
}

impl Default for PlaybackEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackEngine {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        let snapshot = Arc::new(Mutex::new(PlaybackSnapshot {
            volume: 1.0,
            ..Default::default()
        }));
        let state = snapshot.clone();
        let spawned = std::thread::Builder::new()
            .name("sodam-audio".to_string())
            .spawn(move || audio_thread(rx, state));
        if let Err(err) = spawned {
            if let Ok(mut snap) = snapshot.lock() {
                snap.error = format!("音频线程启动失败：{err}");
            }
        }
        Self { tx, snapshot }
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        self.snapshot
            .lock()
            .map(|snap| snap.clone())
            .unwrap_or_default()
    }

    /// 播放一个**已经下载并解密**到本地的文件。
    /// 装载并播放：`quality` 是这次实际拉到的流音质（显示用）。
    pub fn load(&self, track: TrackItem, path: PathBuf, quality: impl Into<String>) {
        let _ = self.tx.send(Command::Load {
            track: Box::new(track),
            path,
            quality: quality.into(),
        });
    }

    pub fn toggle(&self) {
        let _ = self.tx.send(Command::Toggle);
    }

    pub fn play(&self) {
        let _ = self.tx.send(Command::Play);
    }

    pub fn pause(&self) {
        let _ = self.tx.send(Command::Pause);
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop);
    }

    pub fn set_volume(&self, volume: f32) {
        let _ = self.tx.send(Command::SetVolume(volume.clamp(0.0, 1.0)));
    }

    pub fn set_gain(&self, gain: f32) {
        let _ = self.tx.send(Command::SetGain(gain.clamp(0.5, 2.0)));
    }

    pub fn set_transition(&self, gapless: bool, crossfade_seconds: u32) {
        let _ = self.tx.send(Command::SetTransition {
            gapless,
            crossfade_seconds: crossfade_seconds.min(8),
        });
    }

    /// 跳转到指定秒数（越界会被引擎裁剪到 [0, 时长]）。
    pub fn seek(&self, seconds: f64) {
        let _ = self.tx.send(Command::Seek(seconds.max(0.0)));
    }
}

fn set_error(state: &Arc<Mutex<PlaybackSnapshot>>, message: String) {
    if let Ok(mut snap) = state.lock() {
        snap.error = message;
        snap.playing = false;
    }
}

fn sync_progress(state: &Arc<Mutex<PlaybackSnapshot>>, player: &rodio::Player) {
    if let Ok(mut snap) = state.lock() {
        snap.position_seconds = player.get_pos().as_secs_f64();
        snap.playing = !player.is_paused() && !player.empty();
        snap.synced_at = Some(std::time::Instant::now());
    }
}

/// 探测系统默认输出设备的稳定 ID（`None` = 现在拿不到默认设备）。
fn probe_default_output_id() -> Option<String> {
    use rodio::cpal::traits::{DeviceTrait, HostTrait};
    let host = rodio::cpal::default_host();
    let device = host.default_output_device()?;
    device.id().ok().map(|id| id.to_string())
}

/// 默认输出设备轮询节流：播放线程 30ms 一个 tick，67 个 tick ≈ 2 秒。
const DEVICE_POLL_TICKS: u8 = 67;

/// 默认输出设备变化检测。
///
/// 初次探测为空（启动时没有设备）不算切换，避免启动瞬间误重建。
/// 探测失败（一瞬间拿不到默认设备）也不算切换，避免把正在播的歌打断。
struct DeviceWatcher {
    last: Option<String>,
    ticks: u8,
}

impl DeviceWatcher {
    fn new(initial: Option<String>) -> Self {
        Self {
            last: initial,
            ticks: 0,
        }
    }

    /// 每个 tick 调用一次；返回 `true` 表示默认设备确实换了。
    fn poll(&mut self, probe: &mut impl FnMut() -> Option<String>) -> bool {
        self.ticks = self.ticks.saturating_add(1);
        if self.ticks < DEVICE_POLL_TICKS {
            return false;
        }
        self.ticks = 0;
        let Some(current) = probe() else {
            return false;
        };
        let changed = match &self.last {
            Some(previous) => *previous != current,
            None => false,
        };
        self.last = Some(current);
        changed
    }
}

fn open_default_output() -> Result<rodio::MixerDeviceSink, rodio::DeviceSinkError> {
    rodio::DeviceSinkBuilder::open_default_sink()
}

fn audio_thread(rx: Receiver<Command>, state: Arc<Mutex<PlaybackSnapshot>>) {
    // 打不开输出设备就把错误记在快照里，后续命令照常消费（界面不崩）
    let mut output = match open_default_output() {
        Ok(device) => Some(device),
        Err(err) => {
            set_error(&state, format!("音频设备不可用：{err}"));
            None
        }
    };

    let mut player: Option<rodio::Player> = None;
    let mut current_path: Option<PathBuf> = None;
    let mut device_watcher = DeviceWatcher::new(probe_default_output_id());
    let mut fading_out: Option<(rodio::Player, std::time::Instant, std::time::Duration, f32)> =
        None;
    let mut gain = 1.0_f32;
    let mut gapless = true;
    let mut crossfade_seconds = 0_u32;
    // 当前曲目是否已经上报过「播完」；换曲时重置
    let mut finished_reported = false;
    loop {
        // 为什么要超时 recv：进度必须**持续**更新（UI 的进度条依赖它）。
        // 之前只在 play/pause 时同步一次，所以进度条永远停在 0。
        let command = match rx.recv_timeout(std::time::Duration::from_millis(30)) {
            Ok(command) => Some(command),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let update_crossfade = |player: &Option<rodio::Player>,
                                fading_out: &mut Option<(
            rodio::Player,
            std::time::Instant,
            std::time::Duration,
            f32,
        )>,
                                state: &Arc<Mutex<PlaybackSnapshot>>,
                                gain: f32| {
            let Some((old, started, duration, old_volume)) = fading_out.as_mut() else {
                return;
            };
            let elapsed = started.elapsed();
            let ratio = if duration.is_zero() {
                1.0
            } else {
                (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
            };
            let base = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
            old.set_volume(*old_volume * (1.0 - ratio));
            if let Some(current) = player {
                current.set_volume((base * gain * ratio).clamp(0.0, 2.0));
            }
            if ratio >= 1.0 {
                old.stop();
                *fading_out = None;
            }
        };

        let Some(command) = command else {
            update_crossfade(&player, &mut fading_out, &state, gain);
            if let Some(current) = &player {
                sync_progress(&state, current);
                // 播完：置 finished，UI 会据此自动切下一首
                if current.empty() && !finished_reported {
                    finished_reported = true;
                    if let Ok(mut snap) = state.lock() {
                        snap.playing = false;
                        snap.finished = true;
                        snap.finished_seq = snap.finished_seq.wrapping_add(1);
                        snap.synced_at = Some(std::time::Instant::now());
                    }
                }
            }
            // 设备切换放在「播完」判定之后，避免恰好播完时吞掉自动下一首。
            if device_watcher.poll(&mut probe_default_output_id) {
                if let Ok(new_device) = open_default_output() {
                    if let Some((old, _, _, _)) = fading_out.take() {
                        old.stop();
                    }
                    let resume = player.take().and_then(|current| {
                        let was_empty = current.empty();
                        let was_paused = current.is_paused();
                        let pos = current.get_pos();
                        current.stop();
                        if was_empty {
                            return None;
                        }
                        let path = current_path.as_ref()?;
                        let file = std::fs::File::open(path).ok()?;
                        let decoder = rodio::Decoder::new(std::io::BufReader::new(file)).ok()?;
                        Some((decoder, was_paused, pos))
                    });
                    if let Some((decoder, was_paused, pos)) = resume {
                        let new_player = rodio::Player::connect_new(new_device.mixer());
                        let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                        new_player.set_volume((volume * gain).clamp(0.0, 2.0));
                        new_player.append(decoder);
                        let _ = new_player.try_seek(pos);
                        if was_paused {
                            new_player.pause();
                        } else {
                            new_player.play();
                        }
                        sync_progress(&state, &new_player);
                        player = Some(new_player);
                    }
                    output = Some(new_device);
                }
            }
            continue;
        };
        match command {
            Command::Load {
                track,
                path,
                quality,
            } => {
                let previous = player.take();
                if output.is_none() {
                    match open_default_output() {
                        Ok(device) => output = Some(device),
                        Err(err) => {
                            if let Some(prev) = previous {
                                prev.stop();
                            }
                            set_error(&state, format!("音频设备不可用，无法播放：{err}"));
                            continue;
                        }
                    }
                }
                let Some(device) = &output else {
                    set_error(&state, "音频设备不可用，无法播放".to_string());
                    continue;
                };
                let file = match std::fs::File::open(&path) {
                    Ok(file) => file,
                    Err(err) => {
                        set_error(&state, format!("打开音频文件失败：{err}"));
                        continue;
                    }
                };
                let decoder = match rodio::Decoder::new(std::io::BufReader::new(file)) {
                    Ok(decoder) => decoder,
                    Err(err) => {
                        set_error(&state, format!("解码失败（文件可能未解密）：{err}"));
                        continue;
                    }
                };
                current_path = Some(path);
                let new_player = rodio::Player::connect_new(device.mixer());
                let volume = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                let effective = (volume * gain).clamp(0.0, 2.0);
                let do_crossfade = crossfade_seconds > 0
                    && previous.as_ref().is_some_and(|previous| !previous.empty());
                if do_crossfade {
                    new_player.set_volume(0.0);
                } else {
                    new_player.set_volume(effective);
                }
                new_player.append(decoder);
                // Gapless 模式：先让新 Player 接入 mixer，再停止旧 Player。
                new_player.play();
                if let Some(previous) = previous {
                    if do_crossfade {
                        fading_out = Some((
                            previous,
                            std::time::Instant::now(),
                            std::time::Duration::from_secs(u64::from(crossfade_seconds)),
                            effective,
                        ));
                    } else {
                        if gapless {
                            std::thread::yield_now();
                        }
                        previous.stop();
                    }
                }
                if let Ok(mut snap) = state.lock() {
                    snap.track_id = track.id.clone();
                    snap.title = track.title.clone();
                    snap.playing = true;
                    snap.position_seconds = 0.0;
                    snap.duration_seconds = track.duration_seconds.max(0) as f64;
                    snap.quality = quality.clone();
                    snap.error.clear();
                    snap.finished = false;
                    snap.synced_at = Some(std::time::Instant::now());
                    finished_reported = false;
                }
                player = Some(new_player);
            }
            Command::Toggle => {
                if let Some(current) = &player {
                    if current.is_paused() {
                        current.play();
                        if let Some((old, _, _, _)) = &fading_out {
                            old.play();
                        }
                    } else {
                        current.pause();
                        if let Some((old, _, _, _)) = &fading_out {
                            old.pause();
                        }
                    }
                    sync_progress(&state, current);
                } else {
                    set_error(&state, "还没有可播放的曲目".to_string());
                }
            }
            Command::Play => {
                if let Some(current) = &player {
                    current.play();
                    if let Some((old, _, _, _)) = &fading_out {
                        old.play();
                    }
                    sync_progress(&state, current);
                }
            }
            Command::Pause => {
                if let Some(current) = &player {
                    current.pause();
                    if let Some((old, _, _, _)) = &fading_out {
                        old.pause();
                    }
                    sync_progress(&state, current);
                }
            }
            Command::Stop => {
                current_path = None;
                if let Some(current) = player.take() {
                    current.stop();
                }
                if let Some((old, _, _, _)) = fading_out.take() {
                    old.stop();
                }
                if let Ok(mut snap) = state.lock() {
                    snap.playing = false;
                    snap.position_seconds = 0.0;
                    snap.synced_at = Some(std::time::Instant::now());
                }
            }
            Command::Seek(seconds) => {
                if let Some(current) = &player {
                    if current
                        .try_seek(std::time::Duration::from_secs_f64(seconds))
                        .is_ok()
                    {
                        // 跳转后进度要立刻反映出来（避免界面回跳）
                        if let Ok(mut snap) = state.lock() {
                            snap.position_seconds = seconds;
                            snap.synced_at = Some(std::time::Instant::now());
                        }
                    }
                }
            }
            Command::SetVolume(volume) => {
                if let Some(current) = &player {
                    current.set_volume((volume * gain).clamp(0.0, 2.0));
                }
                if let Ok(mut snap) = state.lock() {
                    snap.volume = volume;
                }
            }
            Command::SetGain(value) => {
                gain = value.clamp(0.5, 2.0);
                let base = state.lock().map(|snap| snap.volume).unwrap_or(1.0);
                if let Some(current) = &player {
                    current.set_volume((base * gain).clamp(0.0, 2.0));
                }
            }
            Command::SetTransition {
                gapless: enabled,
                crossfade_seconds: seconds,
            } => {
                gapless = enabled;
                crossfade_seconds = seconds.min(8);
            }
        }
        update_crossfade(&player, &mut fading_out, &state, gain);
        if let Some(current) = &player {
            sync_progress(&state, current);
        }
    }
}

/// 秒 → `mm:ss`。
fn format_seconds(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// 音频缓存目录。
pub fn cache_dir() -> std::path::PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sodam")
        .join("audio")
}

pub fn lyrics_cache_dir() -> std::path::PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sodam")
        .join("lyrics")
}

/// 支持的本地音频缓存扩展名（汽水为 m4a，咪咕为 flac/mp3）。
pub const AUDIO_CACHE_EXTS: &[&str] = &["m4a", "flac", "mp3"];

/// 判断路径是否为受支持的音频缓存文件。
pub fn is_audio_cache_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            AUDIO_CACHE_EXTS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// 从缓存文件名中提取曲目 id。
///
/// 正常文件名为 `<track-id>-<quality>.<ext>`。优先匹配已知音质后缀，
/// 兼容 track id 自身包含 `-` 的情况。
fn cache_track_id(path: &std::path::Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    for tag in [
        "zq24", "lossless", "highest", "medium", "low", "best", "auto",
    ] {
        let suffix = format!("-{tag}");
        if let Some(id) = stem.strip_suffix(&suffix) {
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    stem.rsplit_once('-')
        .map(|(id, _)| id.to_string())
        .filter(|id| !id.is_empty())
}

fn access_path(audio_path: &std::path::Path) -> std::path::PathBuf {
    audio_path.with_extension("access")
}

/// 标记一个播放缓存刚刚被实际使用。
///
/// 不修改音频文件本身，避免播放器打开文件时额外触碰内容；LRU 时间单独放在
/// 很小的 `.access` 边车里。
pub fn touch_audio_cache(audio_path: &std::path::Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let _ = std::fs::write(access_path(audio_path), now.to_string());
}

/// 当前播放音质档位下的有效缓存 id。
///
/// 同时检查 `.quality` 边车记录的字节数，避免截断文件被 UI 标成“已准备”。
pub fn cached_audio_ids_for_quality(quality: &str) -> std::collections::HashSet<String> {
    let tag = {
        let value = quality.trim().to_ascii_lowercase();
        if value.is_empty() {
            "auto".to_string()
        } else {
            value
        }
    };
    let suffix = format!("-{tag}");
    let Ok(entries) = std::fs::read_dir(cache_dir()) else {
        return std::collections::HashSet::new();
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_audio_cache_file(&path) {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            let track_id = stem.strip_suffix(&suffix)?;
            if track_id.is_empty() {
                return None;
            }
            let actual = std::fs::metadata(&path).ok()?.len();
            if actual == 0 {
                return None;
            }
            let quality_path = path.with_extension("quality");
            let text = std::fs::read_to_string(quality_path).ok()?;
            let mut fields = text.split('\t');
            let label = fields.next()?.trim();
            let expected = fields.next()?.trim().parse::<u64>().ok()?;
            (expected == actual && !label.is_empty()).then(|| track_id.to_string())
        })
        .collect()
}

/// 当前所有完整音频缓存对应的曲目 id。
///
/// 这是同步扫盘函数，UI 应在后台线程调用后保存快照。
pub fn cached_audio_ids() -> std::collections::HashSet<String> {
    let Ok(entries) = std::fs::read_dir(cache_dir()) else {
        return std::collections::HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            is_audio_cache_file(&path)
                .then(|| cache_track_id(&path))
                .flatten()
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheTrimResult {
    pub removed_assets: usize,
    pub removed_bytes: u64,
    pub remaining_bytes: u64,
}

#[derive(Debug)]
struct CacheAsset {
    audio: std::path::PathBuf,
    quality: std::path::PathBuf,
    access: std::path::PathBuf,
    track_id: String,
    bytes: u64,
    last_used: u64,
}

fn file_bytes(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn asset_last_used(audio: &std::path::Path, access: &std::path::Path) -> u64 {
    std::fs::read_to_string(access)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .or_else(|| {
            std::fs::metadata(audio)
                .ok()?
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|value| value.as_secs())
        })
        .unwrap_or(0)
}

fn file_modified_secs(path: &std::path::Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_secs())
        .unwrap_or(0)
}

fn collect_cover_files(dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, u64, u128)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|value| value.as_nanos())
                .unwrap_or(0);
            out.push((path, meta.len(), modified));
        } else if meta.is_dir() {
            collect_cover_files(&path, out);
        }
    }
}

fn clean_stale_parts_and_orphans(audio_dir: &std::path::Path, result: &mut CacheTrimResult) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let Ok(entries) = std::fs::read_dir(audio_dir) else {
        return;
    };

    let mut audio_stems = std::collections::HashSet::new();
    let mut sidecars = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if is_audio_cache_file(&path) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                audio_stems.insert(stem.to_string());
            }
            continue;
        }
        if ext == "part" {
            let age = now.saturating_sub(file_modified_secs(&path));
            if age > 900 {
                let bytes = file_bytes(&path);
                if std::fs::remove_file(&path).is_ok() {
                    result.removed_assets += 1;
                    result.removed_bytes = result.removed_bytes.saturating_add(bytes);
                }
            }
            continue;
        }
        if ext == "quality" || ext == "access" {
            sidecars.push(path);
        }
    }

    for sidecar in sidecars {
        let stem = sidecar
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if !audio_stems.contains(stem) {
            let bytes = file_bytes(&sidecar);
            if std::fs::remove_file(&sidecar).is_ok() {
                result.removed_bytes = result.removed_bytes.saturating_add(bytes);
            }
        }
    }
}

fn trim_cache_dirs(
    audio_dir: &std::path::Path,
    cover_dir: &std::path::Path,
    max_bytes: u64,
    protected_ids: &std::collections::HashSet<String>,
) -> CacheTrimResult {
    if max_bytes == 0 {
        let audio_bytes = dir_usage(audio_dir).0;
        let cover_bytes = dir_usage(cover_dir).0;
        return CacheTrimResult {
            remaining_bytes: audio_bytes.saturating_add(cover_bytes),
            ..Default::default()
        };
    }

    let mut result = CacheTrimResult::default();
    clean_stale_parts_and_orphans(audio_dir, &mut result);

    // 1. 先按修改时间滚动清理超额专辑封面缓存（保留最近访问/加载的封面）。
    let cover_cap = if max_bytes >= 128 * 1024 * 1024 {
        (max_bytes / 10).clamp(64 * 1024 * 1024, 384 * 1024 * 1024)
    } else {
        (max_bytes / 5).max(1)
    };
    let mut covers = Vec::new();
    collect_cover_files(cover_dir, &mut covers);
    let mut cover_total: u64 = covers.iter().map(|(_, len, _)| *len).sum();
    if cover_total > cover_cap {
        let cover_target = cover_cap.saturating_mul(90) / 100;
        covers.sort_by_key(|(_, _, modified)| *modified);
        for (path, len, _) in covers {
            if cover_total <= cover_target {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                cover_total = cover_total.saturating_sub(len);
                result.removed_assets += 1;
                result.removed_bytes = result.removed_bytes.saturating_add(len);
            }
        }
    }

    // 2. 从总上限中扣除封面占用后，计算音频缓存硬上限，并以 92% 水位线滚动清理最久未用缓存。
    let audio_ceiling = max_bytes.saturating_sub(cover_total);
    let mut audio_dir_total = dir_usage(audio_dir).0;

    let mut assets = Vec::new();
    if let Ok(entries) = std::fs::read_dir(audio_dir) {
        for entry in entries.flatten() {
            let audio = entry.path();
            if !is_audio_cache_file(&audio) {
                continue;
            }
            let Some(track_id) = cache_track_id(&audio) else {
                continue;
            };
            let quality = audio.with_extension("quality");
            let access = access_path(&audio);
            let bytes = file_bytes(&audio) + file_bytes(&quality) + file_bytes(&access);
            assets.push(CacheAsset {
                last_used: asset_last_used(&audio, &access),
                audio,
                quality,
                access,
                track_id,
                bytes,
            });
        }
    }

    if audio_dir_total > audio_ceiling {
        let audio_target = audio_ceiling.saturating_mul(92) / 100;
        assets.sort_by_key(|asset| asset.last_used);
        for asset in assets {
            if audio_dir_total <= audio_target {
                break;
            }
            if protected_ids.contains(&asset.track_id) {
                continue;
            }

            let removed_audio = std::fs::remove_file(&asset.audio).is_ok();
            let _ = std::fs::remove_file(&asset.quality);
            let _ = std::fs::remove_file(&asset.access);
            if removed_audio {
                result.removed_assets += 1;
                result.removed_bytes = result.removed_bytes.saturating_add(asset.bytes);
                audio_dir_total = audio_dir_total.saturating_sub(asset.bytes);
            }
        }
    }

    result.remaining_bytes = audio_dir_total.saturating_add(cover_total);
    result
}

/// 按最近使用顺序把**播放缓存 + 封面缓存总占用**滚动裁剪到给定上限以内。
///
/// 下载目录与播放缓存完全分离，所以这里不会删除用户主动下载的歌曲。
/// `protected_ids` 用于保护正在播放、加载或预取的曲目。
pub fn trim_audio_cache(
    max_bytes: u64,
    protected_ids: &std::collections::HashSet<String>,
) -> CacheTrimResult {
    trim_cache_dirs(&cache_dir(), &cover_cache_dir(), max_bytes, protected_ids)
}

/// 封面缓存目录。
pub fn cover_cache_dir() -> std::path::PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("sodam")
        .join("covers")
}

/// 目录占用：**递归**统计（字节数，文件数）。
///
/// 封面缩略图在 `covers/`，原图在 `covers/original/` 子目录 ——
/// 只看顶层会把整个子目录漏掉（实测踩过：字节/张数都偏小）。
fn dir_usage(dir: &std::path::Path) -> (u64, usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut bytes = 0u64;
    let mut files = 0usize;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            bytes += meta.len();
            files += 1;
        } else if meta.is_dir() {
            let (sub_bytes, sub_files) = dir_usage(&entry.path());
            bytes += sub_bytes;
            files += sub_files;
        }
    }
    (bytes, files)
}

/// 顶层目录里指定扩展名的文件数。
#[cfg(test)]
fn count_extension(dir: &std::path::Path, extension: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().map(|ext| ext == extension) == Some(true))
        .count()
}

fn count_audio_files(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| is_audio_cache_file(&entry.path()))
        .count()
}

/// 缓存统计：(音频字节, 歌曲数, 封面字节, 封面张数)。
///
/// * 字节数含**全部**文件（`.m4a` / `.flac` / `.mp3` / `.quality` / `.access` 边车 /
///   下载中的 `.part` / 封面原图子目录）；
/// * 「歌曲数」只数音频缓存文件：边车和临时文件不是歌，全算会把数量翻倍（踩过）；
/// * 「封面张数」数全部图片缓存文件（含原图）。
///
/// 注意：这是同步扫盘，别在渲染路径里每帧调 —— 调用方应后台执行并缓存结果。
pub fn cache_stats() -> (u64, usize, u64, usize) {
    let (audio_bytes, _) = dir_usage(&cache_dir());
    let songs = count_audio_files(&cache_dir());
    let (cover_bytes, cover_files) = dir_usage(&cover_cache_dir());
    (audio_bytes, songs, cover_bytes, cover_files)
}

/// 清空缓存（音频 + 封面 + 歌词，含 original 子目录），返回删除的文件数。
pub fn clear_cache() -> usize {
    let mut removed = 0usize;
    for dir in [cache_dir(), cover_cache_dir(), lyrics_cache_dir()] {
        let (_, files) = dir_usage(&dir);
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed += files;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_label_formats() {
        let snap = PlaybackSnapshot {
            position_seconds: 65.4,
            duration_seconds: 236.6,
            ..Default::default()
        };
        assert_eq!(snap.progress_label(), "01:05 / 03:56");
    }

    #[test]
    fn engine_starts_without_audio_device_and_reports_state() {
        // 没有音频设备时也应该能创建引擎（错误写进快照，不 panic）
        let engine = PlaybackEngine::new();
        let snap = engine.snapshot();
        assert_eq!(snap.volume, 1.0);
        assert!(!snap.playing);
    }

    #[test]
    fn cache_track_id_handles_quality_suffixes() {
        assert_eq!(
            cache_track_id(std::path::Path::new("123-lossless.m4a")).as_deref(),
            Some("123")
        );
        assert_eq!(
            cache_track_id(std::path::Path::new("abc-def-highest.m4a")).as_deref(),
            Some("abc-def")
        );
    }

    #[test]
    fn dir_usage_and_count_extension_classify_files_correctly() {
        let dir = std::env::temp_dir().join(format!("sodam-cache-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("original")).expect("mkdir");
        std::fs::write(dir.join("a.m4a"), [0u8; 100]).expect("m4a");
        std::fs::write(dir.join("a.quality"), b"lossless\t100").expect("sidecar");
        std::fs::write(dir.join("b.part"), [0u8; 50]).expect("part");
        std::fs::write(dir.join("original/full.img"), [0u8; 25]).expect("cover");

        // 字节：递归含子目录，全部文件都算（100 + 12 + 50 + 25）
        let (bytes, files) = dir_usage(&dir);
        assert_eq!(bytes, 187, "应含子目录与边车/part");
        assert_eq!(files, 4);
        // 歌曲数：只数 .m4a（边车/part 不算歌）
        assert_eq!(count_extension(&dir, "m4a"), 1);
        assert_eq!(count_extension(&dir, "img"), 0, "只看顶层");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interpolated_position_advances_only_when_playing() {
        let now = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(80))
            .unwrap();
        let playing = PlaybackSnapshot {
            playing: true,
            position_seconds: 10.0,
            duration_seconds: 120.0,
            synced_at: Some(now),
            ..Default::default()
        };
        let interp = playing.interpolated_position_seconds();
        assert!((10.07..=10.30).contains(&interp), "interp={interp}");

        let paused = PlaybackSnapshot {
            playing: false,
            ..playing
        };
        assert_eq!(paused.interpolated_position_seconds(), 10.0);
    }

    #[test]
    fn trim_cache_dirs_accounts_for_covers_and_rolls_oldest_entries() {
        let root = std::env::temp_dir().join(format!(
            "sodam-rolling-trim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let audio_dir = root.join("audio");
        let cover_dir = root.join("covers");
        std::fs::create_dir_all(&audio_dir).expect("mkdir audio");
        std::fs::create_dir_all(&cover_dir).expect("mkdir cover");

        // 总上限设为 800 字节；封面先占 340 字节（超过 cover_cap = 160），音频占 900 字节
        std::fs::write(cover_dir.join("old.jpg"), [1u8; 200]).expect("old cover");
        std::thread::sleep(std::time::Duration::from_millis(15));
        std::fs::write(cover_dir.join("new.jpg"), [2u8; 140]).expect("new cover");

        for (id, used, payload) in [
            ("t1", 10u64, 300usize),
            ("t2", 20u64, 300usize),
            ("t3", 30u64, 300usize),
        ] {
            let p = audio_dir.join(format!("{id}-lossless.flac"));
            std::fs::write(&p, vec![9u8; payload]).expect("audio");
            std::fs::write(p.with_extension("quality"), b"FLAC\t300").expect("q");
            std::fs::write(p.with_extension("access"), used.to_string()).expect("a");
        }
        // 遗留孤立 sidecar
        std::fs::write(audio_dir.join("orphan-lossless.quality"), b"orphan").expect("orphan");

        let mut protected = std::collections::HashSet::new();
        protected.insert("t3".to_string());

        let res = trim_cache_dirs(&audio_dir, &cover_dir, 800, &protected);
        assert!(res.removed_assets >= 2);
        assert!(
            res.remaining_bytes <= 800,
            "remaining={} should fit max_bytes=800",
            res.remaining_bytes
        );
        // 最早使用的 t1 与较旧的封面被优先滚动淘汰，受保护的 t3 与较新的封面保留
        assert!(!audio_dir.join("t1-lossless.flac").exists());
        assert!(audio_dir.join("t3-lossless.flac").exists());
        assert!(!cover_dir.join("old.jpg").exists());
        assert!(cover_dir.join("new.jpg").exists());
        assert!(!audio_dir.join("orphan-lossless.quality").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn advance_watcher(
        watcher: &mut DeviceWatcher,
        probe: &mut impl FnMut() -> Option<String>,
    ) -> Vec<bool> {
        (0..DEVICE_POLL_TICKS)
            .map(|_| watcher.poll(probe))
            .collect()
    }

    #[test]
    fn device_watcher_throttles_and_reports_single_change() {
        let device: std::rc::Rc<std::cell::RefCell<Option<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Some("dev:speaker".to_string())));
        let mut watcher = DeviceWatcher::new(device.borrow().clone());
        let mut probe = || device.borrow().clone();

        // 设备未变：一轮完整节流周期不触发
        assert!(advance_watcher(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 切换到耳机：该轮只在满 DEVICE_POLL_TICKS 时上报一次
        *device.borrow_mut() = Some("dev:usb-dac".to_string());
        let results = advance_watcher(&mut watcher, &mut probe);
        assert_eq!(results.iter().filter(|changed| **changed).count(), 1);
        assert!(results[usize::from(DEVICE_POLL_TICKS) - 1]);

        // 下一轮继续稳定：不再重复触发
        assert!(advance_watcher(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));
    }

    #[test]
    fn device_watcher_ignores_unknown_start_and_transient_failures() {
        let device: std::rc::Rc<std::cell::RefCell<Option<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let mut watcher = DeviceWatcher::new(None);
        let mut probe = || device.borrow().clone();

        // 启动无设备后首次发现设备：只采纳，不触发切换
        *device.borrow_mut() = Some("dev:builtin".to_string());
        assert!(advance_watcher(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 瞬时探测失败：不触发
        *device.borrow_mut() = None;
        assert!(advance_watcher(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 恢复原设备：不触发
        *device.borrow_mut() = Some("dev:builtin".to_string());
        assert!(advance_watcher(&mut watcher, &mut probe)
            .iter()
            .all(|changed| !changed));

        // 换到新设备：触发一次
        *device.borrow_mut() = Some("dev:headphones".to_string());
        assert_eq!(
            advance_watcher(&mut watcher, &mut probe)
                .iter()
                .filter(|changed| **changed)
                .count(),
            1
        );
    }
}
