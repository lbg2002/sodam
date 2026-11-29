//! 用户动作层：搜索、推荐、媒体库、播放和封面加载。
//!
//! [`Root`] 的字段定义在 [`super`]，这里按领域拆分实现，避免单文件继续膨胀。

use crate::ui::theme::{self, ThemeKind};
use gpui::prelude::*;
use gpui::{Context, Window};
use sodam_core::library::RecommendationSource;
use sodam_core::models::{MusicProvider, PlaylistItem, SceneItem, TrackItem};
use sodam_core::session::Session;
use sodam_core::Settings;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use super::{status_label, LoginState, Nav, QueueOrigin, Root, SceneModesState, ROW_BATCH};
use sodam_core::queue::Queue;

fn should_auto_load_scene_page(
    cards_empty: bool,
    cards_loading: bool,
    modes: SceneModesState,
) -> bool {
    (cards_empty && !cards_loading && !matches!(modes, SceneModesState::Failed))
        || modes.needs_request()
}

/// QR 登录会话生成的设备身份必须与签名器和 Cookie 一起用于 VIP 取流。
/// 之前只保存了 Cookie，账号接口能识别为 SVIP，但 App 取流端点会回退到试听。
fn qr_device_credentials() -> Option<(String, String, String)> {
    let path = Settings::config_path().with_file_name("qr-state.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let device_id = value.get("device_id")?.as_str()?.trim().to_string();
    let install_id = value.get("install_id")?.as_str()?.trim().to_string();
    if device_id.is_empty() || install_id.is_empty() {
        return None;
    }
    Some((device_id.clone(), install_id, device_id))
}

fn clear_qr_device_state() {
    let path = Settings::config_path().with_file_name("qr-state.json");
    let _ = std::fs::remove_file(path);
}

impl Root {
    pub fn set_music_provider(&mut self, provider: MusicProvider, cx: &mut Context<Self>) {
        self.provider_menu_open = false;
        if self.active_provider() == provider {
            cx.notify();
            return;
        }
        let mut settings = self.settings.clone();
        settings.music_provider = provider.key().to_string();
        let save_res = if let Some(session) = self.session.as_mut() {
            session.apply(settings.clone())
        } else {
            settings.save()
        };
        if let Err(err) = save_res {
            self.set_status("保存音源配置失败：{err}", &[err.to_string()]);
            cx.notify();
            return;
        }
        self.settings = settings;

        // 重置浏览态缓存（保留正在播放的音频与当前播放队列，避免切源误停歌）
        self.reset_scene_state();
        self.playlists_seq = self.playlists_seq.wrapping_add(1);
        self.liked_seq = self.liked_seq.wrapping_add(1);
        self.playlists.clear();
        self.open_playlist = None;
        self.loading_library = false;
        self.loading_playlist = false;
        self.liked = Arc::new(Vec::new());
        self.liked_ids = Arc::new(HashSet::new());
        self.liked_loaded = false;
        self.liked_loading = false;
        self.liked_ids_failed = false;
        self.loading_liked = false;
        self.results = Arc::new(Vec::new());
        self.search_results = sodam_core::models::SearchResults::default();
        self.search_playlist = None;
        self.search_error = None;
        self.open_artist = None;
        self.open_album = None;
        self.nav_transition_seq = self.nav_transition_seq.wrapping_add(1);

        if provider == MusicProvider::Migu && !self.settings.migu_cookie.trim().is_empty() {
            self.refresh_migu_account(cx);
        } else if provider == MusicProvider::Soda && !self.settings.cookie.trim().is_empty() {
            self.refresh_account(cx);
        }

        if self.settings.is_provider_logged_in(provider) {
            self.load_liked_ids(cx);
        }

        if !self.settings.can_browse_active_provider()
            && !matches!(
                self.nav,
                Nav::Settings
                    | Nav::Downloads
                    | Nav::Recent
                    | Nav::LocalMusic
                    | Nav::LocalPlaylists
                    | Nav::Lyrics
            )
        {
            self.settings_section = crate::app::SettingsSection::Account;
            self.set_nav(Nav::Settings, cx);
        } else {
            if self.settings.can_browse_active_provider() {
                // 切换音乐源后无论当前停在哪个页面，立即刷新新音源的推荐与听歌模式（不改动待播放队列）
                self.load_scenes(cx);
                self.load_home_daily_tracks(cx);
            }
            match self.nav {
                Nav::Library if self.settings.is_provider_logged_in(provider) => {
                    self.load_playlists(cx)
                }
                Nav::Liked if self.settings.is_provider_logged_in(provider) => self.load_liked(cx),
                Nav::Search if !self.search_input.trim().is_empty() => self.run_search(cx),
                _ => {}
            }
        }

        let name = self.provider_display_name(provider).to_string();
        let msg = self.localized("已切换音源：{}", &[name]);
        self.status = msg.clone();
        self.toast(msg, cx);
    }

    pub fn set_signer_service(&mut self, url: &str, cx: &mut Context<Self>) {
        let mut next = self.settings.clone();
        if !next.select_builtin_signer(url) {
            return;
        }
        let save_res = if let Some(session) = self.session.as_mut() {
            session.apply(next.clone())
        } else {
            next.save()
        };
        match save_res {
            Ok(()) => {
                self.settings = next;
                let label = Settings::builtin_signers()
                    .into_iter()
                    .find(|(_, builtin_url, _)| *builtin_url == url)
                    .map(|(name, _, _)| self.tr(name).to_string())
                    .unwrap_or_else(|| url.to_string());
                let msg = self.localized("已切换签名服务：{}", &[label]);
                self.status = msg.clone();
                self.toast(msg, cx);
            }
            Err(err) => {
                self.set_status("保存签名服务配置失败：{err}", &[err.to_string()]);
                cx.notify();
            }
        }
    }

    pub fn clear_all_cache(&mut self, cx: &mut Context<Self>) {
        let removed = sodam_core::audio::clear_cache();
        self.covers = Arc::new(std::collections::HashMap::new());
        self.original_covers.clear();
        if let Ok(mut attempted) = self.cover_attempted.lock() {
            attempted.clear();
        }
        if let Ok(mut attempted) = self.original_cover_attempted.lock() {
            attempted.clear();
        }
        if let Some(track) = self
            .pending_track
            .clone()
            .or_else(|| self.queue.current().cloned())
        {
            self.ensure_covers(std::slice::from_ref(&track.cover), cx);
            self.ensure_original_cover(&track.cover, cx);
        }
        let message = self.localized("已清理缓存：{} 个文件", &[removed.to_string()]);
        self.refresh_cache_stats(cx);
        self.refresh_audio_cache_index(cx);
        self.toast(message, cx);
    }

    pub fn open_migu_login_modal(&mut self, cx: &mut Context<Self>) {
        self.provider_menu_open = false;
        self.migu_login_modal_open = true;
        self.migu_login_busy = false;
        self.migu_login_status.clear();
        cx.notify();
    }

    pub fn close_migu_login_modal(&mut self, cx: &mut Context<Self>) {
        self.migu_login_modal_open = false;
        self.migu_login_busy = false;
        self.migu_sim_session_seq = self.migu_sim_session_seq.wrapping_add(1);
        cx.notify();
    }

    pub fn open_migu_web(&mut self, cx: &mut Context<Self>) {
        self.status = match system_open("https://music.migu.cn") {
            Ok(_) => self
                .tr("已在浏览器打开咪咕音乐，请登录后复制 Cookie 或 pacmtoken")
                .to_string(),
            Err(err) => self.localized("打开浏览器失败：{err}", &[err.to_string()]),
        };
        let msg = self.status.clone();
        self.toast(msg, cx);
    }

    fn apply_migu_credentials(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            self.migu_login_status = self.tr("请先输入或粘贴咪咕 Cookie / pacmtoken").to_string();
            cx.notify();
            return;
        }
        let settings_base = self.settings.clone();
        self.migu_login_busy = true;
        self.migu_login_status = self.tr("正在验证咪咕会员凭证…").to_string();
        cx.notify();

        let work = cx.background_spawn(async move {
            let mut probe_settings = settings_base;
            probe_settings.migu_cookie = trimmed.clone();
            let info = Session::new(probe_settings).fetch_migu_account()?;
            Ok::<_, anyhow::Error>((trimmed, info))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.migu_login_busy = false;
                match result {
                    Ok((cookie, info)) => {
                        let mut next = root.settings.clone();
                        next.migu_cookie = cookie;
                        let save_res = if let Some(session) = root.session.as_mut() {
                            session.apply(next.clone())
                        } else {
                            next.save()
                        };
                        match save_res {
                            Ok(()) => {
                                root.settings = next;
                                root.migu_account = Some(info.clone());
                                if !info.avatar_url.trim().is_empty() {
                                    root.ensure_covers(std::slice::from_ref(&info.avatar_url), cx);
                                }
                                root.migu_login_modal_open = false;
                                root.migu_login_status.clear();
                                root.migu_cookie_input.clear();
                                if root.active_provider() == MusicProvider::Migu {
                                    root.load_liked_ids(cx);
                                    if root.nav == Nav::Library {
                                        root.playlists.clear();
                                        root.load_playlists(cx);
                                    } else if root.nav == Nav::Liked {
                                        root.liked_loaded = false;
                                        root.load_liked(cx);
                                    }
                                }
                                let badge = if info.vip {
                                    root.tr("VIP")
                                } else {
                                    root.tr("非 VIP")
                                }
                                .to_string();
                                let msg = root
                                    .localized("咪咕登录成功：{}（{}）", &[info.nickname, badge]);
                                root.status = msg.clone();
                                root.toast(msg, cx);
                            }
                            Err(err) => {
                                root.migu_login_status = root
                                    .localized("保存咪咕登录状态失败：{err}", &[err.to_string()]);
                            }
                        }
                    }
                    Err(err) => {
                        root.migu_login_status =
                            root.localized("验证失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_migu_cookie(&mut self, cx: &mut Context<Self>) {
        let raw = self.migu_cookie_input.clone();
        self.apply_migu_credentials(raw, cx);
    }

    pub fn paste_migu_cookie_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        else {
            self.migu_login_status = self
                .tr("剪贴板为空或不包含文本，请先在浏览器复制 Cookie / pacmtoken")
                .to_string();
            cx.notify();
            return;
        };
        self.migu_cookie_input = text.clone();
        self.apply_migu_credentials(text, cx);
    }

    pub fn start_migu_sim_login(&mut self, cx: &mut Context<Self>) {
        let phone = self.migu_phone_input.trim().to_string();
        if phone.len() < 11 {
            self.migu_login_status = self.tr("请输入完整的 11 位中国移动手机号").to_string();
            cx.notify();
            return;
        }
        self.migu_sim_session_seq = self.migu_sim_session_seq.wrapping_add(1);
        let sim_seq = self.migu_sim_session_seq;
        self.migu_login_busy = true;
        self.migu_login_status = self.tr("正在发送 SIM 一键认证请求…").to_string();
        cx.notify();

        let settings = self.settings.clone();
        let send_phone = phone.clone();
        let send_task = cx.background_spawn(async move {
            Session::new(settings).migu().sim_login_send(&send_phone)
        });
        cx.spawn(async move |this, cx| {
            let sid = match send_task.await {
                Ok(sid) => sid,
                Err(err) => {
                    let _ = this.update(cx, |root, cx| {
                        if root.migu_sim_session_seq == sim_seq {
                            root.migu_login_busy = false;
                            root.migu_login_status =
                                root.localized("SIM 认证请求失败：{err}", &[err.to_string()]);
                            cx.notify();
                        }
                    });
                    return;
                }
            };

            let _ = this.update(cx, |root, cx| {
                if root.migu_sim_session_seq == sim_seq {
                    root.migu_login_status = root
                        .tr("已向手机推送 SIM 确认弹窗，请在手机上点击确认…")
                        .to_string();
                    cx.notify();
                }
            });

            for _ in 0..40 {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(3))
                    .await;
                let still_active = this
                    .update(cx, |root, _cx| {
                        root.migu_login_modal_open && root.migu_sim_session_seq == sim_seq
                    })
                    .unwrap_or(false);
                if !still_active {
                    return;
                }

                let poll_settings = this
                    .update(cx, |root, _cx| root.settings.clone())
                    .unwrap_or_default();
                let poll_sid = sid.clone();
                let poll_task = cx.background_spawn(async move {
                    Session::new(poll_settings).migu().sim_login_poll(&poll_sid)
                });
                match poll_task.await {
                    Ok(sodam_core::migu::MiguSimPoll::Waiting) => continue,
                    Ok(sodam_core::migu::MiguSimPoll::Success { cookie }) => {
                        let _ = this.update(cx, |root, cx| {
                            if root.migu_sim_session_seq == sim_seq {
                                root.apply_migu_credentials(cookie, cx);
                            }
                        });
                        return;
                    }
                    Ok(sodam_core::migu::MiguSimPoll::Failed(reason)) => {
                        let _ = this.update(cx, |root, cx| {
                            if root.migu_sim_session_seq == sim_seq {
                                root.migu_login_busy = false;
                                root.migu_login_status = reason;
                                cx.notify();
                            }
                        });
                        return;
                    }
                    Err(_) => continue,
                }
            }

            let _ = this.update(cx, |root, cx| {
                if root.migu_sim_session_seq == sim_seq {
                    root.migu_login_busy = false;
                    root.migu_login_status = root
                        .tr("SIM 认证等待超时，可重试或使用 Cookie 导入")
                        .to_string();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn send_migu_sms_code(&mut self, cx: &mut Context<Self>) {
        let phone = self.migu_phone_input.trim().to_string();
        if phone.len() < 11 {
            self.migu_login_status = self.tr("请输入 11 位手机号").to_string();
            cx.notify();
            return;
        }
        self.migu_login_busy = true;
        self.migu_login_status = self.tr("正在发送短信验证码…").to_string();
        cx.notify();
        let settings = self.settings.clone();
        let work =
            cx.background_spawn(async move { Session::new(settings).migu().sms_send_code(&phone) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.migu_login_busy = false;
                root.migu_login_status = match result {
                    Ok(()) => root.tr("验证码已发送，请查收短信并填写").to_string(),
                    Err(err) => err.to_string(),
                };
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_migu_sms_login(&mut self, cx: &mut Context<Self>) {
        let phone = self.migu_phone_input.trim().to_string();
        let code = self.migu_code_input.trim().to_string();
        if phone.len() < 11 || code.is_empty() {
            self.migu_login_status = self.tr("请填写手机号与短信验证码").to_string();
            cx.notify();
            return;
        }
        self.migu_login_busy = true;
        self.migu_login_status = self.tr("正在校验短信验证码…").to_string();
        cx.notify();
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            Session::new(settings)
                .migu()
                .sms_verify_login(&phone, &code)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.migu_login_busy = false;
                match result {
                    Ok(cookie) => root.apply_migu_credentials(cookie, cx),
                    Err(err) => {
                        root.migu_login_status = err.to_string();
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn refresh_migu_account(&mut self, cx: &mut Context<Self>) {
        if self.settings.migu_cookie.trim().is_empty() {
            return;
        }
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move { Session::new(settings).fetch_migu_account() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                match result {
                    Ok(info) => {
                        if !info.avatar_url.trim().is_empty() {
                            root.ensure_covers(std::slice::from_ref(&info.avatar_url), cx);
                        }
                        root.migu_account = Some(info);
                    }
                    Err(err) => {
                        if root.active_provider() == MusicProvider::Migu {
                            root.status =
                                root.localized("读取咪咕账号失败：{err}", &[err.to_string()]);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn logout_migu(&mut self, cx: &mut Context<Self>) {
        let mut next = self.settings.clone();
        next.migu_cookie.clear();
        let save_res = if let Some(session) = self.session.as_mut() {
            session.apply(next.clone())
        } else {
            next.save()
        };
        self.settings = next;
        self.migu_account = None;
        self.migu_cookie_input.clear();
        self.migu_code_input.clear();
        self.migu_login_modal_open = false;
        self.migu_sim_session_seq = self.migu_sim_session_seq.wrapping_add(1);
        if self.active_provider() == MusicProvider::Migu {
            self.playlists.clear();
            self.liked = Arc::new(Vec::new());
            self.liked_ids = Arc::new(HashSet::new());
            self.liked_loaded = false;
        }
        self.status = match save_res {
            Ok(()) => self.tr("已退出咪咕音乐账号").to_string(),
            Err(err) => self.localized("已退出咪咕账号，但保存配置失败：{err}", &[err.to_string()]),
        };
        let msg = self.status.clone();
        self.toast(msg, cx);
    }

    pub(crate) fn search_input_focused(&self, window: &Window) -> bool {
        self.search_focus.is_focused(window)
    }

    pub(crate) fn search_utf16_to_byte_offset(&self, offset: usize) -> usize {
        let mut units = 0;
        for (byte_offset, character) in self.search_input.char_indices() {
            if units >= offset {
                return byte_offset;
            }
            units += character.len_utf16();
        }
        self.search_input.len()
    }

    pub(crate) fn search_byte_to_utf16_offset(&self, offset: usize) -> usize {
        self.search_input
            .char_indices()
            .take_while(|(byte_offset, _)| *byte_offset < offset)
            .map(|(_, character)| character.len_utf16())
            .sum()
    }

    pub(crate) fn search_byte_range_from_utf16(
        &self,
        range: std::ops::Range<usize>,
    ) -> std::ops::Range<usize> {
        let start = self.search_utf16_to_byte_offset(range.start);
        let end = self.search_utf16_to_byte_offset(range.end);
        start.min(end)..start.max(end)
    }

    pub(crate) fn search_utf16_range_from_byte(
        &self,
        range: std::ops::Range<usize>,
    ) -> std::ops::Range<usize> {
        self.search_byte_to_utf16_offset(range.start)..self.search_byte_to_utf16_offset(range.end)
    }

    pub(crate) fn search_replacement_range(
        &self,
        range_utf16: Option<std::ops::Range<usize>>,
    ) -> std::ops::Range<usize> {
        range_utf16
            .map(|range| self.search_byte_range_from_utf16(range))
            .or_else(|| self.search_marked_range.clone())
            .unwrap_or(self.search_input.len()..self.search_input.len())
    }

    /// 使正在运行的预取任务失效。底层阻塞请求会自然结束，但其结果不会
    /// 回写到新队列，也不会触发新一轮补位；这样切换账号/队列时不会串歌。
    pub(crate) fn invalidate_prefetch(&mut self) {
        self.prefetch_generation = self.prefetch_generation.wrapping_add(1);
        self.prefetch_inflight.clear();
        self.prefetch_failed.clear();
    }

    /// 预取队列接下来几首到本地缓存（只落盘，不动界面状态）。
    ///
    /// 保持「拉完再播」的简单架构不变，但把等待时间提前吃掉：
    /// 当前曲目一开播，就在后台把接下来几首下好；切歌时命中缓存直接播。
    ///
    /// * 预取数量：`SODAM_PREFETCH_COUNT`（默认 3）；
    /// * 并发上限：`SODAM_PREFETCH_CONCURRENCY`（默认 2，避免签名服务/网络压力）；
    /// * 已缓存 / 正在预取 / 正在装载的曲目跳过，继续看更后面的。
    ///
    /// 触发点：装载成功、切音质、「下一首播放」，以及心跳每 ~5s 的巡检
    /// （后者自动覆盖 append/remove 等队列变更，不必逐个调用点补）。
    pub(crate) fn spawn_prefetch(&mut self, cx: &mut Context<Self>) {
        let log = std::env::var("SODAM_PREFETCH_LOG").is_ok();
        if self.settings.offline_mode {
            return;
        }
        let ahead = prefetch_target_count(
            &self.queue,
            self.settings.prefetch_count,
            self.settings.prefetch_adaptive,
            self.settings.prefetch_minutes,
        );
        if ahead == 0 {
            return;
        }
        let max_inflight = prefetch_concurrency(self.settings.prefetch_concurrency);
        let generation = self.prefetch_generation;
        // 多看一些候选项：如果最近几首处于失败冷却，也继续把更后面的歌缓存起来，
        // 避免一个坏条目让整个预加载窗口停住。
        let scan_count = ahead
            .saturating_mul(3)
            .max(ahead.saturating_add(max_inflight));
        let candidates: Vec<TrackItem> = self
            .queue
            .peek_ahead(scan_count)
            .iter()
            .map(|track| (*track).clone())
            .collect();
        if candidates.is_empty() {
            if log {
                eprintln!("[prefetch] 队列没有更前面的曲目，跳过");
            }
            return;
        }

        // covered 表示“已经缓存或已经在准备”的前方曲目数。
        // 目标不是单纯发 ahead 个请求，而是持续维持 ahead 首可快速切换的缓冲池。
        let mut covered = 0usize;
        for next in candidates {
            if covered >= ahead {
                break;
            }

            if let Some(session) = &self.session {
                if session.is_cached(&next.id) {
                    covered += 1;
                    if log {
                        eprintln!("[prefetch] 已就绪：{}", next.title);
                    }
                    continue;
                }
            }

            if self.prefetch_inflight.contains(&next.id)
                || self
                    .pending_track
                    .as_ref()
                    .map(|track| track.id == next.id)
                    .unwrap_or(false)
            {
                covered += 1;
                continue;
            }

            // 冷却中的坏条目不占缓冲名额，继续向后找可预取歌曲。
            if self
                .prefetch_failed
                .get(&next.id)
                .is_some_and(|failed_at| failed_at.elapsed() < PREFETCH_RETRY_COOLDOWN)
            {
                if log {
                    eprintln!("[prefetch] 跳过冷却项：{}", next.title);
                }
                continue;
            }

            if self.prefetch_inflight.len() >= max_inflight {
                break;
            }

            covered += 1;
            if log {
                eprintln!("[prefetch] 开始预取：{}", next.title);
            }
            self.prefetch_inflight.insert(next.id.clone());
            let settings = self.settings.clone();
            let track = next.clone();
            let work_track = track.clone();
            let result = cx.background_spawn(async move {
                let normalize = settings.normalize_volume;
                let cached = Session::new(settings).download_to_cache(&work_track)?;
                if normalize {
                    let _ = sodam_core::loudness::analyze_gain(&cached.path);
                }
                Ok::<_, anyhow::Error>(cached)
            });
            cx.spawn(async move |this, cx| {
                let outcome = result.await;
                let succeeded = outcome.is_ok();
                if log {
                    match &outcome {
                        Ok(cached) => {
                            eprintln!("[prefetch] {} → {}", track.title, cached.quality)
                        }
                        Err(err) => eprintln!("[prefetch] {} 失败: {err}", track.title),
                    }
                }
                let _ = this.update(cx, |root, cx| {
                    root.prefetch_inflight.remove(&track.id);
                    if root.prefetch_generation != generation {
                        // 队列或账号已切换；丢弃旧任务结果，不污染新队列。
                        return;
                    }
                    if succeeded {
                        root.prefetch_failed.remove(&track.id);
                        Arc::make_mut(&mut root.cached_ids).insert(track.id.clone());
                        root.trim_cache_if_needed(cx);
                    } else {
                        root.prefetch_failed
                            .insert(track.id.clone(), std::time::Instant::now());
                    }

                    // 一个预取任务一结束就立刻补位，而不是最多再等 5 秒巡检。
                    // 这样并发 2、目标 3 首时，第 3 首会紧跟着开始。
                    root.spawn_prefetch(cx);
                });
            })
            .detach();
        }
    }

    /// UI 心跳：播放中常规 100ms 刷新，歌词/桌面歌词活跃时自适应 16ms (~60fps) 平滑重绘；
    /// 曲目播完自动切下一首，并按时间间隔触发预取与滚动缓存清理。
    pub(crate) fn start_heartbeat(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut next_sleep_ms = 100u64;
            let mut last_fast_patrol = std::time::Instant::now();
            let mut last_trim_patrol = std::time::Instant::now();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(next_sleep_ms))
                    .await;
                let _ = this.update(cx, |root, cx| {
                    let snap = root.engine.snapshot();
                    let smooth_pos = root.smooth_lyric_position(&snap);
                    root.lyric_clock = (snap.track_id.clone(), smooth_pos);

                    let high_fps = theme::motion_enabled()
                        && snap.playing
                        && !root.lyrics.is_empty()
                        && (root.nav == Nav::Lyrics
                            || root.desktop_lyrics_open
                            || root.window_mode == theme::WindowMode::Compact);
                    next_sleep_ms = if high_fps { 16 } else { 100 };

                    // 歌词时钟属于播放状态，不属于某个可见页面。即使主窗口最小化、
                    // 关闭到托盘或当前不在歌词页，也持续维护同一个 active index。
                    // DesktopLyrics 观察 Root 的 notify；GNOME 顶栏则读取同一方法生成的状态。
                    let active = root.synced_lyrics_active();
                    let lyric_changed = active != root.lyrics_active;
                    if lyric_changed {
                        root.lyrics_active = active;
                        root.scroll_lyrics_to_active(cx);
                        cx.notify();
                    }

                    // 封面主色随切歌平滑插值过渡，实现柔和不闪烁的流光晕染。
                    let ambient_target = root
                        .pending_track
                        .as_ref()
                        .or_else(|| root.queue.current())
                        .and_then(|track| root.ambient_colors.get(&track.cover).copied());
                    if root.settings.dynamic_cover_color {
                        if let Some((tr, tg, tb)) = ambient_target {
                            let (tr, tg, tb) = (f32::from(tr), f32::from(tg), f32::from(tb));
                            match root.displayed_ambient_rgb {
                                Some((cr, cg, cb)) if theme::motion_enabled() => {
                                    let diff =
                                        (tr - cr).abs().max((tg - cg).abs()).max((tb - cb).abs());
                                    if diff > 1.2 {
                                        root.displayed_ambient_rgb = Some((
                                            cr + (tr - cr) * 0.30,
                                            cg + (tg - cg) * 0.30,
                                            cb + (tb - cb) * 0.30,
                                        ));
                                        cx.notify();
                                    } else if diff > 0.01 {
                                        root.displayed_ambient_rgb = Some((tr, tg, tb));
                                        cx.notify();
                                    }
                                }
                                _ => {
                                    root.displayed_ambient_rgb = Some((tr, tg, tb));
                                    cx.notify();
                                }
                            }
                        } else if root.displayed_ambient_rgb.is_some() {
                            root.displayed_ambient_rgb = None;
                            cx.notify();
                        }
                    } else if root.displayed_ambient_rgb.is_some() {
                        root.displayed_ambient_rgb = None;
                        cx.notify();
                    }

                    // 全屏沉浸模式下鼠标静止超过 4.5s 自动收起浮动控制栏（固定底栏或弹窗打开时不收起）
                    if root.window_mode == theme::WindowMode::Fullscreen
                        && root.fullscreen_controls_visible
                        && !root.queue_open
                        && !root.immersive_menu_open
                        && !root.sleep_menu_open
                        && !root.settings.immersive_pin_controls
                        && snap.playing
                        && root.fullscreen_last_interaction.elapsed()
                            >= std::time::Duration::from_millis(4500)
                    {
                        root.fullscreen_controls_visible = false;
                        cx.notify();
                    }

                    // 加载完成：引擎已切到 pending 曲目 → 清 loading 态
                    if let Some(pending) = &root.pending_track {
                        if snap.track_id == pending.id {
                            root.pending_track = None;
                        }
                    }
                    if snap.playing || root.pending_track.is_some() || snap.finished {
                        cx.notify();
                    }
                    if snap.playing
                        && snap.position_seconds >= 3.0
                        && !snap.track_id.is_empty()
                        && root.recent_recorded_track_id != snap.track_id
                    {
                        if let Some(track) = root
                            .queue
                            .current()
                            .filter(|track| track.id == snap.track_id)
                            .cloned()
                        {
                            root.recent_recorded_track_id = snap.track_id.clone();
                            root.record_recent_play(track, cx);
                        }
                    }
                    // 播完自动下一首：按序号判断（循环同一首也不会漏切）。
                    // 注意：正在装载下一首（pending）时「播完」属于旧曲目，
                    // 只消费事件不推进——否则会把 pending 的那首跳过去（收尾瞬间
                    // 手动切歌/插入队列时踩过）。
                    if let Some(deadline) = root.sleep_deadline {
                        if std::time::Instant::now() >= deadline {
                            root.sleep_deadline = None;
                            root.sleep_timer_minutes = 0;
                            root.sleep_after_current = false;
                            root.engine.pause();
                            root.playing = false;
                            root.status = root.tr("睡眠定时结束，已暂停播放").to_string();
                            root.persist_playback_state(cx);
                            cx.notify();
                        }
                    }

                    // Gapless / Crossfade：在自然播完前提前装载下一首。
                    // Crossfade 使用用户配置秒数；仅 Gapless 时提前约 80ms，
                    // 配合已经完成的智能预取可消除 UI finished -> Load 的人为缝隙。
                    let transition_lead = if root.settings.crossfade_seconds > 0 {
                        root.settings.crossfade_seconds as f64
                    } else if root.settings.gapless_playback {
                        0.08
                    } else {
                        0.0
                    };
                    if transition_lead > 0.0
                        && snap.playing
                        && snap.duration_seconds > transition_lead
                        && root.pending_track.is_none()
                        && !root.sleep_after_current
                        && root.sleep_deadline.is_none()
                        && root.transition_triggered_track_id != snap.track_id
                        && snap.duration_seconds - snap.position_seconds <= transition_lead
                    {
                        root.transition_triggered_track_id = snap.track_id.clone();
                        root.next_track(cx);
                        return;
                    }

                    if snap.finished && snap.finished_seq != root.last_finished_seq {
                        root.last_finished_seq = snap.finished_seq;
                        if root.pending_track.is_none() {
                            if root.sleep_after_current {
                                root.sleep_after_current = false;
                                root.sleep_deadline = None;
                                root.sleep_timer_minutes = 0;
                                root.engine.pause();
                                root.playing = false;
                                root.status = root.tr("当前歌曲播放结束，已暂停").to_string();
                                root.persist_playback_state(cx);
                                cx.notify();
                            } else {
                                root.next_track(cx);
                            }
                        }
                    }
                    if last_fast_patrol.elapsed() >= std::time::Duration::from_secs(5) {
                        last_fast_patrol = std::time::Instant::now();
                        root.spawn_prefetch(cx);
                        root.process_pending_downloads(cx);
                        root.persist_playback_state(cx);
                    }
                    if last_trim_patrol.elapsed() >= std::time::Duration::from_secs(25) {
                        last_trim_patrol = std::time::Instant::now();
                        root.trim_cache_if_needed(cx);
                    }
                    root.load_more_recommendation(cx);
                });
            }
        })
        .detach();
    }

    /// 打开抽屉时把滚动位置锚到「正在播放」这一行。
    pub fn anchor_queue_scroll(&self) {
        let row = crate::ui::player_bar::now_playing_slot(self);
        self.queue_scroll
            .scroll_to_item(row, gpui::ScrollStrategy::Center);
    }

    /// 从队列移除某一首（右键菜单）。正在播放的那首不允许移除：
    /// 它还挂在引擎上，移除后「队列当前项」与「实际在播」会分叉。
    pub fn remove_from_queue(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == self.queue.index() {
            self.queue_menu = None;
            self.status = self
                .tr("正在播放的曲目不能从队列移除，可直接点「下一首」")
                .to_string();
            cx.notify();
            return;
        }
        if self.queue.remove(index).is_some() {
            self.queue_menu = None;
            self.sync_queue_cache();
            cx.notify();
        }
    }

    pub fn move_queue_item(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if self.queue.move_track(from, to) {
            self.queue_menu = None;
            self.sync_queue_cache();
            self.persist_playback_state(cx);
            self.spawn_prefetch(cx);
            self.status = self.tr("播放队列顺序已更新").to_string();
            cx.notify();
        }
    }

    pub fn set_sleep_timer_minutes(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.sleep_after_current = false;
        self.sleep_timer_minutes = minutes;
        self.sleep_deadline = if minutes == 0 {
            None
        } else {
            Some(std::time::Instant::now() + std::time::Duration::from_secs(minutes as u64 * 60))
        };
        self.sleep_menu_open = false;
        self.status = if minutes == 0 {
            self.tr("睡眠定时已关闭").to_string()
        } else {
            self.localized("睡眠定时：{} 分钟", &[minutes.to_string()])
        };
        cx.notify();
    }

    pub fn set_sleep_after_current(&mut self, cx: &mut Context<Self>) {
        self.sleep_deadline = None;
        self.sleep_timer_minutes = 0;
        self.sleep_after_current = true;
        self.sleep_menu_open = false;
        self.status = self.tr("将在当前歌曲结束后暂停").to_string();
        cx.notify();
    }

    pub fn sleep_timer_label(&self) -> String {
        if self.sleep_after_current {
            return self.tr("播完当前歌曲").to_string();
        }
        if let Some(deadline) = self.sleep_deadline {
            let seconds = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            if seconds > 0 {
                return self.localized("剩余 {} 分钟", &[seconds.div_ceil(60).to_string()]);
            }
        }
        self.tr("睡眠定时").to_string()
    }

    pub fn open_mini_player(&mut self, cx: &mut Context<Self>) {
        let root = cx.entity();
        cx.defer(move |cx| crate::ui::mini_player::open(root, cx));
        self.status = self.tr("已打开迷你播放器").to_string();
        cx.notify();
    }

    pub fn open_desktop_lyrics(&mut self, cx: &mut Context<Self>) {
        if let Some(track) = self
            .pending_track
            .clone()
            .or_else(|| self.queue.current().cloned())
        {
            self.load_lyrics(track, false, cx);
        }
        let root = cx.entity();
        cx.defer(move |cx| crate::ui::desktop_lyrics::toggle(root, cx));
    }

    /// 队列变化后刷新快照（抽屉渲染只读它，不再每帧 to_vec）。
    pub(crate) fn sync_queue_cache(&mut self) {
        let revision = self.queue.revision();
        if self.queue_cache.0 != revision {
            let tracks = self.queue.tracks().to_vec();
            let _ = sodam_core::local_library::record_many(&tracks);
            self.queue_cache = (revision, Arc::new(tracks));
        }
    }

    /// 设置音质档位（`auto` = 按账号权益自动）。换档后重新拉当前曲目的流。
    pub fn set_quality(&mut self, quality: &str, cx: &mut Context<Self>) {
        let value = if quality == "auto" { "" } else { quality };
        self.settings.quality = value.to_string();
        let _ = self.settings.save();
        if let Some(session) = self.session.as_mut() {
            let _ = session.apply(self.settings.clone());
        }
        // 切档后旧档位缓存不能再显示为“已准备”，先重建当前档位索引。
        self.refresh_audio_cache_index(cx);
        // 切档后按新档位重新预取下一首（正在播的这首不受影响）
        self.spawn_prefetch(cx);
    }

    pub fn set_download_quality(&mut self, quality: &str, cx: &mut Context<Self>) {
        self.settings.download_quality = quality.to_string();
        self.status = match self.settings.save() {
            Ok(()) => self.tr("下载音质设置已保存").to_string(),
            Err(err) => self.localized("下载音质保存失败：{err}", &[err.to_string()]),
        };
        cx.notify();
    }

    pub fn set_download_format(&mut self, format: &str, cx: &mut Context<Self>) {
        self.settings.download_format = format.to_string();
        self.status = match self.settings.save() {
            Ok(()) => self.tr("下载格式设置已保存").to_string(),
            Err(err) => self.localized("下载格式保存失败：{err}", &[err.to_string()]),
        };
        cx.notify();
    }

    pub fn choose_download_directory(&mut self, cx: &mut Context<Self>) {
        if !self.download_inflight.is_empty() {
            self.status = self
                .tr("有下载任务正在处理，请稍后更改下载目录")
                .to_string();
            cx.notify();
            return;
        }
        if std::env::var_os("SODAM_DOWNLOAD_DIR").is_some() {
            self.status = self
                .tr("下载目录被 SODAM_DOWNLOAD_DIR 环境变量覆盖，请先取消该变量")
                .to_string();
            cx.notify();
            return;
        }
        let old_dir = sodam_core::downloads::download_dir_for(&self.settings.download_dir);
        let mut settings = self.settings.clone();
        let initial = old_dir.clone();
        let work = cx.background_spawn(async move {
            let Some(selected) = choose_directory_dialog(&initial)? else {
                return Ok::<Option<Settings>, anyhow::Error>(None);
            };
            sodam_core::downloads::relocate_download_dir(&old_dir, &selected)?;
            settings.download_dir = selected.display().to_string();
            settings.save()?;
            Ok(Some(settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                match result {
                    Ok(Some(settings)) => {
                        root.settings = settings;
                        root.status = root.tr("下载目录已更新").to_string();
                        root.refresh_downloads(cx);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        root.status = root.localized("更改下载目录失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn reset_download_directory(&mut self, cx: &mut Context<Self>) {
        if !self.download_inflight.is_empty() {
            self.status = self
                .tr("有下载任务正在处理，请稍后更改下载目录")
                .to_string();
            cx.notify();
            return;
        }
        if std::env::var_os("SODAM_DOWNLOAD_DIR").is_some() {
            self.status = self
                .tr("下载目录被 SODAM_DOWNLOAD_DIR 环境变量覆盖，请先取消该变量")
                .to_string();
            cx.notify();
            return;
        }
        let old_dir = sodam_core::downloads::download_dir_for(&self.settings.download_dir);
        let new_dir = sodam_core::downloads::default_download_dir();
        let mut settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::downloads::relocate_download_dir(&old_dir, &new_dir)?;
            settings.download_dir.clear();
            settings.save()?;
            Ok::<Settings, anyhow::Error>(settings)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                match result {
                    Ok(settings) => {
                        root.settings = settings;
                        root.status = root.tr("下载目录已恢复默认").to_string();
                        root.refresh_downloads(cx);
                    }
                    Err(err) => {
                        root.status =
                            root.localized("恢复默认下载目录失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_lyrics_font_size(&mut self, size: u32, cx: &mut Context<Self>) {
        self.settings.lyrics_font_size = size.clamp(14, 30);
        self.status = match self.settings.save() {
            Ok(()) => self.tr("歌词字号设置已保存").to_string(),
            Err(err) => self.localized("歌词设置保存失败：{err}", &[err.to_string()]),
        };
        let message = self.status.clone();
        self.toast(message, cx);
    }

    pub fn set_lyrics_line_height(&mut self, height: u32, cx: &mut Context<Self>) {
        self.settings.lyrics_line_height = height.clamp(24, 52);
        self.status = match self.settings.save() {
            Ok(()) => self.tr("歌词行距设置已保存").to_string(),
            Err(err) => self.localized("歌词设置保存失败：{err}", &[err.to_string()]),
        };
        let message = self.status.clone();
        self.toast(message, cx);
    }

    pub fn set_lyrics_offset_ms(&mut self, offset: i64, cx: &mut Context<Self>) {
        self.settings.lyrics_offset_ms = offset.clamp(-3000, 3000);
        self.status = match self.settings.save() {
            Ok(()) => self.localized(
                "歌词偏移：{} ms",
                &[self.settings.lyrics_offset_ms.to_string()],
            ),
            Err(err) => self.localized("歌词设置保存失败：{err}", &[err.to_string()]),
        };
        let message = self.status.clone();
        self.toast(message, cx);
    }

    pub fn set_prefetch_adaptive(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.prefetch_adaptive = enabled;
        if enabled && self.settings.prefetch_count == 0 {
            self.settings.prefetch_count = 3;
        }
        self.status = match self.settings.save() {
            Ok(()) => {
                if enabled {
                    self.localized(
                        "自适应预加载：至少 {} 分钟",
                        &[self.settings.prefetch_minutes.to_string()],
                    )
                } else {
                    self.localized(
                        "固定预加载：前方 {} 首",
                        &[self.settings.prefetch_count.to_string()],
                    )
                }
            }
            Err(err) => self.localized("预加载设置保存失败：{err}", &[err.to_string()]),
        };
        self.spawn_prefetch(cx);
        cx.notify();
    }

    pub fn set_prefetch_minutes(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.settings.prefetch_minutes = minutes.clamp(5, 30);
        self.settings.prefetch_adaptive = true;
        self.status = match self.settings.save() {
            Ok(()) => self.localized(
                "自适应预加载：至少 {} 分钟",
                &[self.settings.prefetch_minutes.to_string()],
            ),
            Err(err) => self.localized("预加载设置保存失败：{err}", &[err.to_string()]),
        };
        self.spawn_prefetch(cx);
        cx.notify();
    }

    pub fn set_offline_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.offline_mode = enabled;
        if enabled {
            self.cover_pool.clear_pending();
        }
        self.status = match self.settings.save() {
            Ok(()) => {
                if enabled {
                    self.tr("已进入离线模式：只播放本地缓存").to_string()
                } else {
                    self.tr("已退出离线模式").to_string()
                }
            }
            Err(err) => self.localized("离线模式保存失败：{err}", &[err.to_string()]),
        };
        if !enabled {
            self.spawn_prefetch(cx);
        }
        let message = self.status.clone();
        self.toast(message, cx);
    }

    pub fn set_prefetch_count(&mut self, count: usize, cx: &mut Context<Self>) {
        self.settings.prefetch_count = count.min(MAX_PREFETCH_COUNT);
        self.status = match self.settings.save() {
            Ok(()) => {
                if self.settings.prefetch_count == 0 {
                    self.tr("智能预加载已关闭").to_string()
                } else {
                    self.localized(
                        "智能预加载：保持前方 {} 首",
                        &[self.settings.prefetch_count.to_string()],
                    )
                }
            }
            Err(err) => self.localized("预加载设置保存失败：{err}", &[err.to_string()]),
        };
        if self.settings.prefetch_count > 0 {
            self.spawn_prefetch(cx);
        }
        cx.notify();
    }

    pub fn set_prefetch_concurrency(&mut self, count: usize, cx: &mut Context<Self>) {
        self.settings.prefetch_concurrency = count.clamp(1, MAX_PREFETCH_CONCURRENCY);
        self.status = match self.settings.save() {
            Ok(()) => self.localized(
                "缓存并行数：{} 个任务",
                &[self.settings.prefetch_concurrency.to_string()],
            ),
            Err(err) => self.localized("缓存并行数保存失败：{err}", &[err.to_string()]),
        };
        self.spawn_prefetch(cx);
        cx.notify();
    }

    pub fn set_cache_limit_gb(&mut self, limit_gb: u64, cx: &mut Context<Self>) {
        self.settings.cache_limit_gb = limit_gb;
        self.status = match self.settings.save() {
            Ok(()) => {
                if limit_gb == 0 {
                    self.tr("播放缓存上限：不限制").to_string()
                } else {
                    self.localized("播放缓存上限：{} GB", &[limit_gb.to_string()])
                }
            }
            Err(err) => self.localized("缓存设置保存失败：{err}", &[err.to_string()]),
        };
        self.trim_cache_if_needed(cx);
        cx.notify();
    }

    /// 后台扫描播放缓存，渲染层只读 cached_ids。
    pub(crate) fn refresh_audio_cache_index(&mut self, cx: &mut Context<Self>) {
        if self.cache_index_loading {
            return;
        }
        self.cache_index_loading = true;
        let quality = self.settings.quality.clone();
        let work = cx.background_spawn(async move {
            sodam_core::audio::cached_audio_ids_for_quality(&quality)
        });
        cx.spawn(async move |this, cx| {
            let ids = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_index_loading = false;
                root.cached_ids = Arc::new(ids);
                cx.notify();
            });
        })
        .detach();
    }

    /// LRU 自动裁剪播放缓存 + 封面缓存；下载目录不在这里，永远不会被自动清理。
    pub(crate) fn trim_cache_if_needed(&mut self, cx: &mut Context<Self>) {
        let limit_gb = self.settings.cache_limit_gb;
        if limit_gb == 0 {
            self.cache_trim_pending = false;
            return;
        }
        if self.cache_trim_inflight {
            self.cache_trim_pending = true;
            return;
        }
        self.cache_trim_inflight = true;
        self.cache_trim_pending = false;
        let max_bytes = limit_gb.saturating_mul(1024 * 1024 * 1024);
        let mut protected = self.prefetch_inflight.clone();
        if let Some(track) = self.queue.current() {
            protected.insert(track.id.clone());
        }
        if let Some(track) = &self.pending_track {
            protected.insert(track.id.clone());
        }
        let work = cx.background_spawn(async move {
            sodam_core::audio::trim_audio_cache(max_bytes, &protected)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_trim_inflight = false;
                if result.removed_assets > 0 || result.removed_bytes > 0 {
                    root.status = root.localized(
                        "已自动清理 {} 个旧缓存",
                        &[result.removed_assets.to_string()],
                    );
                    root.refresh_audio_cache_index(cx);
                    root.refresh_cache_stats(cx);
                }
                if root.cache_trim_pending {
                    root.cache_trim_pending = false;
                    root.trim_cache_if_needed(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 把队列、当前曲目和进度写到独立状态文件，供下次启动恢复。
    pub(crate) fn persist_playback_state(&mut self, cx: &mut Context<Self>) {
        if self.playback_state_save_inflight
            || self.queue.is_empty()
            || self.restore_seek_seconds.is_some()
        {
            return;
        }
        self.playback_state_save_inflight = true;
        let snapshot = self.engine.snapshot();
        let current_id = self.queue.current().map(|track| track.id.as_str());
        let position_seconds = if current_id == Some(snapshot.track_id.as_str()) {
            snapshot.position_seconds
        } else {
            0.0
        };
        let state = sodam_core::PlaybackState {
            queue: self.queue.tracks().to_vec(),
            index: self.queue.index(),
            mode: self.queue.mode,
            position_seconds,
            was_playing: self.playing || self.pending_track.is_some(),
            ..Default::default()
        };
        let work = cx.background_spawn(async move { state.save() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, _cx| {
                root.playback_state_save_inflight = false;
                if let Err(err) = result {
                    if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                        eprintln!("[player] 保存播放恢复状态失败：{err}");
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn save_playback_state_now(&self) {
        if self.queue.is_empty() {
            sodam_core::PlaybackState::clear();
            return;
        }
        let snapshot = self.engine.snapshot();
        let current_id = self.queue.current().map(|track| track.id.as_str());
        let position_seconds = if current_id == Some(snapshot.track_id.as_str()) {
            snapshot.position_seconds
        } else {
            0.0
        };
        let state = sodam_core::PlaybackState {
            queue: self.queue.tracks().to_vec(),
            index: self.queue.index(),
            mode: self.queue.mode,
            position_seconds,
            was_playing: self.playing || self.pending_track.is_some(),
            ..Default::default()
        };
        if let Err(err) = state.save() {
            if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                eprintln!("[player] 退出前保存播放状态失败：{err}");
            }
        }
    }

    /// 队列前方缓存状态：（已缓存、正在预取、目标数）。
    ///
    /// 与实际预取策略一致：处于失败冷却的曲目不占目标名额，会继续向后看。
    pub fn prefetch_buffer_status(&self) -> (usize, usize, usize) {
        if self.settings.offline_mode {
            return (0, 0, 0);
        }
        let target = prefetch_target_count(
            &self.queue,
            self.settings.prefetch_count,
            self.settings.prefetch_adaptive,
            self.settings.prefetch_minutes,
        );
        if target == 0 {
            return (0, 0, 0);
        }
        let scan_count = target.saturating_mul(3).max(target);
        let mut ready = 0usize;
        let mut inflight = 0usize;
        let mut covered = 0usize;
        let mut available = 0usize;

        for track in self.queue.peek_ahead(scan_count) {
            if covered >= target {
                break;
            }
            let cooling_down = self
                .prefetch_failed
                .get(&track.id)
                .is_some_and(|failed_at| failed_at.elapsed() < PREFETCH_RETRY_COOLDOWN);
            if cooling_down {
                continue;
            }

            available += 1;
            if self.cached_ids.contains(&track.id) {
                ready += 1;
                covered += 1;
            } else if self.prefetch_inflight.contains(&track.id) {
                inflight += 1;
                covered += 1;
            } else {
                // 这首还没有准备好，但它是目标窗口中的有效曲目。
                covered += 1;
            }
        }

        (ready, inflight, target.min(available))
    }

    fn download_quality_preference(&self) -> String {
        match self
            .settings
            .download_quality
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "follow" => {
                let playback = self.settings.quality.trim();
                format!(
                    "follow:{}",
                    if playback.is_empty() {
                        "auto"
                    } else {
                        playback
                    }
                )
            }
            value => value.to_string(),
        }
    }

    fn download_output_format(&self) -> String {
        match self
            .settings
            .download_format
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "mp3" => "mp3".to_string(),
            "flac" => "flac".to_string(),
            _ => "source".to_string(),
        }
    }

    /// 按比例跳转播放位置（0.0~1.0）。
    pub fn seek_fraction(&mut self, fraction: f32) {
        let snapshot = self.engine.snapshot();
        if snapshot.duration_seconds <= 0.0 {
            return;
        }
        let target = snapshot.duration_seconds * fraction.clamp(0.0, 1.0) as f64;
        self.engine.seek(target);
    }

    /// 设置音量（0.0~1.0）。
    pub fn set_volume(&mut self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        self.engine.set_volume(volume);
        if volume > 0.0 {
            self.volume_before_mute = volume;
        }
    }

    /// 静音 / 恢复。
    pub fn toggle_mute(&mut self) {
        let current = self.engine.snapshot().volume;
        if current > 0.001 {
            self.volume_before_mute = current;
            self.engine.set_volume(0.0);
        } else {
            self.engine.set_volume(if self.volume_before_mute <= 0.001 {
                1.0
            } else {
                self.volume_before_mute
            });
        }
    }

    /// 跳到队列中的某一首并播放。
    pub fn jump_in_queue(&mut self, index: usize, cx: &mut Context<Self>) {
        if std::env::var("SODAM_PLAYER_LOG").is_ok() {
            eprintln!("[player] 队列跳转 → #{index}");
        }
        if self.queue.jump(index).is_some() {
            self.sync_queue_cache();
            self.start_track(cx);
        }
    }

    /// 创建二维码并在后台轮询扫码状态；成功后写入 Cookie。
    pub fn start_login(&mut self, cx: &mut Context<Self>) {
        self.start_login_inner(true, cx);
    }

    fn start_login_inner(&mut self, reset_budget: bool, cx: &mut Context<Self>) {
        let language = self.language;
        let settings = self.settings.clone();
        self.login_epoch = self.login_epoch.wrapping_add(1);
        let epoch = self.login_epoch;
        if reset_budget {
            self.login_refreshed_at = None;
            self.login_auto_refresh_count = 0;
        }
        // 让 libresoda 将本次二维码会话的 device_id/install_id 写到私有临时状态，
        // 登录成功后迁移到 config.json，避免 VIP 取流缺少匹配设备指纹。
        let qr_state_path = Settings::config_path().with_file_name("qr-state.json");
        std::env::set_var("SODA_QR_STATE", &qr_state_path);
        self.login = LoginState::Loading;
        cx.notify();

        let create_settings = settings.clone();
        let create =
            cx.background_spawn(async move { Session::new(create_settings).create_qr_login() });
        cx.spawn(async move |this, cx| {
            let created = match create.await {
                Ok(created) => created,
                Err(err) => {
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != epoch {
                            return;
                        }
                        root.login = LoginState::Failed(
                            root.localized("创建二维码失败：{err}", &[err.to_string()]),
                        );
                        root.status = language
                            .text("创建二维码失败，可点「重新获取二维码」重试")
                            .to_string();
                        cx.notify();
                    });
                    return;
                }
            };
            let matrix = match sodam_core::login::qr_matrix(&created.scan_url) {
                Ok(matrix) => matrix,
                Err(err) => {
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != epoch {
                            return;
                        }
                        root.login = LoginState::Failed(
                            root.localized("二维码编码失败：{err}", &[err.to_string()]),
                        );
                        cx.notify();
                    });
                    return;
                }
            };
            let token = created.token.clone();
            let _ = this.update(cx, |root, cx| {
                if root.login_epoch != epoch {
                    return;
                }
                root.login = LoginState::Waiting {
                    matrix,
                    token: token.clone(),
                    status: language.text("等待扫码…").to_string(),
                };
                root.status = language.text("请用汽水音乐 App 扫码并确认").to_string();
                cx.notify();
            });

            // 轮询：libresoda 内部有 2.5s 最小间隔 + 5s 限流冷却
            // 二次验证窗口只自动拉起一次（误关可重试登录流程）；完成后轮询自动领取结果
            let mut verify_window_opened = false;
            for _ in 0..80 {
                // 6 秒一次：3 秒会触发服务端限流（error_code=7），确认握手会被丢掉
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(6))
                    .await;
                let same_epoch = this
                    .update(cx, |root, _cx| root.login_epoch == epoch)
                    .unwrap_or(false);
                if !same_epoch {
                    return;
                }
                let poll_settings = settings.clone();
                let poll_token = token.clone();
                let poll = cx.background_spawn(async move {
                    Session::new(poll_settings).check_qr_login(&poll_token)
                });
                let result = match poll.await {
                    Ok(result) => result,
                    Err(err) => {
                        // 单次失败（限流 / 网络抖动）不该结束整个登录流程，继续等下一轮
                        let _ = this.update(cx, |root, cx| {
                            if root.login_epoch != epoch {
                                return;
                            }
                            if let LoginState::Waiting { status, .. } = &mut root.login {
                                *status = language
                                    .textf("轮询异常（会自动重试）：{err}", &[err.to_string()]);
                            }
                            cx.notify();
                        });
                        continue;
                    }
                };
                let status = if result.message.trim().is_empty() {
                    status_label(result.status, language).to_string()
                } else {
                    result.message.clone()
                };
                let cookie = result.cookie.trim().to_string();
                let finished = result.is_finished();
                if finished {
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != epoch {
                            return;
                        }
                        match root.session.as_mut() {
                            Some(session) => {
                                let mut next = session.settings().clone();
                                next.cookie = cookie.clone();
                                if let Some((device_id, iid, fp)) = qr_device_credentials() {
                                    next.device_id = device_id;
                                    next.iid = iid;
                                    next.fp = fp;
                                }
                                match session.apply(next) {
                                    Ok(()) => {
                                        root.settings = session.settings().clone();
                                        root.status = language
                                            .text("登录成功，正在读取账号信息…")
                                            .to_string();
                                    }
                                    Err(err) => {
                                        root.set_status(
                                            "登录成功但保存失败：{err}",
                                            &[err.to_string()],
                                        );
                                    }
                                }
                            }
                            None => {
                                root.status = language.text("登录成功（会话未初始化）").to_string()
                            }
                        }
                        clear_qr_device_state();
                        root.login = LoginState::Idle;
                        root.login_modal_open = false;
                        root.reset_scene_state();
                        root.refresh_account(cx);
                        if root.active_provider() == MusicProvider::Soda {
                            root.load_liked_ids(cx);
                            root.load_home_daily_tracks(cx);
                            if matches!(root.nav, Nav::Home | Nav::Scenes) {
                                root.load_scenes(cx);
                            }
                        }
                        cx.notify();
                    });
                    return;
                }
                if result.rate_limited {
                    // 被限流就再多等一会儿，避免继续加压
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(9))
                        .await;
                }
                let expired = result.is_terminal_failure();
                if result.need_second_verify && !verify_window_opened {
                    let still_current = this
                        .update(cx, |root, _cx| root.login_epoch == epoch)
                        .unwrap_or(false);
                    if still_current {
                        verify_window_opened = true;
                        // 自动拉起验证窗口（libresoda 会经签名页桥接官方验证组件）；
                        // 用户在窗口里完成验证后，下一次轮询会拿到登录成功
                        let open_settings = settings.clone();
                        let open_token = token.clone();
                        let open = cx.background_spawn(async move {
                            Session::new(open_settings).open_second_verify(&open_token)
                        });
                        let message = match open.await {
                            Ok(_) => language
                                .text("已打开二次验证窗口，请在其中完成验证")
                                .to_string(),
                            Err(err) => language.textf(
                                "打开二次验证窗口失败：{err}，请改用官方客户端导出 Cookie",
                                &[err.to_string()],
                            ),
                        };
                        let _ = this.update(cx, |root, cx| {
                            if root.login_epoch != epoch {
                                return;
                            }
                            root.status = message;
                            cx.notify();
                        });
                    }
                }
                let _ = this.update(cx, |root, cx| {
                    if root.login_epoch != epoch {
                        return;
                    }
                    if let LoginState::Waiting { status: slot, .. } = &mut root.login {
                        *slot = status;
                    }
                    cx.notify();
                });
                if expired {
                    // 过期只在弹层仍开着、未短时间反复过期且未超出自动换码次数时自动换一张新码
                    let _ = this.update(cx, |root, cx| {
                        if root.login_epoch != epoch || !root.login_modal_open {
                            return;
                        }
                        let now = std::time::Instant::now();
                        let too_soon = root
                            .login_refreshed_at
                            .is_some_and(|at| now.saturating_duration_since(at).as_secs() < 30);
                        if too_soon || root.login_auto_refresh_count >= 3 {
                            root.login = LoginState::Failed(
                                language
                                    .text("二维码反复过期，请点击「重新获取二维码」")
                                    .to_string(),
                            );
                            root.status = language
                                .text("二维码已过期，可点击「重新获取二维码」")
                                .to_string();
                            cx.notify();
                            return;
                        }
                        root.login_refreshed_at = Some(now);
                        root.login_auto_refresh_count =
                            root.login_auto_refresh_count.saturating_add(1);
                        root.status = language.text("二维码已过期，正在自动换新码…").to_string();
                        root.start_login_inner(false, cx);
                    });
                    return;
                }
            }
            let _ = this.update(cx, |root, cx| {
                if root.login_epoch != epoch || !root.login_modal_open {
                    return;
                }
                root.login = LoginState::Failed(
                    language
                        .text("扫码等待超时，请点击「重新获取二维码」")
                        .to_string(),
                );
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取账号信息，并在用户没有手动指定音质时按 VIP 情况自动选最高档。
    pub fn refresh_account(&mut self, cx: &mut Context<Self>) {
        if self.settings.cookie.trim().is_empty() {
            return;
        }
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move { Session::new(settings).fetch_account() });
        cx.spawn(async move |this, cx| {
            let account = work.await;
            let _ = this.update(cx, |root, cx| {
                match account {
                    Ok(info) => {
                        let vip = info.vip;
                        if !info.avatar_url.trim().is_empty() {
                            root.ensure_covers(std::slice::from_ref(&info.avatar_url.clone()), cx);
                        }
                        root.account = Some(info.clone());
                        root.login = LoginState::LoggedIn(info.clone());
                        // 账号请求成功说明网络就绪；若收藏 ids 此前拉取失败，自动重试。
                        if root.liked_ids_failed {
                            root.load_liked_ids(cx);
                        }
                        root.set_status(
                            "已登录：{}（{}）",
                            &[
                                if info.nickname.is_empty() {
                                    root.tr("账号")
                                } else {
                                    info.nickname.as_str()
                                }
                                .to_string(),
                                if vip {
                                    root.tr("VIP")
                                } else {
                                    root.tr("非 VIP")
                                }
                                .to_string(),
                            ],
                        );
                        if let Some(session) = root.session.as_mut() {
                            match session.refresh_quality(vip) {
                                Ok(Some(quality)) => {
                                    root.settings = session.settings().clone();
                                    root.status = root.localized(
                                        "{}；音质已按权益自动设为 {}",
                                        &[root.status.clone(), quality.to_string()],
                                    );
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    root.status = root
                                        .localized("音质偏好保存失败：{err}", &[err.to_string()])
                                }
                            }
                        }
                    }
                    Err(err) => {
                        root.status = root.localized("读取账号信息失败：{err}", &[err.to_string()])
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 设置界面主题并写入配置；一旦手动选择，不再跟随系统。
    pub fn set_ui_theme(&mut self, theme: ThemeKind, cx: &mut Context<Self>) {
        self.theme = theme;
        self.theme_follows_system = false;
        self.theme_transition_seq = self.theme_transition_seq.wrapping_add(1);
        self.settings.theme = theme.key().to_string();
        let save_result = self.settings.save();
        theme::set_theme(theme);
        let name = self.tr(theme.name_zh()).to_string();
        self.status = match save_result {
            Ok(()) => self.localized("主题已切换为：{}", &[name]),
            Err(err) => self.localized("主题已切换，但保存失败：{err}", &[err.to_string()]),
        };
        let msg = self.status.clone();
        self.toast(msg, cx);
    }

    /// 恢复主题跟随系统深浅色。
    pub fn set_theme_system(&mut self, cx: &mut Context<Self>) {
        self.theme_follows_system = true;
        self.theme_transition_seq = self.theme_transition_seq.wrapping_add(1);
        self.theme = theme::theme_from_appearance(cx.window_appearance());
        self.settings.theme = "system".to_string();
        let _ = self.settings.save();
        theme::set_theme(self.theme);
        let msg = self.tr("主题已设为跟随系统").to_string();
        self.toast(msg, cx);
    }

    /// 依次循环切换五套中式美学主题。
    pub fn cycle_theme(&mut self, cx: &mut Context<Self>) {
        let next = self.theme.next();
        self.set_ui_theme(next, cx);
    }

    /// 切换沉浸窗口模式并持久化。
    pub fn set_window_mode(&mut self, mode: theme::WindowMode, cx: &mut Context<Self>) {
        if self.window_mode == mode {
            return;
        }
        self.window_mode = mode;
        self.fullscreen_controls_visible = true;
        self.fullscreen_last_interaction = std::time::Instant::now();
        self.immersive_menu_open = false;
        self.lyrics_last_scrolled_index = None;
        self.lyrics_manual_scroll_until = None;
        self.lyrics_scroll.0.borrow_mut().last_item_size = None;
        self.nav_transition_seq = self.nav_transition_seq.wrapping_add(1);
        self.settings.window_mode = mode.key().to_string();
        let _ = self.settings.save();
        let label = self.tr(mode.label_zh()).to_string();
        let msg = self.localized("显示模式：{}", &[label]);
        self.toast(msg, cx);
    }

    /// 手动收起或展开左侧功能栏并持久化。
    pub fn set_sidebar_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        if self.settings.sidebar_collapsed == collapsed {
            return;
        }
        self.settings.sidebar_collapsed = collapsed;
        let _ = self.settings.save();
        cx.notify();
    }

    pub fn toggle_sidebar_collapsed(&mut self, cx: &mut Context<Self>) {
        let next = !self.settings.sidebar_collapsed;
        self.set_sidebar_collapsed(next, cx);
    }

    /// 开启/关闭封面动态流光取色。
    pub fn set_dynamic_cover_color(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.dynamic_cover_color = enabled;
        theme::set_dynamic_cover_color(enabled);
        self.theme_transition_seq = self.theme_transition_seq.wrapping_add(1);
        if !enabled {
            self.displayed_ambient_rgb = None;
        } else {
            let target = self
                .pending_track
                .as_ref()
                .or_else(|| self.queue.current())
                .and_then(|track| self.ambient_colors.get(&track.cover).copied());
            if let Some((r, g, b)) = target {
                self.displayed_ambient_rgb = Some((f32::from(r), f32::from(g), f32::from(b)));
            }
        }
        let _ = self.settings.save();
        let msg = if enabled {
            self.tr("封面动态流光染色已开启").to_string()
        } else {
            self.tr("封面动态流光染色已关闭").to_string()
        };
        self.toast(msg, cx);
    }

    pub(crate) fn maybe_smooth_scroll_lyrics(&mut self, cx: &mut Context<Self>) {
        let curr_vp = self
            .lyrics_scroll
            .0
            .borrow()
            .last_item_size
            .map(|s| (f32::from(s.item.width), f32::from(s.item.height)))
            .unwrap_or((0.0, 0.0));
        let vp_changed = curr_vp.1 > 1.0
            && ((curr_vp.0 - self.lyrics_last_viewport.0).abs() > 8.0
                || (curr_vp.1 - self.lyrics_last_viewport.1).abs() > 8.0);
        if vp_changed {
            self.lyrics_last_viewport = curr_vp;
        }
        if vp_changed
            || self.lyrics_active != self.lyrics_last_scrolled_index
            || self.lyrics_track_id != self.lyrics_last_scrolled_track
        {
            self.scroll_lyrics_to_active(cx);
        }
    }

    /// 平滑滚动歌词到当前高亮行（尊重 4 秒用户手动滚轮浏览保护期）。
    pub(crate) fn scroll_lyrics_to_active(&mut self, cx: &mut Context<Self>) {
        if !(self.nav == Nav::Lyrics || self.window_mode == theme::WindowMode::Fullscreen) {
            return;
        }
        let Some(active) = self.lyrics_active else {
            return;
        };
        if self
            .lyrics_manual_scroll_until
            .is_some_and(|until| std::time::Instant::now() < until)
        {
            return;
        }
        let pad_rows = crate::views::lyrics::LYRICS_PAD_ROWS;
        let total_rows = self.lyrics.len() + pad_rows * 2;
        if total_rows == 0 {
            return;
        }
        let target_row = active + pad_rows;
        let last_size = self.lyrics_scroll.0.borrow().last_item_size;
        let Some(last_size) = last_size else {
            self.lyrics_scroll
                .scroll_to_item(target_row, gpui::ScrollStrategy::Center);
            self.lyrics_last_scrolled_index = Some(active);
            self.lyrics_last_scrolled_track = self.lyrics_track_id.clone();
            return;
        };
        let viewport_h = f32::from(last_size.item.height);
        let contents_h = f32::from(last_size.contents.height);
        if viewport_h <= 1.0 || contents_h <= viewport_h {
            self.lyrics_last_scrolled_index = Some(active);
            self.lyrics_last_scrolled_track = self.lyrics_track_id.clone();
            return;
        }
        let item_h = contents_h / total_rows as f32;
        let item_center = (target_row as f32 + 0.5) * item_h;
        let max_scroll = (contents_h - viewport_h).max(0.0);
        let target_y = -(item_center - viewport_h * 0.5).clamp(0.0, max_scroll);

        self.lyrics_last_scrolled_index = Some(active);
        self.lyrics_last_scrolled_track = self.lyrics_track_id.clone();

        if !theme::motion_enabled() {
            let base = self.lyrics_scroll.0.borrow().base_handle.clone();
            base.set_offset(gpui::point(gpui::px(0.0), gpui::px(target_y)));
            cx.notify();
            return;
        }

        self.lyrics_scroll_anim_seq = self.lyrics_scroll_anim_seq.wrapping_add(1);
        let anim_seq = self.lyrics_scroll_anim_seq;
        cx.spawn(async move |this, cx| {
            for _ in 0..24 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(16))
                    .await;
                let mut should_continue = false;
                let _ = this.update(cx, |root, cx| {
                    if root.lyrics_scroll_anim_seq != anim_seq {
                        return;
                    }
                    if root
                        .lyrics_manual_scroll_until
                        .is_some_and(|until| std::time::Instant::now() < until)
                    {
                        return;
                    }
                    let base = root.lyrics_scroll.0.borrow().base_handle.clone();
                    let curr_y = f32::from(base.offset().y);
                    let delta = target_y - curr_y;
                    if delta.abs() <= 0.8 {
                        base.set_offset(gpui::point(gpui::px(0.0), gpui::px(target_y)));
                        cx.notify();
                        return;
                    }
                    let next_y = curr_y + delta * 0.24;
                    base.set_offset(gpui::point(gpui::px(0.0), gpui::px(next_y)));
                    cx.notify();
                    should_continue = true;
                });
                if !should_continue {
                    break;
                }
            }
        })
        .detach();
    }

    /// 循环切换窗口显示模式（普通 -> 半屏 -> 全屏沉浸 -> 紧凑小窗）。
    pub fn cycle_window_mode(&mut self, cx: &mut Context<Self>) {
        let next = self.window_mode.next();
        if next == theme::WindowMode::Fullscreen && self.nav != Nav::Lyrics {
            self.set_nav(Nav::Lyrics, cx);
        }
        self.set_window_mode(next, cx);
    }

    /// 切换播放页内部视图（双栏 / 歌词 / 队列）。
    pub fn set_playback_view_mode(
        &mut self,
        mode: theme::PlaybackViewMode,
        cx: &mut Context<Self>,
    ) {
        self.playback_view_mode = mode;
        self.settings.playback_view_mode = mode.key().to_string();
        let _ = self.settings.save();
        cx.notify();
    }

    /// 切换内容列表/卡片密度（大卡片 / 标准列表 / 紧凑列表）。
    pub fn set_content_density(&mut self, density: theme::ContentDensity, cx: &mut Context<Self>) {
        self.content_density = density;
        self.settings.content_density = density.key().to_string();
        let _ = self.settings.save();
        let label = self.tr(density.label_zh()).to_string();
        let msg = self.localized("视图密度：{}", &[label]);
        self.toast(msg, cx);
    }

    /// 设置歌词字体族。
    pub fn set_lyrics_font_family(
        &mut self,
        family: theme::LyricsFontFamily,
        cx: &mut Context<Self>,
    ) {
        self.settings.lyrics_font_family = family.key().to_string();
        let _ = self.settings.save();
        let label = self.tr(family.label_zh()).to_string();
        let msg = self.localized("歌词字体：{}", &[label]);
        self.toast(msg, cx);
    }

    /// 设置歌词对齐方式。
    pub fn set_lyrics_align(&mut self, align: theme::LyricsAlign, cx: &mut Context<Self>) {
        self.settings.lyrics_align = align.key().to_string();
        let _ = self.settings.save();
        let label = self.tr(align.label_zh()).to_string();
        let msg = self.localized("歌词对齐：{}", &[label]);
        self.toast(msg, cx);
    }

    /// 开启/关闭底部播放栏内联歌词条。
    pub fn set_bottom_lyrics_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.bottom_lyrics_enabled = enabled;
        let _ = self.settings.save();
        let msg = if enabled {
            self.tr("底部歌词条已开启").to_string()
        } else {
            self.tr("底部歌词条已关闭").to_string()
        };
        self.toast(msg, cx);
    }

    /// 设置全屏沉浸模式样式（`vinyl` / `cover` / `lyrics`）。
    pub fn set_immersive_style(&mut self, style: &str, cx: &mut Context<Self>) {
        let normalized = match style {
            "cover" | "lyrics" | "vinyl" => style,
            _ => "vinyl",
        };
        if self.settings.immersive_style == normalized {
            return;
        }
        self.settings.immersive_style = normalized.to_string();
        let _ = self.settings.save();
        let label = match normalized {
            "cover" => self.tr("经典封面").to_string(),
            "lyrics" => self.tr("纯享歌词").to_string(),
            _ => self.tr("黑胶唱片").to_string(),
        };
        let msg = self.localized("沉浸样式：{}", &[label]);
        self.toast(msg, cx);
    }

    /// 开启/关闭黑胶唱片旋转与唱针入轨动画。
    pub fn set_immersive_vinyl_spin(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.immersive_vinyl_spin = enabled;
        let _ = self.settings.save();
        let msg = if enabled {
            self.tr("黑胶旋转动画已开启").to_string()
        } else {
            self.tr("黑胶旋转动画已关闭").to_string()
        };
        self.toast(msg, cx);
    }

    /// 开启/关闭沉浸模式固定底栏控制条。
    pub fn set_immersive_pin_controls(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.settings.immersive_pin_controls = pinned;
        if pinned {
            self.fullscreen_controls_visible = true;
        }
        let _ = self.settings.save();
        let msg = if pinned {
            self.tr("已固定沉浸控制栏").to_string()
        } else {
            self.tr("已启用闲置自动隐藏控制栏").to_string()
        };
        self.toast(msg, cx);
    }

    /// 开启/关闭动效降级（低性能设备减弱动画）。
    pub fn set_reduced_motion(&mut self, reduced: bool, cx: &mut Context<Self>) {
        self.settings.reduced_motion = reduced;
        theme::set_reduced_motion(reduced);
        let _ = self.settings.save();
        let msg = if reduced {
            self.tr("已开启减弱动效（低负载模式）").to_string()
        } else {
            self.tr("已恢复完整动效").to_string()
        };
        self.toast(msg, cx);
    }

    /// 打开歌词播放页，并按需加载当前（或正在装载）歌曲的歌词。
    pub fn open_lyrics(&mut self, cx: &mut Context<Self>) {
        let track = self
            .pending_track
            .clone()
            .or_else(|| self.queue.current().cloned());
        let Some(track) = track else {
            self.status = self.tr("还没有正在播放的歌曲").to_string();
            cx.notify();
            return;
        };
        if self.nav != Nav::Lyrics {
            self.lyrics_return_nav = Some(self.nav);
        }
        self.set_nav(Nav::Lyrics, cx);
        self.load_lyrics(track, false, cx);
    }

    pub(crate) fn ensure_original_cover(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.settings.offline_mode {
            return;
        }
        let url = url.trim();
        if url.is_empty() || self.original_covers.contains_key(url) {
            return;
        }
        let first_try = match self.original_cover_attempted.lock() {
            Ok(mut attempted) => attempted.insert(url.to_string()),
            Err(_) => false,
        };
        if !first_try {
            return;
        }
        let settings = self.settings.clone();
        let fetch_url = url.to_string();
        let work_url = fetch_url.clone();
        let work = cx.background_spawn(async move {
            let path = Session::new(settings).original_cover_path(&work_url);
            let color = path.as_deref().and_then(sodam_core::color::dominant_color);
            (path, color)
        });
        cx.spawn(async move |this, cx| {
            let (path, color) = work.await;
            let _ = this.update(cx, |root, cx| {
                let mut updated = false;
                if let Some(color) = color {
                    root.ambient_colors.insert(fetch_url.clone(), color);
                    updated = true;
                }
                if let Some(path) = path {
                    root.original_covers.insert(fetch_url.clone(), path.clone());
                    // 原图下载成功但缩略图失败时，列表 / 队列也能立刻拿到封面。
                    if !root.covers.contains_key(&fetch_url) {
                        Arc::make_mut(&mut root.covers).insert(fetch_url.clone(), path);
                    }
                    updated = true;
                }
                if updated {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn load_lyrics(&mut self, track: TrackItem, force: bool, cx: &mut Context<Self>) {
        if !force && self.lyrics_track_id == track.id && !self.lyrics.is_empty() {
            return;
        }
        self.lyrics_request_seq = self.lyrics_request_seq.wrapping_add(1);
        let request_seq = self.lyrics_request_seq;
        self.loading_lyrics = true;
        self.lyrics_error = None;
        self.lyrics_title = track.title.clone();
        self.lyrics_artist = track.artist.clone();
        self.lyrics_cover = track.cover.clone();
        self.lyrics_track_id = track.id.clone();
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.ensure_original_cover(&track.cover, cx);
        self.set_status("正在读取「{}」歌词…", std::slice::from_ref(&track.title));
        cx.notify();

        let settings = self.settings.clone();
        let offline = settings.offline_mode;
        let work_track = track.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            if offline {
                session
                    .cached_lyrics(&work_track.id)
                    .ok_or_else(|| anyhow::anyhow!("离线模式：这首歌没有本地歌词缓存"))
            } else {
                session.lyrics(&work_track)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.lyrics_request_seq != request_seq {
                    return;
                }
                root.loading_lyrics = false;
                match result {
                    Ok(raw) => {
                        root.lyrics = Arc::new(raw);
                        root.lyrics_active = None;
                        root.lyrics_last_scrolled_index = None;
                        root.lyrics_manual_scroll_until = None;
                        root.lyrics_scroll.0.borrow_mut().last_item_size = None;
                        root.status = if root.lyrics.is_empty() {
                            root.localized("「{}」没有可用歌词", std::slice::from_ref(&track.title))
                        } else {
                            root.localized("「{}」歌词已加载", std::slice::from_ref(&track.title))
                        };
                    }
                    Err(err) => {
                        root.lyrics = Arc::new(Vec::new());
                        root.lyrics_active = None;
                        root.lyrics_error = Some(if root.settings.offline_mode {
                            root.tr("离线模式：这首歌没有本地歌词缓存").to_string()
                        } else {
                            err.to_string()
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn activate_recommended_queue(
        &mut self,
        source: RecommendationSource,
        tracks: Vec<TrackItem>,
        label: &str,
        autoplay: bool,
        cx: &mut Context<Self>,
    ) {
        self.queue.replace(tracks, 0);
        self.invalidate_prefetch();
        self.played_history.clear();
        self.playback_error = None;
        self.queue_origin = match source.scene.as_ref() {
            Some(scene) => QueueOrigin::FeedMode(scene.sub_queue_type.clone()),
            None => QueueOrigin::Feed,
        };
        self.recommendation = Some(source);
        self.sync_queue_cache();
        let covers: Vec<String> = self
            .queue
            .tracks()
            .iter()
            .map(|track| track.cover.clone())
            .collect();
        self.set_status("已切换到{}队列", &[label.to_string()]);
        self.ensure_covers(&covers, cx);
        self.open_lyrics(cx);
        if autoplay {
            self.start_track(cx);
        } else {
            self.pause_pending(cx);
        }
    }

    pub(crate) fn sync_scenes_list(&mut self) {
        let width = self.scenes_width.lock().map(|width| *width).unwrap_or(0.0);
        // 官方 SceneMode.vue 的自适应公式：floor((width - 48) / 187)。
        let columns = if width <= 48.0 {
            4
        } else {
            ((width - 48.0) / 187.0).floor().clamp(1.0, 8.0) as usize
        };
        let old_columns = (self.scenes_common_columns, self.scenes_card_columns);
        self.scenes_common_columns = columns;
        self.scenes_card_columns = columns;
        let common_rows = self.scenes.len().div_ceil(columns).max(1);
        let card_rows = self.scene_cards.len().div_ceil(columns).max(1);
        let count = common_rows + card_rows + 3;
        let columns_changed = old_columns != (columns, columns);
        if columns_changed {
            self.scenes_list.reset(count);
        } else if count > self.scenes_list_items {
            let old_count = self.scenes_list_items;
            self.scenes_list
                .splice(old_count..old_count, count - old_count);
        } else if count < self.scenes_list_items {
            self.scenes_list.reset(count);
        }
        self.scenes_list_items = count;
    }

    pub(crate) fn reset_scene_state(&mut self) {
        self.scene_modes_seq = self.scene_modes_seq.wrapping_add(1);
        self.scene_cards_seq = self.scene_cards_seq.wrapping_add(1);
        self.home_daily_seq = self.home_daily_seq.wrapping_add(1);
        self.scenes = Arc::new(Vec::new());
        self.scene_cards = Arc::new(Vec::new());
        self.home_daily_tracks = Arc::new(Vec::new());
        self.scene_modes_state = SceneModesState::Idle;
        self.loading_scene_cards = false;
        self.scene_cards_failed = false;
        self.loading_home_daily = false;
        self.home_daily_error = None;
        self.scenes_list.reset(0);
        self.scenes_list_items = 0;
    }

    /// 独立刷新首页「每日推荐」曲目（不修改正在播放的队列）。
    pub fn load_home_daily_tracks(&mut self, cx: &mut Context<Self>) {
        if !self.settings.can_browse_active_provider() {
            return;
        }
        self.home_daily_seq = self.home_daily_seq.wrapping_add(1);
        let request_seq = self.home_daily_seq;
        let expected_provider = self.active_provider();
        self.loading_home_daily = true;
        self.home_daily_error = None;
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_start(&Session::new(settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.home_daily_seq != request_seq || root.active_provider() != expected_provider
                {
                    return;
                }
                root.loading_home_daily = false;
                match result {
                    Ok(start) => {
                        let covers: Vec<String> = start
                            .tracks
                            .iter()
                            .take(6)
                            .map(|track| track.cover.clone())
                            .collect();
                        root.home_daily_tracks = Arc::new(start.tracks);
                        root.home_daily_error = None;
                        root.ensure_covers(&covers, cx);
                    }
                    Err(err) => {
                        root.home_daily_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn load_scene_modes(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.settings.can_browse_active_provider() {
            return;
        }
        if !force && !self.scene_modes_state.needs_request() {
            return;
        }
        self.scene_modes_seq = self.scene_modes_seq.wrapping_add(1);
        let request_seq = self.scene_modes_seq;
        let expected_provider = self.active_provider();
        self.scene_modes_state = SceneModesState::Loading;
        self.status = self.tr("正在读取听歌模式…").to_string();
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::scene_modes(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.scene_modes_seq != request_seq
                    || root.active_provider() != expected_provider
                {
                    return;
                }
                match result {
                    Ok(modes) => {
                        let covers: Vec<String> = modes
                            .iter()
                            .map(|scene| scene.cover.clone())
                            .filter(|cover| !cover.is_empty())
                            .collect();
                        root.scenes = Arc::new(modes);
                        root.scene_modes_state = SceneModesState::Ready;
                        root.sync_scenes_list();
                        root.ensure_covers(&covers, cx);
                    }
                    Err(err) => {
                        root.scene_modes_state = SceneModesState::Failed;
                        root.status = root.localized("读取听歌模式失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn retry_scene_modes(&mut self, cx: &mut Context<Self>) {
        self.load_scene_modes(true, cx);
    }

    pub fn load_scene_cards(&mut self, cx: &mut Context<Self>) {
        if !self.settings.can_browse_active_provider() {
            return;
        }
        if self.loading_scene_cards {
            self.status = self.tr("正在加载…").to_string();
            cx.notify();
            return;
        }
        let initial_load = self.scene_cards.is_empty();
        let active_provider = self.active_provider();
        let existing_ids: Vec<u64> = self
            .scene_cards
            .iter()
            .filter_map(|card| card.inner_block_id.parse().ok())
            .collect();
        self.scene_cards_seq = self.scene_cards_seq.wrapping_add(1);
        let request_seq = self.scene_cards_seq;
        self.loading_scene_cards = true;
        if initial_load {
            self.scene_cards_failed = false;
        }
        if std::env::var("SODAM_SCENE_LOG").is_ok() {
            eprintln!(
                "[scenes] load_cards start initial={} existing={}",
                initial_load,
                existing_ids.len()
            );
        }
        self.status = if initial_load {
            self.tr("正在读取探索歌单…").to_string()
        } else {
            self.tr("正在加载更多探索歌单…").to_string()
        };
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            let result = if initial_load {
                sodam_core::library::scene_discover_cards(&session).and_then(|mut cards| {
                    if cards.is_empty() {
                        cards = sodam_core::library::scene_discover_cards_more(
                            &session,
                            &existing_ids,
                        )?;
                    }
                    Ok(cards)
                })
            } else if active_provider == MusicProvider::Migu {
                Ok(Vec::new())
            } else {
                sodam_core::library::scene_discover_cards_more(&session, &[])
            };
            result.map(|mut cards| {
                cards.retain(|card| {
                    card.inner_block_id
                        .parse::<u64>()
                        .map(|id| !existing_ids.contains(&id))
                        .unwrap_or(true)
                });
                cards
            })
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.scene_cards_seq != request_seq || root.active_provider() != active_provider
                {
                    return;
                }
                root.loading_scene_cards = false;
                match result {
                    Ok(cards) => {
                        let covers: Vec<String> = cards
                            .iter()
                            .map(|card| card.playlist.cover.clone())
                            .collect();
                        let added = cards.len();
                        let mut all_cards = root.scene_cards.as_ref().clone();
                        all_cards.extend(cards);
                        root.scene_cards = Arc::new(all_cards);
                        root.scene_cards_failed = false;
                        root.sync_scenes_list();
                        root.ensure_covers(&covers, cx);
                        root.status = if added == 0 {
                            root.tr("没有更多探索歌单").to_string()
                        } else {
                            root.localized("探索歌单已追加 {} 张", &[added.to_string()])
                        };
                    }
                    Err(err) => {
                        if root.scene_cards.is_empty() {
                            root.scene_cards_failed = true;
                        }
                        root.status = root.localized("读取探索歌单失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn load_scenes(&mut self, cx: &mut Context<Self>) {
        if self.scene_modes_state.needs_request() {
            self.load_scene_modes(false, cx);
        }
        if !self.loading_scene_cards {
            self.load_scene_cards(cx);
        }
    }

    pub fn start_scene_queue(&mut self, scene: SceneItem, cx: &mut Context<Self>) {
        let target_provider = if scene.sub_queue_type.starts_with("migu_") {
            MusicProvider::Migu
        } else {
            self.active_provider()
        };
        let origin = QueueOrigin::FeedMode(scene.sub_queue_type.clone());
        if self.queue_origin == origin
            && self
                .recommendation
                .as_ref()
                .is_some_and(|source| source.provider == target_provider)
        {
            self.open_playback(cx);
            return;
        }
        let scene_name = self.scene_display_text(&scene.sub_queue_type, &scene.text);
        let (switch_seq, nav_seq) = self.begin_queue_switch(origin, &scene_name, cx);
        self.loading_recommendation = true;
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        let request_seq = self.recommendation_request_seq;
        self.status = self.localized("正在加载「{}」队列…", &[scene_name]);
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_scene_start(&Session::new(settings), scene)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.recommendation_request_seq != request_seq
                    || root.queue_switch_seq != switch_seq
                {
                    return;
                }
                root.loading_recommendation = false;
                root.switching_queue = None;
                if root.nav_seq != nav_seq {
                    return;
                }
                match result {
                    Ok(start) => {
                        root.activate_recommended_queue(
                            start.source,
                            start.tracks,
                            root.tr("听歌模式"),
                            true,
                            cx,
                        );
                    }
                    Err(err) => {
                        root.set_status("加载听歌模式队列失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 装载第一首但不播放，停在第一秒等待用户点播放。
    pub(crate) fn pause_pending(&mut self, cx: &mut Context<Self>) {
        self.playing = true;
        self.play_seq = self.play_seq.wrapping_add(1);
        // 每次真正开始一轮曲目装载都允许“最近播放”在 3 秒阈值后重新计数，
        // 包括单曲循环或用户主动重播同一首。
        self.recent_recorded_track_id.clear();
        let request_seq = self.play_seq;
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        self.pending_track = Some(track.clone());
        self.progress_preview = Some(0.0);
        self.set_status("已准备播放：{}", std::slice::from_ref(&track.title));
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        cx.notify();
        let settings = self.settings.clone();
        let work_track = track.clone();
        let work = cx
            .background_spawn(async move { Session::new(settings).download_to_cache(&work_track) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.play_seq == request_seq {
                    root.pending_track = None;
                    root.progress_preview = None;
                }
                if let Err(err) = result {
                    root.playback_error = Some(err.to_string());
                    root.playing = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开播放页；永远不改变当前队列来源。
    pub fn open_playback(&mut self, cx: &mut Context<Self>) {
        self.set_nav(Nav::Lyrics, cx);
        if self.lyrics_return_nav.is_none() {
            self.lyrics_return_nav = Some(Nav::Home);
        }
        if let Some(track) = self
            .pending_track
            .clone()
            .or_else(|| self.queue.current().cloned())
        {
            self.ensure_playback_assets(track, cx);
        }
        cx.notify();
    }

    /// 点击「推荐」：如果当前已是同音源推荐队列，只打开播放页；否则替换队列。
    pub fn activate_recommendation(&mut self, cx: &mut Context<Self>) {
        if matches!(self.queue_origin, QueueOrigin::Feed)
            && self
                .recommendation
                .as_ref()
                .is_some_and(|source| source.provider == self.active_provider())
        {
            self.set_nav(Nav::Lyrics, cx);
            self.lyrics_return_nav = Some(Nav::Home);
            cx.notify();
            return;
        }
        self.start_recommendation(true, cx);
    }

    pub(crate) fn abandon_queue_switch(&mut self) {
        self.queue_switch_seq = self.queue_switch_seq.wrapping_add(1);
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        self.switching_queue = None;
        self.loading_recommendation = false;
    }

    pub(crate) fn begin_queue_switch(
        &mut self,
        origin: QueueOrigin,
        label: &str,
        cx: &mut Context<Self>,
    ) -> (u64, u64) {
        self.switching_queue = Some(origin.clone());
        self.switching_label = label.to_string();
        self.set_nav(Nav::Lyrics, cx);
        if self.lyrics_return_nav.is_none() {
            self.lyrics_return_nav = Some(Nav::Home);
        }
        self.queue_switch_seq = self.queue_switch_seq.wrapping_add(1);
        self.engine.stop();
        self.playing = false;
        self.pending_track = None;
        self.progress_preview = None;
        self.lyrics = Arc::new(Vec::new());
        self.lyrics_active = None;
        self.lyrics_error = None;
        self.loading_lyrics = false;
        self.playback_error = None;
        self.invalidate_prefetch();
        (self.queue_switch_seq, self.nav_seq)
    }

    pub(crate) fn ensure_playback_assets(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        if self.lyrics_track_id != track.id || self.lyrics.is_empty() || self.lyrics_error.is_some()
        {
            self.load_lyrics(track.clone(), false, cx);
        }
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.ensure_original_cover(&track.cover, cx);
    }

    pub fn retry_playback_assets(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        self.original_cover_attempted
            .lock()
            .ok()
            .map(|mut attempted| attempted.remove(&track.cover));
        self.cover_attempted
            .lock()
            .ok()
            .map(|mut attempted| attempted.remove(&track.cover));
        if let Some(session) = self.session.as_mut() {
            session.invalidate_original_cover(&track.cover);
            session.invalidate_cover_path(&track.cover);
        }
        self.load_lyrics(track.clone(), true, cx);
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        self.ensure_original_cover(&track.cover, cx);
        cx.notify();
    }

    /// 点击「推荐」：清空旧队列并切换到当前音源的推荐队列。
    pub fn start_recommendation(&mut self, autoplay: bool, cx: &mut Context<Self>) {
        if self.loading_recommendation || !self.settings.can_browse_active_provider() {
            return;
        }
        self.loading_recommendation = true;
        let (switch_seq, nav_seq) =
            self.begin_queue_switch(QueueOrigin::Feed, self.tr("推荐队列"), cx);
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        let request_seq = self.recommendation_request_seq;
        self.status = self.tr("正在加载推荐队列…").to_string();
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_start(&Session::new(settings))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.recommendation_request_seq != request_seq
                    || root.queue_switch_seq != switch_seq
                {
                    return;
                }
                root.loading_recommendation = false;
                root.switching_queue = None;
                if root.nav_seq != nav_seq {
                    return;
                }
                match result {
                    Ok(start) => {
                        root.activate_recommended_queue(
                            start.source,
                            start.tracks,
                            root.tr("推荐"),
                            autoplay,
                            cx,
                        );
                    }
                    Err(err) => {
                        root.set_status("加载推荐队列失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 听歌模式探索卡：歌单走歌单曲队，电台走 FeedRadioTracks。
    pub fn start_scene_card(
        &mut self,
        card: sodam_core::library::SceneCard,
        cx: &mut Context<Self>,
    ) {
        match card.kind {
            sodam_core::library::SceneCardKind::Playlist => {
                self.start_scene_playlist(card.playlist, cx);
            }
            sodam_core::library::SceneCardKind::Radio => {
                let Some(radio) = card.radio.clone() else {
                    return;
                };
                self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
                self.loading_recommendation = false;
                let (switch_seq, nav_seq) = self.begin_queue_switch(
                    QueueOrigin::Radio(radio.radio_id.clone()),
                    &card.playlist.title,
                    cx,
                );
                self.set_status(
                    "正在加载电台「{}」…",
                    std::slice::from_ref(&card.playlist.title),
                );
                cx.notify();

                let settings = self.settings.clone();
                let work = cx.background_spawn(async move {
                    let session = Session::new(settings);
                    sodam_core::library::radio_tracks(&session, &radio)
                });
                cx.spawn(async move |this, cx| {
                    let result = work.await;
                    let _ = this.update(cx, |root, cx| {
                        if root.queue_switch_seq != switch_seq {
                            return;
                        }
                        root.switching_queue = None;
                        if root.nav_seq != nav_seq {
                            return;
                        }
                        match result {
                            Ok(tracks) if !tracks.is_empty() => {
                                root.queue.replace(tracks, 0);
                                root.invalidate_prefetch();
                                root.played_history.clear();
                                root.playback_error = None;
                                root.queue_origin = QueueOrigin::Radio(card.playlist.id.clone());
                                root.recommendation = None;
                                root.sync_queue_cache();
                                let covers: Vec<String> = root
                                    .queue
                                    .tracks()
                                    .iter()
                                    .map(|track| track.cover.clone())
                                    .collect();
                                root.ensure_covers(&covers, cx);
                                root.open_lyrics(cx);
                                root.start_track(cx);
                            }
                            Ok(_) => {
                                root.status = root.localized(
                                    "电台「{}」没有可播放曲目",
                                    std::slice::from_ref(&card.playlist.title),
                                );
                            }
                            Err(err) => {
                                root.status =
                                    root.localized("加载电台失败：{err}", &[err.to_string()])
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    /// 听歌模式探索卡：直接播放整张歌单，不进入详情页。
    pub fn start_scene_playlist(&mut self, playlist: PlaylistItem, cx: &mut Context<Self>) {
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        self.loading_recommendation = false;
        let (switch_seq, nav_seq) = self.begin_queue_switch(
            QueueOrigin::Playlist(playlist.id.clone()),
            &playlist.title,
            cx,
        );
        self.set_status("正在加载歌单「{}」…", std::slice::from_ref(&playlist.title));
        cx.notify();

        let settings = self.settings.clone();
        let playlist_id = playlist.id.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::playlist_tracks(&session, &playlist_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.queue_switch_seq != switch_seq {
                    return;
                }
                root.switching_queue = None;
                if root.nav_seq != nav_seq {
                    return;
                }
                match result {
                    Ok(tracks) if !tracks.is_empty() => {
                        root.queue.replace(tracks, 0);
                        root.invalidate_prefetch();
                        root.played_history.clear();
                        root.playback_error = None;
                        root.queue_origin = QueueOrigin::Playlist(playlist.id.clone());
                        root.recommendation = None;
                        root.sync_queue_cache();
                        let covers: Vec<String> = root
                            .queue
                            .tracks()
                            .iter()
                            .map(|track| track.cover.clone())
                            .collect();
                        root.ensure_covers(&covers, cx);
                        root.open_lyrics(cx);
                        root.start_track(cx);
                    }
                    Ok(_) => root.set_status(
                        "歌单「{}」没有可播放曲目",
                        std::slice::from_ref(&playlist.title),
                    ),
                    Err(err) => {
                        root.status = root.localized("加载歌单失败：{err}", &[err.to_string()])
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 官方推荐队列的动态加载：当前歌后方少于 6 首时由心跳触发。
    pub(crate) fn load_more_recommendation(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.recommendation.clone() else {
            return;
        };
        if !source.has_more
            || self.loading_recommendation
            || self.switching_queue.is_some()
            || !matches!(
                self.queue_origin,
                QueueOrigin::Feed | QueueOrigin::FeedMode(_)
            )
            || (source.provider == MusicProvider::Soda && self.settings.cookie.trim().is_empty())
        {
            return;
        }
        let current = self.queue.index();
        let remaining = self.queue.len().saturating_sub(current + 1);
        if remaining >= 6 {
            return;
        }

        self.loading_recommendation = true;
        self.recommendation_request_seq = self.recommendation_request_seq.wrapping_add(1);
        let request_seq = self.recommendation_request_seq;
        self.status = self.tr("正在加载更多推荐…").to_string();
        cx.notify();

        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::recommended_append(&Session::new(settings), &source)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.recommendation_request_seq != request_seq {
                    return;
                }
                root.loading_recommendation = false;
                match result {
                    Ok(batch) => {
                        let added = root.queue.append(batch.tracks);
                        root.recommendation = Some(batch.source);
                        root.sync_queue_cache();
                        let covers: Vec<String> = root
                            .queue
                            .tracks()
                            .iter()
                            .skip(root.queue.len().saturating_sub(added))
                            .map(|track| track.cover.clone())
                            .collect();
                        root.ensure_covers(&covers, cx);
                        root.set_status("推荐队列已追加 {} 首", &[added.to_string()]);
                    }
                    Err(err) => {
                        root.set_status("加载更多推荐失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 退出登录：清除 Cookie 并立即回到未登录状态。
    ///
    /// 播放和队列一并停止，避免旧账号的歌单/收藏继续留在界面上；
    /// 封面本地缓存只按 URL 索引，可以复用，不涉及凭据。
    pub fn logout(&mut self, cx: &mut Context<Self>) {
        let mut settings = self.settings.clone();
        settings.cookie.clear();

        if self.active_provider() == MusicProvider::Soda {
            self.abandon_queue_switch();
            self.reset_scene_state();
            self.engine.stop();
            self.playing = false;
            self.pending_track = None;
            self.playback_error = None;
            self.queue = Queue::new(Vec::new());
            self.played_history.clear();
            self.restore_seek_seconds = None;
            self.restore_was_playing = None;
            self.invalidate_prefetch();
            sodam_core::PlaybackState::clear();
            self.sync_queue_cache();

            self.results = Arc::new(Vec::new());
            self.searching = false;
            self.playlists_seq = self.playlists_seq.wrapping_add(1);
            self.liked_seq = self.liked_seq.wrapping_add(1);
            self.playlists.clear();
            self.liked = Arc::new(Vec::new());
            self.liked_ids = Arc::new(HashSet::new());
            self.liked_ids_failed = false;
            self.liked_loaded = false;
            self.open_playlist = None;
            self.track_menu = None;
            self.queue_menu = None;
            self.set_nav(Nav::Settings, cx);
        }

        self.login_epoch = self.login_epoch.wrapping_add(1);
        self.account = None;
        self.login = LoginState::Idle;
        self.login_modal_open = false;

        let save_result = if let Some(session) = self.session.as_mut() {
            session.apply(settings.clone())
        } else {
            settings.save()
        };
        self.settings = settings;
        self.status = match save_result {
            Ok(()) => self.tr("已退出登录").to_string(),
            Err(err) => self.localized("已退出，但保存配置失败：{err}", &[err.to_string()]),
        };
        cx.notify();
    }

    /// 详情列表内的加载更多分发。
    pub fn load_more_detail(&mut self, cx: &mut Context<Self>) {
        if self.nav == Nav::Artist {
            self.load_more_artist_tracks(cx);
        }
    }

    fn persist_pending_downloads(&mut self) {
        let mut tracks: Vec<TrackItem> = self.pending_downloads.values().cloned().collect();
        tracks.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.id.cmp(&b.id)));
        if let Err(err) = sodam_core::downloads::save_pending_downloads(&tracks) {
            self.status = self.localized("保存待下载队列失败：{err}", &[err.to_string()]);
        }
    }

    /// 后台读取下载索引；渲染线程只读快照，不同步扫盘。
    pub fn refresh_downloads(&mut self, cx: &mut Context<Self>) {
        if self.downloads_loading {
            return;
        }
        self.downloads_loading = true;
        let work = cx.background_spawn(async { sodam_core::downloads::list_downloads() });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.downloads_loading = false;
                match result {
                    Ok(items) => {
                        root.downloaded_ids =
                            Arc::new(items.iter().map(|item| item.track_id.clone()).collect());
                        let existing: HashSet<String> = sodam_core::local_library::tracks()
                            .into_iter()
                            .map(|track| track.id)
                            .collect();
                        let missing = items
                            .iter()
                            .filter(|item| !existing.contains(&item.track_id))
                            .map(|item| TrackItem {
                                id: item.track_id.clone(),
                                title: item.title.clone(),
                                artist: item.artist.clone(),
                                album: item.album.clone(),
                                cover: item.cover.clone(),
                                ..Default::default()
                            })
                            .collect::<Vec<_>>();
                        let _ = sodam_core::local_library::record_many(&missing);
                        root.downloads = Arc::new(items);
                    }
                    Err(err) => {
                        root.status = root.localized("读取下载列表失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 单曲下载按钮：已有播放缓存立即导出，否则进入“待下载”队列。
    pub fn toggle_download(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let _ = sodam_core::local_library::record(&track);
        if self.downloaded_ids.contains(&track.id) {
            self.status = self.localized("已下载：{}", std::slice::from_ref(&track.title));
            cx.notify();
            return;
        }
        if self.pending_downloads.remove(&track.id).is_some() {
            self.persist_pending_downloads();
            self.status = self.localized("已取消待下载：{}", std::slice::from_ref(&track.title));
            cx.notify();
            return;
        }
        if self.download_inflight.contains(&track.id) {
            return;
        }

        self.download_inflight.insert(track.id.clone());
        let quality = self.download_quality_preference();
        let format = self.download_output_format();
        let cover_path = self
            .original_covers
            .get(&track.cover)
            .cloned()
            .or_else(|| self.cover_of(&track.cover));
        let work_track = track.clone();
        let work = cx.background_spawn(async move {
            sodam_core::downloads::export_cached_track(
                &work_track,
                &quality,
                &format,
                cover_path.as_deref(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.download_inflight.remove(&track.id);
                match result {
                    Ok(Some(item)) => {
                        root.pending_downloads.remove(&track.id);
                        root.persist_pending_downloads();
                        let mut items = root.downloads.as_ref().clone();
                        items.retain(|old| old.track_id != item.track_id);
                        items.insert(0, item.clone());
                        root.downloads = Arc::new(items);
                        Arc::make_mut(&mut root.downloaded_ids).insert(item.track_id);
                        root.status =
                            root.localized("已下载：{}", std::slice::from_ref(&track.title));
                    }
                    Ok(None) => {
                        root.pending_downloads
                            .insert(track.id.clone(), track.clone());
                        root.persist_pending_downloads();
                        root.status = root.localized(
                            "已加入待下载：{}；正常播放产生缓存后会自动保存",
                            std::slice::from_ref(&track.title),
                        );
                    }
                    Err(err) => {
                        root.status = root.localized("下载失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn queue_batch_download(&mut self, tracks: Arc<Vec<TrackItem>>, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        let _ = sodam_core::local_library::record_many(tracks.as_ref());
        self.batch_download_ids = tracks.iter().map(|track| track.id.clone()).collect();
        self.batch_download_total = self.batch_download_ids.len();
        self.batch_download_paused = false;
        let mut queued = 0usize;
        for track in tracks.iter() {
            if self.downloaded_ids.contains(&track.id) {
                continue;
            }
            if self
                .pending_downloads
                .insert(track.id.clone(), track.clone())
                .is_none()
            {
                queued += 1;
            }
        }
        self.persist_pending_downloads();
        self.status = self.localized(
            "批量下载：{} 首已加入任务，{} 首等待处理",
            &[self.batch_download_total.to_string(), queued.to_string()],
        );
        self.process_pending_downloads(cx);
        cx.notify();
    }

    pub fn pause_batch_download(&mut self, paused: bool, cx: &mut Context<Self>) {
        if self.batch_download_total == 0 {
            return;
        }
        self.batch_download_paused = paused;
        self.status = if paused {
            self.tr("批量下载已暂停").to_string()
        } else {
            self.tr("批量下载已继续").to_string()
        };
        if !paused {
            self.process_pending_downloads(cx);
        }
        cx.notify();
    }

    pub fn cancel_batch_download(&mut self, cx: &mut Context<Self>) {
        if self.batch_download_total == 0 {
            return;
        }
        let ids = self.batch_download_ids.clone();
        self.pending_downloads
            .retain(|track_id, _| !ids.contains(track_id));
        self.persist_pending_downloads();
        self.batch_download_ids.clear();
        self.batch_download_total = 0;
        self.batch_download_paused = false;
        self.status = self.tr("已取消批量下载任务").to_string();
        cx.notify();
    }

    pub fn batch_download_progress(&self) -> (usize, usize) {
        if self.batch_download_total == 0 {
            return (0, 0);
        }
        let done = self
            .batch_download_ids
            .iter()
            .filter(|id| self.downloaded_ids.contains(*id))
            .count();
        (done, self.batch_download_total)
    }

    /// 定期尝试待下载项。这里只看本地播放缓存，不会主动触发取流或播放。
    pub(crate) fn process_pending_downloads(&mut self, cx: &mut Context<Self>) {
        let candidates: Vec<TrackItem> = self
            .pending_downloads
            .values()
            .filter(|track| !self.download_inflight.contains(&track.id))
            .filter(|track| {
                !(self.batch_download_paused && self.batch_download_ids.contains(&track.id))
            })
            .take(2)
            .cloned()
            .collect();
        if candidates.is_empty() {
            return;
        }

        for track in candidates {
            self.download_inflight.insert(track.id.clone());
            let quality = self.download_quality_preference();
            let format = self.download_output_format();
            let cover_path = self
                .original_covers
                .get(&track.cover)
                .cloned()
                .or_else(|| self.cover_of(&track.cover));
            let work_track = track.clone();
            let work = cx.background_spawn(async move {
                sodam_core::downloads::export_cached_track(
                    &work_track,
                    &quality,
                    &format,
                    cover_path.as_deref(),
                )
            });
            cx.spawn(async move |this, cx| {
                let result = work.await;
                let _ = this.update(cx, |root, cx| {
                    root.download_inflight.remove(&track.id);
                    match result {
                        Ok(Some(item)) => {
                            root.pending_downloads.remove(&track.id);
                            root.persist_pending_downloads();
                            let mut items = root.downloads.as_ref().clone();
                            items.retain(|old| old.track_id != item.track_id);
                            items.insert(0, item.clone());
                            root.downloads = Arc::new(items);
                            Arc::make_mut(&mut root.downloaded_ids).insert(item.track_id);
                            let (done, total) = root.batch_download_progress();
                            if total > 0 && done >= total {
                                root.batch_download_ids.clear();
                                root.batch_download_total = 0;
                                root.batch_download_paused = false;
                                root.status = root.tr("批量下载任务已完成").to_string();
                            } else {
                                root.status = root.localized(
                                    "待下载已完成：{}",
                                    std::slice::from_ref(&track.title),
                                );
                            }
                            if !root.batch_download_paused {
                                root.process_pending_downloads(cx);
                            }
                            let message = root.status.clone();
                            root.toast(message, cx);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            root.status = root.localized("下载失败：{err}", &[err.to_string()]);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        }
    }

    pub fn retry_pending_download(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        if self.download_inflight.contains(&track.id) {
            return;
        }
        self.pending_downloads
            .insert(track.id.clone(), track.clone());
        self.persist_pending_downloads();
        self.download_inflight.insert(track.id.clone());

        let quality = self.download_quality_preference();
        let format = self.download_output_format();
        let cover_path = self
            .original_covers
            .get(&track.cover)
            .cloned()
            .or_else(|| self.cover_of(&track.cover));
        let work_track = track.clone();
        let work = cx.background_spawn(async move {
            sodam_core::downloads::export_cached_track(
                &work_track,
                &quality,
                &format,
                cover_path.as_deref(),
            )
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.download_inflight.remove(&track.id);
                match result {
                    Ok(Some(item)) => {
                        root.pending_downloads.remove(&track.id);
                        root.persist_pending_downloads();
                        let mut items = root.downloads.as_ref().clone();
                        items.retain(|old| old.track_id != item.track_id);
                        items.insert(0, item.clone());
                        root.downloads = Arc::new(items);
                        Arc::make_mut(&mut root.downloaded_ids).insert(item.track_id);
                        root.status =
                            root.localized("下载已完成：{}", std::slice::from_ref(&track.title));
                    }
                    Ok(None) => {
                        root.status = root
                            .localized("仍在等待播放缓存：{}", std::slice::from_ref(&track.title));
                    }
                    Err(err) => {
                        root.status = root.localized("下载失败：{err}", &[err.to_string()]);
                    }
                }
                let message = root.status.clone();
                root.toast(message, cx);
            });
        })
        .detach();
    }

    pub fn open_download_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.status = match system_open(&path.display().to_string()) {
            Ok(_) => self.tr("已打开下载文件").to_string(),
            Err(err) => self.localized("打开下载文件失败：{err}", &[err.to_string()]),
        };
        cx.notify();
    }

    pub fn delete_download(&mut self, track_id: String, title: String, cx: &mut Context<Self>) {
        let id_for_work = track_id.clone();
        let work = cx
            .background_spawn(async move { sodam_core::downloads::delete_download(&id_for_work) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                match result {
                    Ok(_) => {
                        let mut items = root.downloads.as_ref().clone();
                        items.retain(|item| item.track_id != track_id);
                        root.downloads = Arc::new(items);
                        Arc::make_mut(&mut root.downloaded_ids).remove(&track_id);
                        root.status =
                            root.localized("已删除下载：{}", std::slice::from_ref(&title));
                    }
                    Err(err) => {
                        root.status = root.localized("删除下载失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_download_folder(&mut self, cx: &mut Context<Self>) {
        let path = sodam_core::downloads::download_dir();
        let _ = sodam_core::downloads::ensure_download_dir();
        self.status = match system_open(&path.display().to_string()) {
            Ok(_) => self.tr("已打开下载目录").to_string(),
            Err(err) => self.localized("打开下载目录失败：{err}", &[err.to_string()]),
        };
        cx.notify();
    }

    pub fn open_github_repo(&mut self, cx: &mut Context<Self>) {
        self.status = match system_open("https://github.com/lbg2002/sodam") {
            Ok(_) => self.tr("已在浏览器打开 GitHub 仓库").to_string(),
            Err(err) => self.localized("打开 GitHub 仓库失败：{err}", &[err.to_string()]),
        };
        let msg = self.status.clone();
        self.toast(msg, cx);
        cx.notify();
    }

    /// 统一页面切换：保留返回栈，详情页使用通用返回组件。
    pub(crate) fn set_nav(&mut self, nav: Nav, cx: &mut Context<Self>) {
        if self.nav == nav {
            return;
        }
        self.nav_history.push(self.nav);
        if self.nav_history.len() > 50 {
            self.nav_history.remove(0);
        }
        self.nav = nav;
        if let Some(drag) = self.active_settings_slider.take() {
            (drag.commit)(self, cx);
        }
        self.nav_transition_seq = self.nav_transition_seq.wrapping_add(1);
        crate::experience3::clear_selection();
        if matches!(nav, Nav::Lyrics) {
            self.lyrics_last_scrolled_index = None;
            self.lyrics_manual_scroll_until = None;
            self.lyrics_scroll.0.borrow_mut().last_item_size = None;
        }
        if matches!(nav, Nav::Settings) {
            self.trim_cache_if_needed(cx);
            self.refresh_cache_stats(cx);
        }
        if matches!(nav, Nav::Downloads) {
            self.refresh_downloads(cx);
        }
        self.on_nav_changed(cx);
        cx.notify();
    }

    /// 后台刷新缓存统计（同步扫盘不能进渲染路径：设置页每次重绘都扫
    /// 目录会把 UI 卡出顿挫，预取/心跳的高频 notify 会放大这个问题）。
    pub(crate) fn refresh_cache_stats(&mut self, cx: &mut Context<Self>) {
        let work = cx.background_spawn(async { sodam_core::audio::cache_stats() });
        cx.spawn(async move |this, cx| {
            let stats = work.await;
            let _ = this.update(cx, |root, cx| {
                root.cache_summary = stats;
                cx.notify();
            });
        })
        .detach();
    }

    /// 通用返回：同页详情优先关闭，再按真实访问历史回退。
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.nav == Nav::Search && self.search_playlist.is_some() {
            self.search_playlist = None;
            self.loading_search_playlist = false;
            cx.notify();
            return;
        }
        if self.nav == Nav::Library && self.open_playlist.is_some() {
            self.open_playlist = None;
            self.loading_playlist = false;
            cx.notify();
            return;
        }
        let fallback = if !self.settings.can_browse_active_provider() {
            Nav::Settings
        } else {
            Nav::Home
        };
        let nav = self.nav_history.pop().unwrap_or(fallback);
        self.nav = nav;
        if let Some(drag) = self.active_settings_slider.take() {
            (drag.commit)(self, cx);
        }
        self.nav_transition_seq = self.nav_transition_seq.wrapping_add(1);
        crate::experience3::clear_selection();
        self.on_nav_changed(cx);
        cx.notify();
    }

    /// 切换导航时的懒加载：进入「我的歌单 / 我喜欢的音乐」才拉数据。
    ///
    /// 未登录时其他页面一律进不去（登录入口在设置 → 账户）。
    pub fn on_nav_changed(&mut self, cx: &mut Context<Self>) {
        self.nav_seq = self.nav_seq.wrapping_add(1);
        let provider = self.active_provider();
        let can_browse = self.settings.can_browse_active_provider();
        let logged_in = self.settings.is_provider_logged_in(provider);
        match self.nav {
            Nav::Home if can_browse => {
                if self.home_daily_tracks.is_empty() && !self.loading_home_daily {
                    self.load_home_daily_tracks(cx);
                }
                if should_auto_load_scene_page(
                    self.scene_cards.is_empty(),
                    self.loading_scene_cards,
                    self.scene_modes_state,
                ) {
                    self.load_scenes(cx);
                }
            }
            Nav::Scenes
                if can_browse
                    && should_auto_load_scene_page(
                        self.scene_cards.is_empty(),
                        self.loading_scene_cards,
                        self.scene_modes_state,
                    ) =>
            {
                self.load_scenes(cx)
            }
            Nav::Library if logged_in => self.load_playlists(cx),
            Nav::Liked if logged_in => {
                // 收藏页使用独立列表状态；已加载数据也要重建到页首。
                self.liked_detail_list.reset(self.liked.len() + 1);
                self.load_liked(cx);
            }
            _ => {}
        }
    }

    /// 封面本地路径（渲染路径唯一入口：只查缓存，不发请求）。
    pub fn cover_of(&self, url: &str) -> Option<PathBuf> {
        self.covers.get(url).cloned()
    }

    /// 把封面放进请求池（渲染只读缓存，缺图先用占位块）。
    ///
    /// 用 `cover_attempted` 去重：下载失败的 URL 也记下来，
    /// 否则「缺图 → 每帧重新排队」会变成 CPU/网络空转（实测踩过）。
    pub fn ensure_covers(&mut self, urls: &[String], cx: &mut Context<Self>) {
        if self.settings.offline_mode {
            return;
        }
        let mut added = false;
        for url in urls {
            let url = url.trim();
            if url.is_empty() {
                continue;
            }
            let first_try = match self.cover_attempted.lock() {
                Ok(mut attempted) => attempted.insert(url.to_string()),
                Err(_) => false,
            };
            if first_try {
                added |= self.cover_pool.push(url);
            }
        }
        if added {
            self.pump_covers(cx);
        }
    }

    /// 驱动请求池：保持最多 `MAX_CONCURRENCY` 个下载在飞，完成一个补一个。
    pub(crate) fn pump_covers(&mut self, cx: &mut Context<Self>) {
        if self.settings.offline_mode {
            return;
        }
        while let Some(url) = self.cover_pool.next() {
            let settings = self.settings.clone();
            let fetch_url = url.clone();
            let task = cx.background_spawn(async move {
                let session = Session::new(settings);
                let path = session.cover_path(&fetch_url);
                let color = path.as_deref().and_then(sodam_core::color::dominant_color);
                (path, color)
            });
            cx.spawn(async move |this, cx| {
                let (path, color) = task.await;
                let _ = this.update(cx, |root, cx| {
                    root.cover_pool.done();
                    if std::env::var("SODAM_THEME_LOG").is_ok() {
                        eprintln!(
                            "[theme] cover url={:?} path={:?} color={:?}",
                            url,
                            path.as_ref().map(|path| path
                                .file_name()
                                .map(|name| name.to_string_lossy())
                                .unwrap_or_default()),
                            color
                        );
                    }
                    let has_result = path.is_some() || color.is_some();
                    if let Some(path) = path {
                        Arc::make_mut(&mut root.covers).insert(url.clone(), path);
                    }
                    if let Some(color) = color {
                        root.ambient_colors.insert(url.clone(), color);
                    }
                    if has_result {
                        cx.notify();
                    }
                    // 一个下载完成就补下一个，池子始终保持有界并发
                    root.pump_covers(cx);
                });
            })
            .detach();
        }
    }

    /// 拉「我的歌单」（自己创建的 + 收藏的）。
    pub fn load_playlists(&mut self, cx: &mut Context<Self>) {
        if self.loading_library || !self.playlists.is_empty() {
            return;
        }
        if self.session.is_none() {
            self.status = self.tr("需要先登录才能读取歌单").to_string();
            cx.notify();
            return;
        }
        let settings = self.settings.clone();
        self.playlists_seq = self.playlists_seq.wrapping_add(1);
        let req_seq = self.playlists_seq;
        let expected_provider = self.active_provider();
        self.loading_library = true;
        self.status = self.tr("正在读取歌单…").to_string();
        cx.notify();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::user_playlists(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.playlists_seq != req_seq || root.active_provider() != expected_provider {
                    return;
                }
                root.loading_library = false;
                match result {
                    Ok(playlists) => {
                        root.set_status("共 {} 个歌单", &[playlists.len().to_string()]);
                        let covers: Vec<String> = playlists
                            .iter()
                            .take(ROW_BATCH)
                            .map(|item| item.cover.clone())
                            .collect();
                        root.playlists = playlists;
                        root.ensure_covers(&covers, cx);
                    }
                    Err(err) => {
                        root.status = root.localized("读取歌单失败：{err}", &[err.to_string()])
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 只拉「我喜欢的音乐」的 id 集合（列表爱心状态用，比整表轻）。
    pub fn load_liked_ids(&mut self, cx: &mut Context<Self>) {
        if self.liked_loading || !self.settings.is_provider_logged_in(self.active_provider()) {
            return;
        }
        self.liked_loading = true;
        let settings = self.settings.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            // 启动时网络/接口可能未就绪：最多尝试 3 次（2s / 4s 退避），
            // 否则一次瞬时失败会让整个会话的爱心状态全部落在「未收藏」。
            let mut attempt = 0;
            loop {
                match sodam_core::library::liked_track_ids(&session) {
                    Ok(ids) => return Ok(ids),
                    Err(_err) if attempt < 2 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
                    }
                    Err(err) => return Err(err),
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.liked_loading = false;
                match result {
                    Ok(ids) => {
                        root.liked_ids = Arc::new(ids);
                        root.liked_ids_failed = false;
                        cx.notify();
                    }
                    Err(_) => {
                        // 未登录/网络异常：保持空集合，不打扰用户；
                        // 但置失败标记，等账号刷新成功（网络就绪信号）后自动重试。
                        root.liked_ids_failed = true;
                    }
                }
            });
        })
        .detach();
    }

    /// 点爱心：收藏 / 取消收藏（乐观更新，失败回滚）。
    pub fn toggle_like(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let id = track.id.clone();
        let liked = !self.liked_ids.contains(&id);
        {
            let mut ids = self.liked_ids.as_ref().clone();
            if liked {
                ids.insert(id.clone());
            } else {
                ids.remove(&id);
            }
            self.liked_ids = Arc::new(ids);
        }
        // 只有完整加载后才同步本地列表；未加载时后台拉全量，避免覆盖历史收藏。
        if self.liked_loaded {
            let mut list = self.liked.as_ref().clone();
            if liked {
                if !list.iter().any(|item| item.id == id) {
                    list.insert(0, track.clone());
                }
            } else {
                list.retain(|item| item.id != id);
            }
            self.liked = Arc::new(list);
        } else {
            self.load_liked(cx);
        }
        self.status = if liked {
            self.localized("已收藏：{}", std::slice::from_ref(&track.title))
        } else {
            self.localized("已取消收藏：{}", std::slice::from_ref(&track.title))
        };
        cx.notify();

        let settings = self.settings.clone();
        let work_id = id.clone();
        let rollback_track = track.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::set_track_liked(&session, &work_id, liked)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if let Err(err) = result {
                    // 回滚 ids
                    let mut ids = root.liked_ids.as_ref().clone();
                    if liked {
                        ids.remove(&id);
                    } else {
                        ids.insert(id.clone());
                    }
                    root.liked_ids = Arc::new(ids);
                    // 同步回滚本地完整列表，避免 ids 与列表互相矛盾。
                    if root.liked_loaded {
                        let mut list = root.liked.as_ref().clone();
                        if liked {
                            list.retain(|item| item.id != id);
                        } else if !list.iter().any(|item| item.id == id) {
                            list.insert(0, rollback_track);
                        }
                        root.liked = Arc::new(list);
                    }
                    root.localized("收藏失败：{err}", &[err.to_string()]);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 拉「我喜欢的音乐」。
    pub fn load_liked(&mut self, cx: &mut Context<Self>) {
        self.liked_detail_list.reset(self.liked.len() + 1);
        // `liked` 可能被点爱心提前预填；是否完整加载必须单独标记。
        if self.loading_liked || self.liked_loaded {
            return;
        }
        if self.session.is_none() {
            self.status = self.tr("需要先登录才能读取收藏").to_string();
            cx.notify();
            return;
        }
        let settings = self.settings.clone();
        self.liked_seq = self.liked_seq.wrapping_add(1);
        let req_seq = self.liked_seq;
        let expected_provider = self.active_provider();
        self.loading_liked = true;
        self.status = self.tr("正在读取我喜欢的音乐…").to_string();
        cx.notify();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::liked_songs(&session)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if root.liked_seq != req_seq || root.active_provider() != expected_provider {
                    return;
                }
                root.loading_liked = false;
                match result {
                    Ok(tracks) => {
                        root.liked_loaded = true;
                        // 全量列表是收藏的权威快照：同步修复全局 ids，
                        // 避免启动时 ids 拉取失败后爱心状态一直错。
                        root.liked_ids =
                            Arc::new(tracks.iter().map(|track| track.id.clone()).collect());
                        root.liked_ids_failed = false;
                        root.liked_detail_list.reset(tracks.len() + 1);
                        root.set_status("我喜欢的音乐：{} 首", &[tracks.len().to_string()]);
                        // 只取头部封面（列表封面由「可见行」按需排队）
                        let head: Vec<String> = tracks
                            .first()
                            .map(|track| vec![track.cover.clone()])
                            .unwrap_or_default();
                        root.liked = Arc::new(tracks);
                        root.ensure_covers(&head, cx);
                    }
                    Err(err) => {
                        root.status = root.localized("读取收藏失败：{err}", &[err.to_string()])
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn clear_recent_history(&mut self, cx: &mut Context<Self>) {
        match sodam_core::history::clear() {
            Ok(()) => {
                self.recent = Arc::new(Vec::new());
                self.status = self.tr("已清空最近播放").to_string();
            }
            Err(err) => {
                self.status = self.localized("清空最近播放失败：{err}", &[err.to_string()]);
            }
        }
        cx.notify();
    }

    fn record_recent_play(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let work = cx.background_spawn(async move { sodam_core::history::record_track(&track) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                if let Ok(tracks) = result {
                    root.recent = Arc::new(tracks);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 点列表行播放（列表以 `Arc` 共享，避免每次点击都深拷贝整张表）。
    pub fn play_from_arc(
        &mut self,
        tracks: std::sync::Arc<Vec<TrackItem>>,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        self.play_from(tracks.as_ref().clone(), index, cx);
    }

    /// 随机播放整张歌单：清空当前队列，按洗牌后的顺序从第一首开始。
    pub fn shuffle_play_arc(
        &mut self,
        tracks: std::sync::Arc<Vec<TrackItem>>,
        cx: &mut Context<Self>,
    ) {
        let shuffled = Queue::shuffled(tracks.as_ref().clone());
        self.play_from(shuffled, 0, cx);
    }

    /// 点歌单/收藏列表里的某一行播放（把该列表整体入队）。
    pub fn play_from(&mut self, tracks: Vec<TrackItem>, index: usize, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        self.abandon_queue_switch();
        let title = tracks
            .get(index)
            .map(|track| track.title.clone())
            .unwrap_or_default();
        let covers: Vec<String> = tracks.iter().map(|track| track.cover.clone()).collect();
        self.queue.replace(tracks, index);
        // 列表整体换队时清掉旧播放历史，避免抽屉把上一批队列误标成“已播放”。
        self.played_history.clear();
        self.queue.mode = sodam_core::queue::PlayMode::Sequential;
        self.queue_origin = match self.nav {
            Nav::Liked => QueueOrigin::Liked,
            Nav::Library => self
                .open_playlist
                .as_ref()
                .map(|(id, _, _)| QueueOrigin::Playlist(id.clone()))
                .unwrap_or(QueueOrigin::Playlist(String::new())),
            Nav::Artist => self
                .open_artist
                .as_ref()
                .map(|detail| QueueOrigin::Artist(detail.artist.id.clone()))
                .unwrap_or(QueueOrigin::Search),
            Nav::Album => self
                .open_album
                .as_ref()
                .map(|detail| QueueOrigin::Album(detail.album.id.clone()))
                .unwrap_or(QueueOrigin::Search),
            Nav::Search => QueueOrigin::Search,
            Nav::Recent => QueueOrigin::Recent,
            Nav::LocalMusic => QueueOrigin::LocalMusic,
            Nav::LocalPlaylists => self.queue_origin.clone(),
            Nav::Home => QueueOrigin::Feed,
            _ => self.queue_origin.clone(),
        };
        self.set_status("已入队：{}", std::slice::from_ref(&title));
        self.sync_queue_cache();
        self.ensure_covers(&covers, cx);
        self.start_track(cx);
    }

    /// 打开搜索结果里的歌单：带着已知标题，切换到歌单详情页。
    pub fn open_search_playlist(&mut self, playlist: PlaylistItem, cx: &mut Context<Self>) {
        if self.loading_search_playlist {
            return;
        }
        let playlist_id = playlist.id.clone();
        self.search_playlist = Some((
            playlist_id.clone(),
            playlist.title.clone(),
            Arc::new(Vec::new()),
        ));
        self.loading_search_playlist = true;
        self.set_status("正在读取歌单「{}」…", std::slice::from_ref(&playlist.title));
        cx.notify();

        let settings = self.settings.clone();
        let work_playlist_id = playlist_id.clone();
        let work = cx.background_spawn(async move {
            sodam_core::library::playlist_tracks(&Session::new(settings), &work_playlist_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.loading_search_playlist = false;
                match result {
                    Ok(tracks) => {
                        let count = tracks.len();
                        root.search_playlist_detail_list.reset(count + 1);
                        let head: Vec<String> = tracks
                            .first()
                            .map(|track| vec![track.cover.clone()])
                            .unwrap_or_default();
                        root.search_playlist =
                            Some((playlist_id, playlist.title, Arc::new(tracks)));
                        root.ensure_covers(&head, cx);
                        root.set_status("搜索歌单共 {} 首", &[count.to_string()]);
                    }
                    Err(err) => {
                        root.search_playlist = None;
                        root.set_status("读取搜索歌单失败：{err}", &[err.to_string()]);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 单曲右键「下一首播放」：插到当前曲目后面，不打断当前歌。
    pub fn play_track_next(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let title = track.title.clone();
        let cover = track.cover.clone();
        let was_empty = self.queue.insert_next(vec![track]);
        self.track_menu = None;
        self.set_status("下一首将播放：{}", std::slice::from_ref(&title));
        self.sync_queue_cache();
        self.ensure_covers(std::slice::from_ref(&cover), cx);
        if was_empty {
            self.start_track(cx);
        } else {
            self.spawn_prefetch(cx);
        }
        cx.notify();
    }

    /// 打开歌单：拉取曲目并展示（标题来自列表，曲目来自接口）。
    pub fn open_playlist(
        &mut self,
        playlist_id: String,
        known_title: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.loading_playlist {
            return;
        }
        let playlist_title = known_title.unwrap_or_else(|| {
            self.playlists
                .iter()
                .find(|playlist| playlist.id == playlist_id)
                .map(|playlist| playlist.title.clone())
                .unwrap_or_else(|| self.tr("歌单").to_string())
        });

        // 立刻切到详情页（曲目先空着），页面内显示 loading ——
        // 不然大歌单要等好几秒才「进得去」。
        self.open_playlist = Some((
            playlist_id.clone(),
            playlist_title.clone(),
            Arc::new(Vec::new()),
        ));
        self.library_detail_list.reset(1);
        self.loading_playlist = true;
        self.status = self.tr("正在读取歌单曲目…").to_string();
        cx.notify();

        let settings = self.settings.clone();
        let work_id = playlist_id.clone();
        let work = cx.background_spawn(async move {
            let session = Session::new(settings);
            sodam_core::library::playlist_tracks(&session, &work_id)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                root.loading_playlist = false;
                match result {
                    Ok(tracks) => {
                        // 系统歌单「Ta喜欢的音乐」在部分账号上普通详情接口会返回空；
                        // 已有 liked 全量数据时直接兜底，避免详情页空白。
                        let tracks = if tracks.is_empty()
                            && playlist_title.contains("喜欢")
                            && !root.liked.is_empty()
                        {
                            root.liked.as_ref().clone()
                        } else {
                            tracks
                        };
                        root.set_status("歌单共 {} 首", &[tracks.len().to_string()]);
                        let actual = tracks.len() as i64;
                        // 接口给的 track_count 可能是过期值（实测 361 vs 实际 414），
                        // 以实际拉到的曲目数为准回写网格。
                        for playlist in root.playlists.iter_mut() {
                            if playlist.id == playlist_id {
                                playlist.track_count = actual;
                            }
                        }
                        let final_count = tracks.len();
                        root.open_playlist = Some((playlist_id, playlist_title, Arc::new(tracks)));
                        root.library_detail_list.reset(final_count + 1);
                    }
                    Err(err) => {
                        root.set_status("读取歌单失败：{err}", &[err.to_string()]);
                        root.open_playlist = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn play(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.engine.snapshot();
        if snapshot.track_id.is_empty() {
            self.start_track(cx);
            return;
        }
        self.engine.play();
        self.playing = true;
        self.status = self.tr("播放中").to_string();
        cx.notify();
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn pause(&mut self, cx: &mut Context<Self>) {
        self.engine.pause();
        self.playing = false;
        self.status = self.tr("已暂停").to_string();
        self.persist_playback_state(cx);
        cx.notify();
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn stop_playback(&mut self, cx: &mut Context<Self>) {
        self.engine.stop();
        self.playing = false;
        self.status = self.tr("已停止").to_string();
        self.persist_playback_state(cx);
        cx.notify();
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.engine.snapshot();
        if snapshot.track_id.is_empty() {
            if self.queue.is_empty() {
                self.status = self.tr("队列是空的：先去搜索或打开一张歌单").to_string();
                cx.notify();
                return;
            }
            // 队列里有歌但引擎还没装载 → 装载当前曲目
            self.start_track(cx);
            return;
        }
        self.engine.toggle();
        self.playing = !snapshot.playing;
        self.status = if self.playing {
            self.tr("播放中").to_string()
        } else {
            self.tr("已暂停").to_string()
        };
        cx.notify();
    }

    /// 装载并播放「当前队列曲目」：后台下载+解密 → 回 UI 线程交给引擎。
    pub fn start_track(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.queue.current().cloned() else {
            self.status = self.tr("队列是空的：先去搜索或打开一张歌单").to_string();
            cx.notify();
            return;
        };
        if std::env::var("SODAM_PLAYER_LOG").is_ok() {
            eprintln!("[player] 开始装载：{}（id={}）", track.title, track.id);
        }
        self.playing = true;
        self.play_seq = self.play_seq.wrapping_add(1);
        let request_seq = self.play_seq;
        self.pending_track = Some(track.clone());
        self.progress_preview = None;
        self.set_status("正在准备播放：{}…", std::slice::from_ref(&track.title));
        self.ensure_covers(std::slice::from_ref(&track.cover), cx);
        // 歌词是播放状态的一部分，不应依赖主窗口当前是否停留在歌词页。
        // 桌面歌词和 GNOME 顶栏在窗口隐藏/后台播放时同样需要当前曲目的歌词。
        self.load_lyrics(track.clone(), false, cx);
        cx.notify();

        let settings = self.settings.clone();
        let work_track = track.clone();
        // 离线模式严格只读已经校验通过的本地缓存；在线模式缓存命中时同样
        // 直接返回，只有真正 miss 才发起网络请求。
        let work = cx.background_spawn(async move {
            let session = Session::new(settings.clone());
            if let Some(cached) = session.cached_track(&work_track.id) {
                return Ok(cached);
            }
            if let Ok(Some(downloaded)) = sodam_core::downloads::downloaded_track(&work_track.id) {
                return Ok(sodam_core::session::CachedTrack {
                    path: downloaded.path,
                    quality: format!("本地下载 · {}", downloaded.quality),
                });
            }
            if settings.offline_mode {
                anyhow::bail!("离线模式下这首歌尚未缓存或下载");
            }

            // 拉流失败重试 2 次（共 3 次），退避逐渐拉长
            let mut last_err = None;
            for attempt in 1..=3 {
                let session = Session::new(settings.clone());
                match session.download_to_cache(&work_track) {
                    Ok(cached) => return Ok(cached),
                    Err(err) => {
                        if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                            eprintln!("[player] 第 {attempt} 次拉流失败：{err}");
                        }
                        last_err = Some(err);
                        if attempt < 3 {
                            std::thread::sleep(std::time::Duration::from_millis(
                                1_200 * attempt as u64,
                            ));
                        }
                    }
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("拉流失败")))
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |root, cx| {
                // 这次加载已经被更新的播放请求取代 → 整个结果作废
                if root.play_seq != request_seq {
                    if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                        eprintln!(
                            "[player] 丢弃过期加载结果（seq={request_seq} 当前={}）：{}",
                            root.play_seq, track.title
                        );
                    }
                    return;
                }
                match result {
                    Ok(cached) => {
                        root.engine.set_transition(
                            root.settings.gapless_playback,
                            root.settings.crossfade_seconds,
                        );
                        let cached_gain = if root.settings.normalize_volume {
                            sodam_core::loudness::cached_gain(&cached.path).unwrap_or(1.0)
                        } else {
                            1.0
                        };
                        root.engine.set_gain(cached_gain);
                        root.engine
                            .load(track.clone(), cached.path.clone(), cached.quality);
                        root.transition_triggered_track_id.clear();
                        let _ = sodam_core::local_library::record(&track);

                        // 首次响度分析不阻塞开播；完成后仅在同一首仍处于当前播放时应用。
                        if root.settings.normalize_volume
                            && sodam_core::loudness::cached_gain(&cached.path).is_none()
                        {
                            let analyze_path = cached.path.clone();
                            let analyze_track_id = track.id.clone();
                            let analyze = cx.background_spawn(async move {
                                sodam_core::loudness::analyze_gain(&analyze_path)
                            });
                            cx.spawn(async move |this, cx| {
                                let result = analyze.await;
                                let _ = this.update(cx, |root, cx| {
                                    if let Ok(gain) = result {
                                        let snapshot = root.engine.snapshot();
                                        if root.settings.normalize_volume
                                            && snapshot.track_id == analyze_track_id
                                        {
                                            root.engine.set_gain(gain);
                                            cx.notify();
                                        }
                                    }
                                });
                            })
                            .detach();
                        }

                        if root.settings.system_notifications {
                            let cover = root.cover_of(&track.cover);
                            crate::system_audio::notify_track(
                                &track.title,
                                &track.artist,
                                cover.as_deref(),
                            );
                        }
                        Arc::make_mut(&mut root.cached_ids).insert(track.id.clone());

                        let restore_seek = root.restore_seek_seconds.take();
                        let restore_playing = root.restore_was_playing.take();
                        if let Some(position) = restore_seek {
                            root.engine.seek(position);
                        }
                        if restore_playing == Some(false) {
                            root.engine.pause();
                            root.playing = false;
                        } else {
                            root.playing = true;
                        }

                        if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                            eprintln!("[player] 装载完成：{}", track.title);
                        }
                        root.consecutive_failures = 0;
                        root.playback_error = None;
                        // 记录队列内历史；持久化“最近播放”由心跳在实际播放满 3 秒后写入。
                        if root.played_history.last().map(String::as_str) != Some(track.id.as_str())
                        {
                            root.played_history.push(track.id.clone());
                            let overflow = root.played_history.len().saturating_sub(100);
                            if overflow > 0 {
                                root.played_history.drain(0..overflow);
                            }
                        }
                        if restore_playing == Some(false) {
                            root.set_status(
                                "已恢复：{}（暂停）",
                                std::slice::from_ref(&track.title),
                            );
                        } else {
                            root.set_status("播放中：{}", std::slice::from_ref(&track.title));
                        }
                        // 开播后立刻预取下一首，切歌时基本是秒开
                        root.spawn_prefetch(cx);
                        root.trim_cache_if_needed(cx);
                    }
                    Err(err) => {
                        if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                            eprintln!("[player] 装载失败：{} → {err}", track.title);
                        }
                        root.pending_track = None;
                        root.consecutive_failures += 1;
                        let message = root.localized(
                            "「{}」拉流失败：{err}",
                            &[track.title.to_string(), err.to_string()],
                        );
                        root.status = message.clone();
                        root.playback_error = Some(message);
                        if root.settings.offline_mode {
                            root.playing = false;
                            root.status = root.localized(
                                "离线不可播放：{} 尚未缓存",
                                std::slice::from_ref(&track.title),
                            );
                        } else if root.consecutive_failures >= 3 {
                            root.playing = false;
                            root.status = root
                                .tr("连续 3 首拉流失败，已暂停（检查网络或签名服务）")
                                .to_string();
                        } else if !root.queue.is_empty() {
                            root.next_track(cx);
                        } else {
                            root.playing = false;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn next_track(&mut self, cx: &mut Context<Self>) {
        self.progress_preview = None;
        if self.settings.offline_mode {
            let len = self.queue.len();
            for _ in 0..len {
                self.queue.advance();
                let available = self.queue.current().is_some_and(|track| {
                    self.session
                        .as_ref()
                        .and_then(|session| session.cached_track(&track.id))
                        .is_some()
                        || self.downloaded_ids.contains(&track.id)
                });
                if available {
                    self.sync_queue_cache();
                    self.start_track(cx);
                    return;
                }
            }
            self.playing = false;
            self.status = self.tr("离线模式：队列中没有更多已缓存歌曲").to_string();
            cx.notify();
            return;
        }
        self.queue.advance();
        self.sync_queue_cache();
        self.start_track(cx);
    }

    pub fn prev_track(&mut self, cx: &mut Context<Self>) {
        self.progress_preview = None;
        if self.settings.offline_mode {
            let len = self.queue.len();
            for _ in 0..len {
                self.queue.rewind();
                let available = self.queue.current().is_some_and(|track| {
                    self.session
                        .as_ref()
                        .and_then(|session| session.cached_track(&track.id))
                        .is_some()
                        || self.downloaded_ids.contains(&track.id)
                });
                if available {
                    self.sync_queue_cache();
                    self.start_track(cx);
                    return;
                }
            }
            self.playing = false;
            self.status = self.tr("离线模式：队列中没有其他已缓存歌曲").to_string();
            cx.notify();
            return;
        }
        self.queue.rewind();
        self.sync_queue_cache();
        self.start_track(cx);
    }

    /// 设置页保存后调用：落盘并重建会话。
    #[allow(dead_code)] // 设置表单（roadmap 第 3 项）接入后由保存按钮调用
    pub fn apply_settings(&mut self, settings: Settings) {
        match self
            .session
            .as_mut()
            .map(|session| session.apply(settings.clone()))
        {
            Some(Ok(())) => {
                self.settings = settings;
                self.status = self.tr("设置已保存").to_string();
            }
            Some(Err(err)) => self.status = self.localized("保存失败：{err}", &[err.to_string()]),
            None => {
                self.settings = settings;
                self.session = Some(Session::new(self.settings.clone()));
            }
        }
    }
}

fn choose_directory_dialog(_initial: &std::path::Path) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let initial = _initial.display().to_string();
        let initial_arg = format!("--filename={initial}/");
        let zenity = std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=选择流光音乐下载目录",
                initial_arg.as_str(),
            ])
            .output();
        if let Ok(output) = zenity {
            if output.status.success() {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                return Ok((!value.is_empty()).then(|| PathBuf::from(value)));
            }
            return Ok(None);
        }

        let kdialog = std::process::Command::new("kdialog")
            .args(["--getexistingdirectory", &initial])
            .output();
        if let Ok(output) = kdialog {
            if output.status.success() {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                return Ok((!value.is_empty()).then(|| PathBuf::from(value)));
            }
            return Ok(None);
        }
        anyhow::bail!("未找到目录选择器，请安装 zenity 或 kdialog")
    }

    #[cfg(target_os = "macos")]
    {
        let script = r#"POSIX path of (choose folder with prompt "Choose Lumina download folder")"#;
        let output = std::process::Command::new("osascript")
            .args(["-e", script])
            .output()?;
        if !output.status.success() {
            return Ok(None);
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((!value.is_empty()).then(|| PathBuf::from(value)))
    }

    #[cfg(windows)]
    {
        let _ = _initial;
        anyhow::bail!("Windows 目录选择暂未接入")
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = _initial;
        anyhow::bail!("当前平台暂不支持目录选择器")
    }
}

/// 跨平台「用系统默认应用打开」（文件或 URL 均可）：
/// macOS `open`、Windows `cmd /C start ""`（空标题防 URL 被当窗口名）、
/// 其他 `xdg-open`。fire-and-forget：不等待打开结果，UI 动作不阻塞。
fn system_open(target: &str) -> std::io::Result<std::process::Child> {
    #[cfg(target_os = "macos")]
    return std::process::Command::new("open").arg(target).spawn();
    #[cfg(windows)]
    return {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", target])
            .spawn()
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    return std::process::Command::new("xdg-open").arg(target).spawn();
}

/// 预取失败冷却：失败的曲目 60s 内不再重试（巡检会把永久失败的歌无限重试，
/// 持续打签名服务和网络）。
const PREFETCH_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(15);
const MAX_PREFETCH_COUNT: usize = 24;
const MAX_PREFETCH_CONCURRENCY: usize = 6;

/// 预取数量：设置页为默认值；环境变量 `SODAM_PREFETCH_COUNT` 可临时覆盖。
/// 设置值 0 表示关闭，环境变量允许显式写 0。
fn prefetch_ahead_count(configured: usize) -> usize {
    std::env::var("SODAM_PREFETCH_COUNT")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map(|count| count.min(MAX_PREFETCH_COUNT))
        .unwrap_or(configured.min(MAX_PREFETCH_COUNT))
}

fn prefetch_target_count(
    queue: &Queue,
    configured: usize,
    adaptive: bool,
    target_minutes: u32,
) -> usize {
    let fixed = prefetch_ahead_count(configured);
    if fixed == 0 || !adaptive || std::env::var("SODAM_PREFETCH_COUNT").is_ok() {
        return fixed;
    }

    let minimum = fixed.clamp(3, MAX_PREFETCH_COUNT);
    let target_seconds = i64::from(target_minutes.clamp(5, 30)) * 60;
    let mut seconds = 0i64;
    let mut count = 0usize;
    for track in queue.peek_ahead(MAX_PREFETCH_COUNT) {
        count += 1;
        seconds += if track.duration_seconds > 0 {
            track.duration_seconds
        } else {
            240
        };
        if count >= minimum && seconds >= target_seconds {
            break;
        }
    }
    count
        .max(minimum.min(queue.len().saturating_sub(1)))
        .min(MAX_PREFETCH_COUNT)
}

/// 预取并发上限：设置页持久化，环境变量可临时覆盖。
fn prefetch_concurrency(configured: usize) -> usize {
    std::env::var("SODAM_PREFETCH_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .unwrap_or(configured.clamp(1, MAX_PREFETCH_CONCURRENCY))
}
