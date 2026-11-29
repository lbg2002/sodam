//! 应用配置（`~/.config/sodam/config.json`）。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 与 libresoda / libmssdk 对接需要的全部设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 签名服务地址（libmssdk 的 `/sign`，VIP 整曲必需）。
    pub signer_url: String,
    /// 签名服务 token（`Authorization: Bearer`）；v0.2.0 非回环绑定必须配置。
    pub signer_token: String,
    /// 登录 Cookie（扫码登录成功后写入）。
    pub cookie: String,
    /// 设备指纹：与签名器约定一致；libmssdk v0.2.0 起从服务端 identity.json 或本地 config 命令查看。
    pub device_id: String,
    pub iid: String,
    pub fp: String,
    /// 扫码登录设备身份，与音乐取流签名设备分离并跨登录持久化。
    pub login_device_id: String,
    pub login_install_id: String,
    /// 播放音质偏好：`best` / `lossless` / `highest` / `medium` / `low`。
    pub quality: String,
    /// 下载音质：`follow` / `lossless` / `highest` / `medium` / `low`。
    pub download_quality: String,
    /// 下载格式：`source` / `mp3` / `flac`。
    pub download_format: String,
    /// 自定义下载目录；空 = 系统音乐目录下的 `SodaM Downloads`。
    pub download_dir: String,
    /// 歌词字号（px）。
    pub lyrics_font_size: u32,
    /// 歌词行高（px）。
    pub lyrics_line_height: u32,
    /// 歌词时间偏移（毫秒）；正值表示歌词更晚出现。
    pub lyrics_offset_ms: i64,
    /// 智能预加载前方曲目数；0 = 关闭。固定模式使用。
    pub prefetch_count: usize,
    /// 预加载并行下载数；过高会增加网络波动和签名服务压力。
    pub prefetch_concurrency: usize,
    /// 单次音频连接与读取超时（秒）。
    pub audio_download_timeout_seconds: u32,
    /// 是否启用自适应预加载。
    pub prefetch_adaptive: bool,
    /// 自适应预加载目标时长（分钟）。
    pub prefetch_minutes: u32,
    /// 离线模式：只播放当前音质档位已有的本地缓存。
    pub offline_mode: bool,
    /// 播放缓存上限（GB）；0 = 不限制。
    pub cache_limit_gb: u64,
    /// 切歌系统通知。
    pub system_notifications: bool,
    /// 音频输出设备名；空 = 系统默认。
    pub audio_output_device: String,
    /// 自动响度标准化（ReplayGain-style / AGC）。
    pub normalize_volume: bool,
    /// 无缝衔接：提前准备下一首并尽量缩短曲目边界空白。
    pub gapless_playback: bool,
    /// Crossfade 时长（秒）；0 = 关闭。
    pub crossfade_seconds: u32,
    /// 启动时延迟加载非首屏内容。
    pub lazy_startup: bool,
    /// 播放栏低于该宽度时折叠次要功能。
    pub player_bar_compact_width: u32,
    /// 应用界面基础字号（px）；所有常规界面字号按该值成比例缩放。
    pub ui_font_size: u32,
    /// 桌面歌词：单行模式。
    pub desktop_lyrics_single_line: bool,
    /// 桌面歌词：始终置顶。
    pub desktop_lyrics_always_on_top: bool,
    /// 桌面歌词：锁定位置。
    pub desktop_lyrics_locked: bool,
    /// 桌面歌词：鼠标穿透（Linux 下由窗口后端能力决定）。
    pub desktop_lyrics_click_through: bool,
    /// 桌面歌词背景透明度 0~100。
    pub desktop_lyrics_opacity: u8,
    /// 桌面歌词独立字号（px）。
    pub desktop_lyrics_font_size: u32,
    /// 桌面歌词颜色：accent / text。
    pub desktop_lyrics_color: String,
    /// 桌面歌词对齐：left / center / right。
    pub desktop_lyrics_align: String,
    /// Ubuntu / GNOME 顶栏歌词开关。其他平台会忽略该设置。
    pub panel_lyrics_enabled: bool,
    /// GNOME 顶栏歌词位置：center-replace / left / center-left / center-right / right。
    pub panel_lyrics_position: String,
    /// GNOME 顶栏歌词颜色：accent / text / white。默认 accent，跟随当前歌曲主题色。
    pub panel_lyrics_color: String,
    /// GNOME 顶栏展示形态：island（灵动岛） / lyrics（纯歌词）。
    pub panel_lyrics_style: String,
    /// 迷你播放器记忆窗口坐标/尺寸；0 表示使用默认。
    pub mini_x: f32,
    pub mini_y: f32,
    pub mini_w: f32,
    pub mini_h: f32,
    /// 桌面歌词窗口记忆坐标/尺寸；0 表示使用默认。
    pub desktop_lyrics_x: f32,
    pub desktop_lyrics_y: f32,
    pub desktop_lyrics_w: f32,
    pub desktop_lyrics_h: f32,
    /// 窗口显示模式：`normal` / `half` / `fullscreen` / `compact`。
    pub window_mode: String,
    /// 播放页子视图模式：`split` / `lyrics` / `queue`。
    pub playback_view_mode: String,
    /// 内容列表/卡片密度：`card` / `list` / `compact`。
    pub content_density: String,
    /// 歌词字体族：`sans`（Noto Sans CJK） / `serif`（宋韵衬线） / `mono`。
    pub lyrics_font_family: String,
    /// 主播放页歌词对齐：`left` / `center` / `right`。
    pub lyrics_align: String,
    /// 底部播放栏内联歌词预览开关。
    pub bottom_lyrics_enabled: bool,
    /// 降低动画强度（低性能设备或偏好安静体验时启用）。
    pub reduced_motion: bool,
    /// 左侧导航栏是否手动收起为紧凑图标轨。
    pub sidebar_collapsed: bool,
    /// 是否根据当前专辑封面提取主色并动态晕染界面与沉浸舞台。
    pub dynamic_cover_color: bool,
    /// 界面主题：`daimo`（黛墨夜色） / `qingci`（宋韵青瓷） / `danqing`（丹青山水） / `zhusha`（朱砂金） / `zhuying`（竹影清风） / `dark` / `light`；空 = 跟随系统偏好。
    pub theme: String,
    /// 全屏沉浸模式样式：`vinyl`（黑胶唱片） / `cover`（经典封面） / `lyrics`（纯享歌词）。
    pub immersive_style: String,
    /// 黑胶沉浸模式下是否开启唱片旋转与唱针入轨动画。
    pub immersive_vinyl_spin: bool,
    /// 全屏沉浸模式下是否固定显示顶部与底部控制栏（不自动收起）。
    pub immersive_pin_controls: bool,
    /// 界面语言：`zh` / `en`；空或 `auto` = 跟随系统语言。
    pub language: String,
    /// 当前音乐源：`soda`（汽水音乐） / `migu`（咪咕音乐）。
    pub music_provider: String,
    /// 咪咕音乐登录凭证（`pacmtoken` 或完整浏览器 `Cookie`）。
    pub migu_cookie: String,
    /// 咪咕音乐客户端设备标识（UUIDv4）。
    pub migu_device_id: String,
}

pub const DEFAULT_SIGNER_URL: &str = "https://signer.lingchuanbio.com/sign";
const PREVIOUS_SIGNER_URL: &str = "http://103.236.75.83:8899/sign";
pub const DEFAULT_SIGNER_TOKEN: &str = "b356ad402bc31ee9e5a99cfdbf41eaa39961a562251c3359";
/// 内置社区公共签名服务（issue #321 楼主提供）。
pub const BUILTIN_COMMUNITY_SIGNER_URL: &str = "https://signer.xxx91n.com/sign";
pub const BUILTIN_COMMUNITY_SIGNER_TOKEN: &str = "79a91f8685c343e2cc6ade18ada6ccaadcd17578cf1cea59";
const LEGACY_SIGNER_URL: &str = "http://222.186.10.201:8921/sign";
const LEGACY_SIGNER_TOKEN: &str = "05f8089b8c5f60c63f2a6dcfe1028d28ee2725a504f3e59b";

impl Default for Settings {
    fn default() -> Self {
        Self {
            signer_url: DEFAULT_SIGNER_URL.to_string(),
            signer_token: DEFAULT_SIGNER_TOKEN.to_string(),
            cookie: String::new(),
            device_id: String::new(),
            iid: String::new(),
            fp: String::new(),
            login_device_id: String::new(),
            login_install_id: String::new(),
            quality: String::new(),
            download_quality: "follow".to_string(),
            download_format: "source".to_string(),
            download_dir: String::new(),
            lyrics_font_size: 18,
            lyrics_line_height: 32,
            lyrics_offset_ms: 0,
            prefetch_count: 3,
            prefetch_concurrency: 2,
            audio_download_timeout_seconds: 90,
            prefetch_adaptive: true,
            prefetch_minutes: 12,
            offline_mode: false,
            cache_limit_gb: 3,
            system_notifications: true,
            audio_output_device: String::new(),
            normalize_volume: false,
            gapless_playback: true,
            crossfade_seconds: 0,
            lazy_startup: true,
            player_bar_compact_width: 900,
            ui_font_size: 14,
            desktop_lyrics_single_line: false,
            desktop_lyrics_always_on_top: true,
            desktop_lyrics_locked: false,
            desktop_lyrics_click_through: false,
            desktop_lyrics_opacity: 86,
            desktop_lyrics_font_size: 30,
            desktop_lyrics_color: "accent".to_string(),
            desktop_lyrics_align: "center".to_string(),
            panel_lyrics_enabled: true,
            panel_lyrics_position: "center-replace".to_string(),
            panel_lyrics_color: "accent".to_string(),
            panel_lyrics_style: "island".to_string(),
            mini_x: 0.0,
            mini_y: 0.0,
            mini_w: 420.0,
            mini_h: 148.0,
            desktop_lyrics_x: 0.0,
            desktop_lyrics_y: 0.0,
            desktop_lyrics_w: 760.0,
            desktop_lyrics_h: 150.0,
            window_mode: "normal".to_string(),
            playback_view_mode: "split".to_string(),
            content_density: "list".to_string(),
            lyrics_font_family: "sans".to_string(),
            lyrics_align: "center".to_string(),
            bottom_lyrics_enabled: false,
            reduced_motion: false,
            sidebar_collapsed: false,
            dynamic_cover_color: true,
            theme: String::new(),
            immersive_style: "vinyl".to_string(),
            immersive_vinyl_spin: true,
            immersive_pin_controls: false,
            language: String::new(),
            music_provider: "soda".to_string(),
            migu_cookie: String::new(),
            migu_device_id: String::new(),
        }
    }
}

impl Settings {
    /// 为没有导入过设备身份的旧配置生成一个稳定的本地身份。
    ///
    /// VIP App 取流需要 device_id/iid/fp；旧版本只保存了 Cookie，导致
    /// 账号能登录但取流只能拿到试听。生成后由应用保存到配置，后续请求保持一致。
    pub fn ensure_device_identity(&mut self) -> bool {
        let mut changed = false;
        let need_soda = self.device_id.trim().is_empty()
            || self.iid.trim().is_empty()
            || self.fp.trim().is_empty();
        let need_migu = self.migu_device_id.trim().is_empty();
        if !need_soda && !need_migu {
            return false;
        }
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::process::id().hash(&mut hasher);
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .hash(&mut hasher);
        let seed = hasher.finish();
        if need_soda {
            self.device_id = format!("{:016}", seed % 10_000_000_000_000_000);
            self.iid = format!("{:015}", (seed / 10) % 1_000_000_000_000_000);
            self.fp = self.device_id.clone();
            changed = true;
        }
        if need_migu {
            let mut hasher2 = std::collections::hash_map::DefaultHasher::new();
            seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).hash(&mut hasher2);
            "migu-device".hash(&mut hasher2);
            let hi = seed;
            let lo = hasher2.finish();
            let b0 = (hi >> 32) as u32;
            let b1 = (hi >> 16) as u16;
            let b2 = (((hi as u16) & 0x0fff) | 0x4000) & 0x4fff;
            let b3 = (((lo >> 48) as u16) & 0x3fff) | 0x8000;
            let b4 = lo & 0xffff_ffff_ffff;
            self.migu_device_id = format!("{b0:08x}-{b1:04x}-{b2:04x}-{b3:04x}-{b4:012x}");
            changed = true;
        }
        changed
    }

    /// 首次使用从 libresoda 旧身份迁移或生成，不在登出时清除。
    pub fn ensure_login_device(&mut self) -> bool {
        let old = libresoda::soda::qr_login::QrDevice {
            device_id: self.login_device_id.clone(),
            install_id: self.login_install_id.clone(),
        };
        if old.is_valid() {
            return false;
        }
        let device = libresoda::soda::qr_login::load_persisted_device()
            .unwrap_or_else(libresoda::soda::qr_login::QrDevice::generate);
        self.login_device_id = device.device_id;
        self.login_install_id = device.install_id;
        true
    }

    pub fn login_device(&self) -> libresoda::soda::qr_login::QrDevice {
        libresoda::soda::qr_login::QrDevice {
            device_id: self.login_device_id.clone(),
            install_id: self.login_install_id.clone(),
        }
    }

    pub fn config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("sodam")
            .join("config.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Some(mut settings) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
        else {
            return Self::default();
        };
        let mut migrated = false;
        if settings.signer_url.trim() == LEGACY_SIGNER_URL {
            settings.signer_url = DEFAULT_SIGNER_URL.to_string();
            if settings.signer_token.trim() == LEGACY_SIGNER_TOKEN {
                settings.signer_token = DEFAULT_SIGNER_TOKEN.to_string();
            }
            migrated = true;
        }
        if settings.signer_url.trim() == PREVIOUS_SIGNER_URL {
            settings.signer_url = DEFAULT_SIGNER_URL.to_string();
            migrated = true;
        }
        if migrated {
            let _ = settings.save_to(path);
        }
        settings
    }

    pub fn save(&self) -> anyhow::Result<()> {
        self.save_to(&Self::config_path())
    }

    pub fn save_to(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn active_provider(&self) -> crate::models::MusicProvider {
        crate::models::MusicProvider::from_key(&self.music_provider)
    }

    pub fn is_provider_logged_in(&self, provider: crate::models::MusicProvider) -> bool {
        match provider {
            crate::models::MusicProvider::Soda => !self.cookie.trim().is_empty(),
            crate::models::MusicProvider::Migu => !self.migu_cookie.trim().is_empty(),
        }
    }

    pub fn can_browse_active_provider(&self) -> bool {
        match self.active_provider() {
            crate::models::MusicProvider::Soda => !self.cookie.trim().is_empty(),
            crate::models::MusicProvider::Migu => true,
        }
    }

    pub fn is_ready_for_vip(&self) -> bool {
        !self.cookie.trim().is_empty() && !self.signer_url.trim().is_empty()
    }

    /// 内置公共签名服务节点（官方默认 + 社区备用）。
    pub fn builtin_signers() -> [(&'static str, &'static str, &'static str); 2] {
        [
            ("官方主节点", DEFAULT_SIGNER_URL, DEFAULT_SIGNER_TOKEN),
            (
                "社区备用节点",
                BUILTIN_COMMUNITY_SIGNER_URL,
                BUILTIN_COMMUNITY_SIGNER_TOKEN,
            ),
        ]
    }

    /// 切换内置签名服务节点并同步更新 `signer_url` 与 `signer_token`。
    pub fn select_builtin_signer(&mut self, url: &str) -> bool {
        let target = url.trim();
        for (_name, builtin_url, builtin_token) in Self::builtin_signers() {
            if builtin_url == target {
                self.signer_url = builtin_url.to_string();
                self.signer_token = builtin_token.to_string();
                return true;
            }
        }
        false
    }

    pub fn merged_with_env(mut self) -> Self {
        let pairs = [
            ("SODA_COOKIE", &mut self.cookie),
            ("QISHUI_SIGNER_URL", &mut self.signer_url),
            ("QISHUI_SIGNER_TOKEN", &mut self.signer_token),
            ("SODA_DEVICE_ID", &mut self.device_id),
            ("SODA_IID", &mut self.iid),
            ("SODA_LOGIN_DEVICE_ID", &mut self.login_device_id),
            ("SODA_LOGIN_INSTALL_ID", &mut self.login_install_id),
            ("SODA_FP", &mut self.fp),
            ("SODAM_QUALITY", &mut self.quality),
            ("SODAM_DOWNLOAD_QUALITY", &mut self.download_quality),
            ("SODAM_DOWNLOAD_FORMAT", &mut self.download_format),
            ("SODAM_DOWNLOAD_DIR", &mut self.download_dir),
            ("SODAM_AUDIO_DEVICE", &mut self.audio_output_device),
            ("MIGU_COOKIE", &mut self.migu_cookie),
        ];
        for (key, slot) in pairs {
            if slot.trim().is_empty() {
                if let Ok(value) = std::env::var(key) {
                    if !value.trim().is_empty() {
                        *slot = value.trim().to_string();
                    }
                }
            }
        }
        if self.migu_cookie.trim().is_empty() {
            if let Ok(value) = std::env::var("MIGU_PACMTOKEN") {
                if !value.trim().is_empty() {
                    self.migu_cookie = value.trim().to_string();
                }
            }
        }
        if let Ok(provider) = std::env::var("SODAM_PROVIDER") {
            if !provider.trim().is_empty() {
                self.music_provider = crate::models::MusicProvider::from_key(&provider)
                    .key()
                    .to_string();
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_config_gets_new_playback_defaults() {
        let dir = std::env::temp_dir().join(format!("sodam-old-cfg-{}", std::process::id()));
        let path = dir.join("config.json");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            &path,
            r#"{
  "cookie": "sessionid_ss=x",
  "quality": "highest",
  "theme": "dark",
  "language": "zh"
}"#,
        )
        .expect("write");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.cookie, "sessionid_ss=x");
        assert_eq!(loaded.quality, "highest");
        assert_eq!(loaded.prefetch_count, 3);
        assert!(loaded.prefetch_adaptive);
        assert_eq!(loaded.prefetch_minutes, 12);
        assert!(!loaded.offline_mode);
        assert_eq!(loaded.cache_limit_gb, 3);
        assert!(loaded.system_notifications);
        assert!(loaded.gapless_playback);
        assert_eq!(loaded.crossfade_seconds, 0);
        assert!(loaded.lazy_startup);
        assert_eq!(loaded.player_bar_compact_width, 900);
        assert_eq!(loaded.desktop_lyrics_opacity, 86);
        assert_eq!(loaded.desktop_lyrics_font_size, 30);
        assert_eq!(loaded.desktop_lyrics_color, "accent");
        assert!(loaded.panel_lyrics_enabled);
        assert_eq!(loaded.panel_lyrics_position, "center-replace");
        assert_eq!(loaded.panel_lyrics_color, "accent");
        assert_eq!(loaded.panel_lyrics_style, "island");
        assert_eq!(loaded.download_quality, "follow");
        assert_eq!(loaded.download_format, "source");
        assert!(loaded.download_dir.is_empty());
        assert_eq!(loaded.lyrics_font_size, 18);
        assert_eq!(loaded.lyrics_line_height, 32);
        assert_eq!(loaded.lyrics_offset_ms, 0);
        assert!(!loaded.sidebar_collapsed);
        assert!(loaded.dynamic_cover_color);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn previous_default_signer_moves_to_https_preserving_other_settings() {
        let dir = std::env::temp_dir().join(format!(
            "sodam-https-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = dir.join("config.json");
        let original = Settings {
            signer_url: PREVIOUS_SIGNER_URL.into(),
            signer_token: "test-custom-token".into(),
            cookie: "test-cookie".into(),
            theme: "dark".into(),
            ..Default::default()
        };
        original.save_to(&path).unwrap();
        let migrated = Settings::load_from(&path);
        assert_eq!(migrated.signer_url, DEFAULT_SIGNER_URL);
        assert_eq!(migrated.signer_token, original.signer_token);
        assert_eq!(migrated.cookie, original.cookie);
        assert_eq!(migrated.theme, original.theme);
        assert_eq!(Settings::load_from(&path).signer_url, DEFAULT_SIGNER_URL);
        let custom = Settings {
            signer_url: "http://127.0.0.1:8899/sign".into(),
            ..migrated
        };
        custom.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).signer_url, custom.signer_url);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn qr_identity_is_stable_across_save_and_load() {
        let dir = std::env::temp_dir().join(format!("sodam-login-device-{}", std::process::id()));
        let path = dir.join("config.json");
        let mut settings = Settings::default();
        assert!(settings.ensure_login_device());
        assert!(settings.login_device().is_valid());
        let first = settings.login_device();
        assert!(!settings.ensure_login_device());
        settings.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.login_device(), first);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("sodam-cfg-{}", std::process::id()));
        let path = dir.join("config.json");
        let settings = Settings {
            signer_url: "http://127.0.0.1:8899/sign".into(),
            cookie: "sessionid_ss=x".into(),
            ..Default::default()
        };
        settings.save_to(&path).expect("save");

        let loaded = Settings::load_from(&path);
        assert_eq!(loaded.signer_url, settings.signer_url);
        assert_eq!(loaded.cookie, settings.cookie);
        assert_eq!(loaded.download_quality, "follow");
        assert_eq!(loaded.download_format, "source");
        assert!(loaded.download_dir.is_empty());
        assert_eq!(loaded.lyrics_font_size, 18);
        assert_eq!(loaded.lyrics_line_height, 32);
        assert_eq!(loaded.lyrics_offset_ms, 0);
        assert_eq!(loaded.prefetch_count, 3);
        assert!(loaded.prefetch_adaptive);
        assert_eq!(loaded.prefetch_minutes, 12);
        assert!(!loaded.offline_mode);
        assert_eq!(loaded.cache_limit_gb, 3);
        assert!(loaded.system_notifications);
        assert!(loaded.gapless_playback);
        assert_eq!(loaded.crossfade_seconds, 0);
        assert_eq!(loaded.audio_output_device, "");
        assert!(!loaded.normalize_volume);
        assert!(loaded.panel_lyrics_enabled);
        assert_eq!(loaded.panel_lyrics_position, "center-replace");
        assert_eq!(loaded.panel_lyrics_color, "accent");
        assert_eq!(loaded.panel_lyrics_style, "island");
        assert!(loaded.theme.is_empty());
        assert!(loaded.language.is_empty());
        assert!(loaded.is_ready_for_vip());
        assert!(!Settings::default().is_ready_for_vip());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_signer_switch_updates_url_and_token_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "sodam-signer-switch-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = dir.join("config.json");
        let mut settings = Settings::default();
        assert_eq!(settings.signer_url, DEFAULT_SIGNER_URL);
        assert_eq!(settings.signer_token, DEFAULT_SIGNER_TOKEN);
        assert!(settings.select_builtin_signer(BUILTIN_COMMUNITY_SIGNER_URL));
        assert_eq!(settings.signer_url, BUILTIN_COMMUNITY_SIGNER_URL);
        assert_eq!(settings.signer_token, BUILTIN_COMMUNITY_SIGNER_TOKEN);
        settings.save_to(&path).unwrap();
        let reloaded = Settings::load_from(&path);
        assert_eq!(reloaded.signer_url, BUILTIN_COMMUNITY_SIGNER_URL);
        assert_eq!(reloaded.signer_token, BUILTIN_COMMUNITY_SIGNER_TOKEN);
        assert!(!settings.select_builtin_signer("https://unknown.invalid/sign"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
