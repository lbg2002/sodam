//! 应用根视图：状态定义、初始化、输入处理与顶层渲染。

#[path = "app_actions.rs"]
mod actions;
#[path = "app_search.rs"]
mod search_actions;
#[path = "app_updates.rs"]
mod updates_actions;

use gpui::prelude::*;
use gpui::{
    div, px, AnimationExt, Context, EntityInputHandler, FocusHandle, Render, UTF16Selection, Window,
};
use sodam_core::{
    library::{RecommendationSource, SceneCard, SearchScope},
    login::{LoginStatus, QrMatrix},
    models::{
        AlbumDetail, ArtistDetail, LyricLine, PlaylistItem, SceneItem, SearchResults, TrackItem,
    },
    queue::Queue,
    session::{AccountInfo, Session},
    DownloadedTrack, PlaybackEngine, PlaybackState, Settings,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// 封面请求池：有界并发 + 去重 + 队列上限。
///
/// 直接对整页每张封面发请求（尤其是 300 首的歌单）会把网络和 CDN 打爆，
/// 也会让后台线程池占满。池子只保持 `MAX_CONCURRENCY` 个在飞请求，
/// 其余排队；渲染永远只读缓存。
pub(crate) struct CoverPool {
    queue: VecDeque<String>,
    inflight: usize,
    seen: HashSet<String>,
}

impl CoverPool {
    const MAX_CONCURRENCY: usize = 8;
    const MAX_QUEUE: usize = 400;

    fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            inflight: 0,
            seen: HashSet::new(),
        }
    }

    /// 入队（去重 + 队列上限），返回是否新增。
    fn push(&mut self, url: &str) -> bool {
        let url = url.trim();
        if url.is_empty() || self.seen.contains(url) || self.queue.len() >= Self::MAX_QUEUE {
            return false;
        }
        self.seen.insert(url.to_string());
        self.queue.push_back(url.to_string());
        true
    }

    fn next(&mut self) -> Option<String> {
        if self.inflight >= Self::MAX_CONCURRENCY {
            return None;
        }
        let url = self.queue.pop_front()?;
        self.inflight += 1;
        Some(url)
    }

    fn done(&mut self) {
        self.inflight = self.inflight.saturating_sub(1);
    }

    fn clear_pending(&mut self) {
        self.queue.clear();
    }
}

/// 列表一次渲染的行数上限：GPUI 没有虚拟滚动，一次性布局几百行 + 解码封面
/// 会把主线程顶住；分批渲染 + 「显示更多」是这里最稳的做法。
pub const ROW_BATCH: usize = 40;

/// 把扫码状态翻成中文短标签（用于「等待扫码 / 已扫码」这类提示）。
pub(crate) fn status_label(status: LoginStatus, language: Language) -> &'static str {
    match status {
        LoginStatus::Waiting => language.text("等待扫码"),
        LoginStatus::Scanned => language.text("已扫码"),
        LoginStatus::Success => language.text("登录成功"),
        LoginStatus::Expired => language.text("已过期"),
        LoginStatus::Failed => language.text("失败"),
    }
}

use crate::ui;
use crate::ui::i18n::{scene_mode_text, Language};
use crate::ui::theme::{self, ThemeKind};
use crate::views;

/// 左侧导航项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Nav {
    Home,
    Scenes,
    Search,
    Liked,
    Library,
    LocalMusic,
    LocalPlaylists,
    Recent,
    Downloads,
    Artist,
    Album,
    Settings,
    Lyrics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    Account,
    General,
    Playback,
    Lyrics,
    Storage,
    About,
}

/// Status of user-requested GitHub updates; network work never runs in render.
pub enum UpdateState {
    Idle,
    Checking,
    Available(crate::updater::UpdateRelease),
    Installing,
    UpToDate,
    Installed,
    Error(String),
}

impl Root {
    /// 侧栏/页面标题用的导航名；听歌模式跟随当前队列来源动态变化。
    pub fn nav_display_label(&self, nav: Nav) -> String {
        let label = match nav {
            Nav::Home => self.tr("推荐"),
            Nav::Scenes => self.tr("听歌模式"),
            Nav::Search => self.tr("搜索"),
            Nav::Liked => self.tr("我喜欢的音乐"),
            Nav::Library => self.tr("我的歌单"),
            Nav::LocalMusic => self.tr("本地音乐"),
            Nav::LocalPlaylists => self.tr("本地播放列表"),
            Nav::Recent => self.tr("最近播放"),
            Nav::Downloads => self.tr("下载管理"),
            Nav::Artist => self.tr("音乐人"),
            Nav::Album => self.tr("专辑"),
            Nav::Settings => self.tr("设置"),
            Nav::Lyrics => self.tr("正在播放"),
        };
        if nav != Nav::Scenes {
            return label.to_string();
        }
        let active_origin = self
            .switching_queue
            .clone()
            .unwrap_or_else(|| self.queue_origin.clone());
        let QueueOrigin::FeedMode(kind) = active_origin else {
            return label.to_string();
        };
        let scene_text = self
            .recommendation
            .as_ref()
            .and_then(|source| source.scene.as_ref())
            .filter(|scene| scene.sub_queue_type == kind)
            .map(|scene| self.scene_display_text(&scene.sub_queue_type, &scene.text))
            .or_else(|| {
                self.scenes
                    .iter()
                    .find(|scene| scene.sub_queue_type == kind)
                    .map(|scene| self.scene_display_text(&scene.sub_queue_type, &scene.text))
            });
        scene_text.unwrap_or_else(|| label.to_string())
    }
}

/// 登录状态机。
pub enum LoginState {
    /// 还没开始
    Idle,
    /// 正在创建二维码
    Loading,
    /// 二维码已就绪，等待扫码（`status` 是轮询到的最新状态文案）
    Waiting {
        matrix: QrMatrix,
        token: String,
        status: String,
    },
    /// 已登录
    LoggedIn(#[allow(dead_code)] AccountInfo),
    /// 出错（可点重试）
    Failed(String),
}

/// 听歌模式页「常用模式」请求状态。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SceneModesState {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed,
}

impl SceneModesState {
    /// 只有未请求过才自动拉取；失败后交给用户点击重试，避免循环重发。
    pub fn needs_request(self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// 当前播放队列来源，语义对齐官方 queue metaInfo。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueOrigin {
    None,
    Feed,
    FeedMode(String),
    Radio(String),
    Liked,
    Recent,
    LocalMusic,
    LocalPlaylist(String),
    Playlist(String),
    Artist(String),
    Album(String),
    Search,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MiguLoginTab {
    #[default]
    Cookie,
    Sim,
    Sms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MiguInputField {
    #[default]
    Cookie,
    Phone,
    Code,
}

/// 歌曲右键菜单状态：目标曲目与弹出位置。
pub struct TrackMenu {
    pub track: TrackItem,
    pub position: gpui::Point<gpui::Pixels>,
}

/// 沉浸模式右侧内容标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmersiveTab {
    Lyrics,
    Info,
}

/// 根视图状态。
pub struct Root {
    pub nav: Nav,
    /// 页面返回栈；详情页统一使用返回组件。
    pub(crate) nav_history: Vec<Nav>,
    pub(crate) nav_seq: u64,
    pub lyrics_return_nav: Option<Nav>,
    pub theme: ThemeKind,
    pub theme_follows_system: bool,
    pub window_mode: theme::WindowMode,
    pub playback_view_mode: theme::PlaybackViewMode,
    pub content_density: theme::ContentDensity,
    pub fullscreen_controls_visible: bool,
    pub fullscreen_last_interaction: std::time::Instant,
    pub(crate) fullscreen_drag_origin: Option<gpui::Point<gpui::Pixels>>,
    pub(crate) fullscreen_dragged: bool,
    pub immersive_menu_open: bool,
    pub immersive_tab: ImmersiveTab,
    pub desktop_lyrics_open: bool,
    pub root_focus: FocusHandle,
    pub nav_transition_seq: usize,
    pub theme_transition_seq: usize,
    pub search_error: Option<String>,
    pub language: Language,
    pub language_follows_system: bool,
    pub settings: Settings,
    /// 设置页二级分类；切换分类只影响展示，不触发配置重载。
    pub settings_section: SettingsSection,
    pub update_state: UpdateState,
    pub update_progress: String,
    pub(crate) active_settings_slider: Option<crate::views::settings::ActiveSliderDrag>,
    pub session: Option<Session>,
    pub queue: Queue,
    pub queue_origin: QueueOrigin,
    pub playing: bool,
    pub status: String,
    /// 官方推荐队列分页状态。
    pub recommendation: Option<RecommendationSource>,
    pub loading_recommendation: bool,
    /// 点推荐后的整页切换 loading；后台 load-more 不置位。
    pub switching_queue: Option<QueueOrigin>,
    pub switching_label: String,
    pub(crate) queue_switch_seq: u64,
    pub(crate) recommendation_request_seq: u64,
    /// 首页独立每日推荐曲目（与当前播放队列解耦，切换音乐源时独立刷新）。
    pub home_daily_tracks: Arc<Vec<TrackItem>>,
    pub loading_home_daily: bool,
    pub home_daily_error: Option<String>,
    pub(crate) home_daily_seq: u64,
    /// 搜索框内容与焦点。
    pub lyrics: Arc<Vec<LyricLine>>,
    pub lyrics_track_id: String,
    pub lyrics_title: String,
    pub lyrics_artist: String,
    pub lyrics_cover: String,
    pub loading_lyrics: bool,
    pub lyrics_error: Option<String>,
    pub lyrics_active: Option<usize>,
    /// 单调平滑歌词时钟（track_id, 秒），避免 60fps 外插与音频线程步进之间轻微回跳。
    pub(crate) lyric_clock: (String, f64),
    pub lyrics_scroll: gpui::UniformListScrollHandle,
    pub(crate) lyrics_last_scrolled_index: Option<usize>,
    pub(crate) lyrics_last_scrolled_track: String,
    pub(crate) lyrics_scroll_anim_seq: u64,
    pub(crate) lyrics_manual_scroll_until: Option<std::time::Instant>,
    pub(crate) lyrics_last_viewport: (f32, f32),
    /// 防止快速换歌时旧歌词请求回写。
    lyrics_request_seq: u64,
    pub search_input: String,
    pub search_focus: FocusHandle,
    /// 下载管理页使用独立过滤输入，避免与全局搜索页共享关键词。
    pub download_search_input: String,
    pub download_search_focus: FocusHandle,
    pub(crate) download_search_marked_range: Option<std::ops::Range<usize>>,
    /// 搜索结果与加载状态。
    pub results: Arc<Vec<TrackItem>>,
    pub search_results: SearchResults,
    pub search_tab: SearchScope,
    pub searching: bool,
    /// 最近一次真正提交搜索的关键词；用于区分“没搜过”和“搜了没结果”。
    pub search_keyword: String,
    /// 听歌模式页：常用模式与探索歌单。
    pub scenes: Arc<Vec<SceneItem>>,
    pub scene_modes_state: SceneModesState,
    pub(crate) scene_modes_seq: u64,
    pub(crate) scene_cards_seq: u64,
    pub scene_cards: Arc<Vec<SceneCard>>,
    pub loading_scene_cards: bool,
    pub scene_cards_failed: bool,
    /// 听歌模式页的变高虚拟列表状态；只渲染可视行，避免几十张封面同时布局。
    pub scenes_list: gpui::ListState,
    /// 详情页使用独立列表状态，避免页面切换时共享状态导致内容/滚动错乱。
    pub liked_detail_list: gpui::ListState,
    pub library_detail_list: gpui::ListState,
    pub search_playlist_detail_list: gpui::ListState,
    pub artist_detail_list: gpui::ListState,
    pub album_detail_list: gpui::ListState,
    pub(crate) scenes_list_items: usize,
    /// 听歌模式页可用宽度；用于动态计算虚拟网格列数。
    pub scenes_width: Arc<Mutex<f32>>,
    pub scenes_common_columns: usize,
    pub scenes_card_columns: usize,
    /// 我的歌单 / 我喜欢的音乐（进入对应页面时懒加载）。
    pub playlists: Vec<PlaylistItem>,
    pub(crate) playlists_seq: u64,
    pub liked: Arc<Vec<TrackItem>>,
    pub(crate) liked_seq: u64,
    /// 本地最近播放历史，按最近播放时间倒序。
    pub recent: Arc<Vec<TrackItem>>,
    pub recent_scroll: gpui::UniformListScrollHandle,
    pub(crate) recent_recorded_track_id: String,
    /// 「我喜欢的音乐」的曲目 id 集合（列表里的爱心状态）。
    pub liked_ids: Arc<HashSet<String>>,
    /// 已导出到下载目录的曲目；列表、播放栏和下载管理页共享同一状态。
    pub downloads: Arc<Vec<DownloadedTrack>>,
    pub downloaded_ids: Arc<HashSet<String>>,
    /// 用户点了下载但播放缓存尚未生成的曲目。
    pub pending_downloads: HashMap<String, TrackItem>,
    /// 正在执行本地导出的曲目，防止重复点击并发复制。
    pub download_inflight: HashSet<String>,
    pub downloads_loading: bool,
    /// 本轮批量下载涉及的曲目 id；未缓存歌曲仍遵循“等待正常播放产生缓存”的规则。
    pub batch_download_ids: HashSet<String>,
    pub batch_download_total: usize,
    pub batch_download_paused: bool,
    liked_loading: bool,
    /// 收藏 ids 拉取失败（网络等）：置位后等网络就绪信号自动重试。
    pub liked_ids_failed: bool,
    pub loading_library: bool,
    pub loading_liked: bool,
    pub liked_loaded: bool,
    /// 列表滚动句柄：交给 `uniform_list` 之后，UI 滚动位置由 GPUI 维护，
    /// 同时可用于开发期滚动压测（`SODAM_SCROLL_TEST=1`）。
    pub liked_scroll: gpui::UniformListScrollHandle,
    /// 列表可用宽度（由画布测量）：决定折叠哪些列。
    pub list_width: Arc<Mutex<f32>>,
    /// 底部播放栏可用宽度：低于设置阈值时折叠次要按钮。
    pub player_bar_width: Arc<Mutex<f32>>,
    /// 队列抽屉的滚动句柄（打开时锚到「正在播放」）。
    pub queue_scroll: gpui::UniformListScrollHandle,
    /// 队列抽屉是否展开。
    pub queue_open: bool,
    /// 窄窗口时底部播放栏的“更多”菜单。
    pub player_more_open: bool,
    pub sleep_menu_open: bool,
    /// 定时暂停的绝对截止时刻。
    pub sleep_deadline: Option<std::time::Instant>,
    /// 当前歌曲结束后暂停，不继续推进队列。
    pub sleep_after_current: bool,
    /// 当前定时器展示用分钟数；0 表示未设置或“播完当前歌曲”。
    pub sleep_timer_minutes: u32,
    pub volume_before_mute: f32,
    /// 播放栏弹层锚点：触发元素（音质徽章/音量/队列）在窗口里的位置，
    /// 由画布测量，弹层据此精确贴住入口。
    /// 进度条轨道在窗口里的位置（画布测量，鼠标事件据此换算 seek 位置）。
    pub progress_track_bounds: Arc<Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 音量轨道在窗口里的位置（画布测量，鼠标事件据此换算音量）。
    pub volume_track_bounds: Arc<Mutex<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// 打开中的歌单（点卡片后展示曲目）。
    pub open_playlist: Option<(String, String, Arc<Vec<TrackItem>>)>,
    pub loading_playlist: bool,
    /// 搜索结果里的歌单详情；保留在 Search 上下文，不切去「我的歌单」。
    pub search_playlist: Option<(String, String, Arc<Vec<TrackItem>>)>,
    pub loading_search_playlist: bool,
    /// 音乐人 / 专辑详情页。
    pub open_artist: Option<ArtistDetail>,
    pub loading_artist: bool,
    pub loading_artist_tracks: bool,
    pub open_album: Option<AlbumDetail>,
    pub loading_album: bool,
    /// 渲染期收集到的封面需求（虚拟列表只渲染可见行，所以这里排的就是
    /// 「当前真正看得见」的那些封面）。由后台循环定期消费。
    pub cover_requests: Arc<Mutex<Vec<String>>>,
    /// 真实播放过的曲目 id（最近在后）。用于队列抽屉的「已播放」分区；
    /// 不能用「当前下标之前」来推 —— 那会把跳过的歌也算进去（实测踩过）。
    pub played_history: Vec<String>,
    /// 设置页里的登录 modal 是否展开。
    pub login_modal_open: bool,
    pub(crate) login_epoch: u64,
    pub(crate) login_refreshed_at: Option<std::time::Instant>,
    pub(crate) login_auto_refresh_count: u8,
    /// 左上角数据源切换弹层是否展开。
    pub provider_menu_open: bool,
    /// 咪咕登录弹层与输入框状态。
    pub migu_login_modal_open: bool,
    pub migu_login_tab: MiguLoginTab,
    pub migu_active_field: MiguInputField,
    pub migu_cookie_input: String,
    pub migu_phone_input: String,
    pub migu_code_input: String,
    pub migu_input_focus: FocusHandle,
    pub(crate) migu_input_marked_range: Option<std::ops::Range<usize>>,
    pub migu_login_busy: bool,
    pub migu_login_status: String,
    pub(crate) migu_sim_session_seq: u64,
    /// 队列右键菜单：被点中的行下标与鼠标位置。
    pub queue_menu: Option<(usize, gpui::Point<gpui::Pixels>)>,
    /// 搜索/歌单/我喜欢等歌曲行右键菜单。
    pub track_menu: Option<TrackMenu>,
    /// Fcitx/IBus 等 IME 的搜索框预编辑范围（UTF-8 byte range）。
    pub(crate) search_marked_range: Option<std::ops::Range<usize>>,
    /// 播放请求序号：每次 start_track +1。
    ///
    /// 作用：加载是异步的（下载 + 解密），如果用户在 A 加载途中换了 B，
    /// A 完成时必须**作废**，否则会把正在播的 B 顶掉（实测踩过：
    /// B 播一会儿后突然跳回 A，封面也对不上）。
    pub(crate) play_seq: u64,
    /// 播放错误（显示在播放栏：常驻状态条已移除，错误必须有地方可见）。
    pub playback_error: Option<String>,
    /// 连续拉流失败次数（>=3 就停下，避免无限跳歌）。
    pub(crate) consecutive_failures: u32,
    /// 正在预取的曲目 id 集合（多首并行去重；预取结果只写缓存，不改 UI）。
    pub(crate) prefetch_inflight: HashSet<String>,
    /// 预取失败冷却表（曲目 id → 最近失败时刻）：巡检不能把永久失败的歌
    /// （下架/地区受限）每 5 秒无限重试，60s 内不再排。
    pub(crate) prefetch_failed: HashMap<String, std::time::Instant>,
    /// 预取代际令牌：队列/账号切换后，旧任务结果不得回写当前状态。
    pub(crate) prefetch_generation: u64,
    /// 缓存统计快照（音频字节, 歌曲数, 封面字节, 封面张数）：
    /// 后台扫盘后回填，设置页只读它（渲染路径不做同步 IO）。
    pub(crate) cache_summary: (u64, usize, u64, usize),
    /// 已完成播放缓存的曲目 id 快照；渲染只读它，不同步扫盘。
    pub cached_ids: Arc<HashSet<String>>,
    pub(crate) cache_index_loading: bool,
    pub(crate) cache_trim_inflight: bool,
    pub(crate) cache_trim_pending: bool,
    /// 启动恢复：当前歌曲装载完成后跳到这个秒数。
    pub(crate) restore_seek_seconds: Option<f64>,
    /// 启动恢复：Some(false) 表示恢复后保持暂停，Some(true) 表示继续播放。
    pub(crate) restore_was_playing: Option<bool>,
    pub(crate) playback_state_save_inflight: bool,
    /// 正在加载（下载/解密）的曲目：非空时播放栏显示 loading，且进度条不可拖。
    pub pending_track: Option<TrackItem>,
    /// 已处理过的「播完」序号（配合引擎的 finished_seq 自动切歌）。
    pub(crate) last_finished_seq: u64,
    /// 当前曲目是否已经触发过提前衔接，避免 50/100ms 心跳重复切歌。
    pub(crate) transition_triggered_track_id: String,
    /// 拖动进度条时的预览位置（0.0~1.0）：拖动中只改它，松手才真跳。
    pub progress_preview: Option<f32>,
    /// 队列快照（含版本号）：避免抽屉每帧深拷贝整条队列。
    pub queue_cache: (u64, Arc<Vec<TrackItem>>),
    /// 已尝试过的封面 URL（成功在 covers 里，失败的也记下来，避免每帧重复排队）。
    pub cover_attempted: Arc<Mutex<HashSet<String>>>,
    /// 封面缓存：URL → 本地文件。**只由后台任务写入**，渲染路径只读，
    /// 绝不在 render 里发网络请求（否则主线程会被下载卡住）。
    pub covers: Arc<HashMap<String, PathBuf>>,
    pub original_covers: HashMap<String, PathBuf>,
    pub original_cover_attempted: Arc<Mutex<HashSet<String>>>,
    pub ambient_colors: HashMap<String, (u8, u8, u8)>,
    pub(crate) displayed_ambient_rgb: Option<(f32, f32, f32)>,
    pub(crate) cover_pool: CoverPool,
    /// 各列表当前渲染的行数（点「显示更多」时递增）。
    /// 扫码登录状态与轮询中的 token。
    pub login: LoginState,
    pub account: Option<AccountInfo>,
    pub migu_account: Option<AccountInfo>,
    /// 音频播放引擎（rodio，跑在专属线程上）
    pub engine: PlaybackEngine,
}

impl Root {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut settings = Settings::load().merged_with_env();
        let generated = settings.ensure_device_identity() | settings.ensure_login_device();
        if generated {
            let _ = settings.save();
        }
        // 首次运行就把配置落盘：用户可以直接编辑 ~/.config/sodam/config.json
        // 换签名服务 / 钉死设备指纹（默认值已内置，见 sodam_core::config）
        if !Settings::config_path().exists() {
            let _ = settings.save();
        }
        let theme_follows_system = ThemeKind::from_key(&settings.theme).is_none();
        let theme = ThemeKind::from_key(&settings.theme)
            .unwrap_or_else(|| theme::theme_from_appearance(cx.window_appearance()));
        theme::set_theme(theme);
        theme::set_reduced_motion(settings.reduced_motion);
        theme::set_dynamic_cover_color(settings.dynamic_cover_color);
        let window_mode = theme::WindowMode::from_key(&settings.window_mode);
        let playback_view_mode = theme::PlaybackViewMode::from_key(&settings.playback_view_mode);
        let content_density = theme::ContentDensity::from_key(&settings.content_density);
        let (language, language_follows_system) = match Language::from_key(&settings.language) {
            Some(Language::System) | None => (Language::system_locale(), true),
            Some(language) => (language, false),
        };
        let session = Session::new(settings.clone());
        let status = if settings.is_ready_for_vip() {
            if language.is_zh() {
                language
                    .text("已配置登录与签名服务，可以去「搜索」或「推荐」了")
                    .to_string()
            } else {
                "Signed in and signer ready. Try Discover or Search.".to_string()
            }
        } else {
            if language.is_zh() {
                language.text("还没配好：请在「设置」里填 Cookie 与签名服务地址（或设 SODA_COOKIE / QISHUI_SIGNER_URL）").to_string()
            } else {
                "Not ready: set Cookie and signer URL in Settings (or use SODA_COOKIE / QISHUI_SIGNER_URL)".to_string()
            }
        };
        let restored_playback = PlaybackState::load();
        let mut queue = restored_playback
            .as_ref()
            .map(|state| Queue::new(state.queue.clone()))
            .unwrap_or_else(|| Queue::new(Vec::<TrackItem>::new()));
        if let Some(state) = restored_playback.as_ref() {
            queue.mode = state.mode;
            let _ = queue.jump(state.index);
        }
        let queue_cache = (queue.revision(), Arc::new(queue.tracks().to_vec()));
        let restore_seek_seconds = restored_playback
            .as_ref()
            .map(|state| state.position_seconds)
            .filter(|position| *position > 0.0);
        let restore_was_playing = restored_playback.as_ref().map(|state| state.was_playing);

        let recent = Arc::new(sodam_core::history::load_tracks());
        let pending_downloads: HashMap<String, TrackItem> =
            sodam_core::downloads::load_pending_downloads()
                .unwrap_or_default()
                .into_iter()
                .map(|track| (track.id.clone(), track))
                .collect();

        let can_browse = settings.can_browse_active_provider();
        let active_logged_in = settings.is_provider_logged_in(settings.active_provider());
        let mut root = Self {
            // 未登录且当前音源不可免登录浏览时才停留在设置页
            nav: if can_browse {
                Nav::Lyrics
            } else {
                Nav::Settings
            },
            nav_history: Vec::new(),
            nav_seq: 0,
            lyrics_return_nav: if can_browse { Some(Nav::Home) } else { None },
            theme,
            theme_follows_system,
            window_mode,
            playback_view_mode,
            content_density,
            fullscreen_controls_visible: true,
            fullscreen_last_interaction: std::time::Instant::now(),
            fullscreen_drag_origin: None,
            fullscreen_dragged: false,
            immersive_menu_open: false,
            immersive_tab: ImmersiveTab::Lyrics,
            desktop_lyrics_open: false,
            root_focus: cx.focus_handle(),
            nav_transition_seq: 0,
            theme_transition_seq: 0,
            search_error: None,
            language,
            language_follows_system,
            settings,
            settings_section: if can_browse {
                SettingsSection::General
            } else {
                SettingsSection::Account
            },
            update_state: UpdateState::Idle,
            update_progress: String::new(),
            active_settings_slider: None,
            session: Some(session),
            queue,
            queue_origin: QueueOrigin::None,
            played_history: Vec::new(),
            login_modal_open: false,
            login_epoch: 0,
            login_refreshed_at: None,
            login_auto_refresh_count: 0,
            provider_menu_open: false,
            migu_login_modal_open: false,
            migu_login_tab: MiguLoginTab::Cookie,
            migu_active_field: MiguInputField::Cookie,
            migu_cookie_input: String::new(),
            migu_phone_input: String::new(),
            migu_code_input: String::new(),
            migu_input_focus: cx.focus_handle(),
            migu_input_marked_range: None,
            migu_login_busy: false,
            migu_login_status: String::new(),
            migu_sim_session_seq: 0,
            queue_menu: None,
            track_menu: None,
            search_marked_range: None,
            download_search_marked_range: None,
            play_seq: 0,
            playback_error: None,
            consecutive_failures: 0,
            playing: false,
            recommendation: None,
            loading_recommendation: false,
            switching_queue: None,
            switching_label: language.text("推荐队列").to_string(),
            queue_switch_seq: 0,
            recommendation_request_seq: 0,
            home_daily_tracks: Arc::new(Vec::new()),
            loading_home_daily: false,
            home_daily_error: None,
            home_daily_seq: 0,
            status,
            lyrics: Arc::new(Vec::new()),
            lyrics_track_id: String::new(),
            lyrics_title: String::new(),
            lyrics_artist: String::new(),
            lyrics_cover: String::new(),
            loading_lyrics: false,
            lyrics_error: None,
            lyrics_active: None,
            lyric_clock: (String::new(), 0.0),
            lyrics_scroll: gpui::UniformListScrollHandle::new(),
            lyrics_last_scrolled_index: None,
            lyrics_last_scrolled_track: String::new(),
            lyrics_scroll_anim_seq: 0,
            lyrics_manual_scroll_until: None,
            lyrics_last_viewport: (0.0, 0.0),
            lyrics_request_seq: 0,
            search_input: String::new(),
            search_focus: cx.focus_handle(),
            download_search_input: String::new(),
            download_search_focus: cx.focus_handle(),
            results: Arc::new(Vec::new()),
            search_results: SearchResults::default(),
            search_tab: SearchScope::All,
            searching: false,
            search_keyword: String::new(),
            scenes: Arc::new(Vec::new()),
            scene_modes_state: SceneModesState::Idle,
            scene_modes_seq: 0,
            scene_cards_seq: 0,
            scene_cards: Arc::new(Vec::new()),
            loading_scene_cards: false,
            scene_cards_failed: false,
            scenes_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(theme::space::XL)),
            liked_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            library_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            search_playlist_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            artist_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            album_detail_list: gpui::ListState::new(
                1,
                gpui::ListAlignment::Top,
                px(theme::space::XXL),
            ),
            scenes_list_items: 0,
            scenes_width: Arc::new(Mutex::new(0.0)),
            scenes_common_columns: 4,
            scenes_card_columns: 4,
            playlists: Vec::new(),
            playlists_seq: 0,
            liked: Arc::new(Vec::new()),
            liked_seq: 0,
            recent,
            recent_scroll: gpui::UniformListScrollHandle::new(),
            recent_recorded_track_id: String::new(),
            liked_ids: Arc::new(HashSet::new()),
            downloads: Arc::new(Vec::new()),
            downloaded_ids: Arc::new(HashSet::new()),
            pending_downloads,
            download_inflight: HashSet::new(),
            downloads_loading: false,
            batch_download_ids: HashSet::new(),
            batch_download_total: 0,
            batch_download_paused: false,
            liked_loading: false,
            liked_ids_failed: false,
            loading_library: false,
            loading_liked: false,
            liked_loaded: false,
            liked_scroll: gpui::UniformListScrollHandle::new(),
            list_width: Arc::new(Mutex::new(1200.0)),
            player_bar_width: Arc::new(Mutex::new(1200.0)),
            queue_scroll: gpui::UniformListScrollHandle::new(),
            open_playlist: None,
            loading_playlist: false,
            search_playlist: None,
            loading_search_playlist: false,
            open_artist: None,
            loading_artist: false,
            loading_artist_tracks: false,
            open_album: None,
            loading_album: false,
            queue_open: false,
            player_more_open: false,
            sleep_menu_open: false,
            sleep_deadline: None,
            sleep_after_current: false,
            sleep_timer_minutes: 0,
            volume_before_mute: 1.0,
            progress_track_bounds: Arc::new(Mutex::new(None)),
            volume_track_bounds: Arc::new(Mutex::new(None)),
            prefetch_inflight: HashSet::new(),
            prefetch_failed: HashMap::new(),
            prefetch_generation: 0,
            cache_summary: (0, 0, 0, 0),
            cached_ids: Arc::new(HashSet::new()),
            cache_index_loading: false,
            cache_trim_inflight: false,
            cache_trim_pending: false,
            restore_seek_seconds,
            restore_was_playing,
            playback_state_save_inflight: false,
            pending_track: None,
            last_finished_seq: 0,
            transition_triggered_track_id: String::new(),
            progress_preview: None,
            queue_cache,
            cover_attempted: Arc::new(Mutex::new(HashSet::new())),
            cover_requests: Arc::new(Mutex::new(Vec::new())),
            covers: Arc::new(HashMap::new()),
            original_covers: HashMap::new(),
            original_cover_attempted: Arc::new(Mutex::new(HashSet::new())),
            ambient_colors: HashMap::new(),
            displayed_ambient_rgb: None,
            cover_pool: CoverPool::new(),
            login: LoginState::Idle,
            account: None,
            migu_account: None,
            engine: PlaybackEngine::new(),
        };
        if !root.settings.cookie.trim().is_empty() {
            root.refresh_account(cx);
        }
        if !root.settings.migu_cookie.trim().is_empty() {
            root.refresh_migu_account(cx);
        }
        if can_browse {
            if active_logged_in && !root.settings.lazy_startup {
                root.load_liked_ids(cx);
            }
            root.load_home_daily_tracks(cx);
            if matches!(root.nav, Nav::Home | Nav::Scenes) {
                root.load_scenes(cx);
            }
            if root.queue.is_empty() {
                root.start_recommendation(false, cx);
            } else {
                let mut covers = Vec::new();
                if let Some(current) = root.queue.current() {
                    if !current.cover.trim().is_empty() {
                        covers.push(current.cover.clone());
                    }
                }
                let extra_limit = if root.settings.lazy_startup {
                    4
                } else {
                    usize::MAX
                };
                for track in root.queue.tracks().iter().take(extra_limit) {
                    if !track.cover.trim().is_empty() && !covers.contains(&track.cover) {
                        covers.push(track.cover.clone());
                    }
                }
                root.ensure_covers(&covers, cx);
                root.status = root.tr("已恢复上次播放队列").to_string();
                root.open_lyrics(cx);
                root.start_track(cx);
            }
        } else {
            root.status = root.tr("请先在「设置 → 账户」扫码登录").to_string();
        }
        // 开发/验证便利：`SODAM_QUERY="周杰伦" cargo run -p sodam` 启动即搜索一次
        if let Ok(query) = std::env::var("SODAM_QUERY") {
            if !query.trim().is_empty() {
                root.search_input = query;
                root.nav = Nav::Search;
                root.on_nav_changed(cx);
                root.run_search(cx);
            }
        }
        // 开发/验证便利：`SODAM_NAV=library|l liked|search|scenes|home` 直接落到某个页面
        if let Ok(nav) = std::env::var("SODAM_NAV") {
            root.nav = match nav.trim().to_lowercase().as_str() {
                "home" => Nav::Home,
                "scenes" => Nav::Scenes,
                "search" => Nav::Search,
                "liked" => Nav::Liked,
                "library" => Nav::Library,
                "local" | "local-music" => Nav::LocalMusic,
                "local-playlists" => Nav::LocalPlaylists,
                "recent" => Nav::Recent,
                "downloads" | "download" => Nav::Downloads,
                "artist" => Nav::Artist,
                "album" => Nav::Album,
                "settings" => Nav::Settings,
                _ => root.nav,
            };
            root.on_nav_changed(cx);
            cx.notify();
        }
        // 封面需求消费循环：渲染只往队列里塞 URL，这里统一喂给请求池
        //（最多 8 并发 + 去重），避免渲染过程中做任何网络/状态更新。
        {
            let queue = root.cover_requests.clone();
            cx.spawn(async move |this, cx| loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(60))
                    .await;
                let pending: Vec<String> = {
                    let mut queue = match queue.lock() {
                        Ok(queue) => queue,
                        Err(_) => continue,
                    };
                    if queue.is_empty() {
                        continue;
                    }
                    std::mem::take(&mut *queue)
                };
                let _ = this.update(cx, |root, cx| root.ensure_covers(&pending, cx));
            })
            .detach();
        }

        // 开发期滚动压测：`SODAM_SCROLL_TEST=1` 时按行推进滚动，
        // 配合 `SODAM_FRAME_LOG=1` 就能量出「滑动是否掉帧」，不用手工滚。
        if std::env::var("SODAM_SCROLL_TEST").is_ok() {
            let handle = root.liked_scroll.clone();
            cx.spawn(async move |_this, cx| {
                let mut item = 0usize;
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(32))
                        .await;
                    item = if item > 380 { 0 } else { item + 2 };
                    handle.scroll_to_item(item, gpui::ScrollStrategy::Center);
                    cx.refresh();
                }
            })
            .detach();
        }
        if root.settings.lazy_startup {
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(650))
                    .await;
                this.update(cx, |root, cx| {
                    if root
                        .settings
                        .is_provider_logged_in(root.settings.active_provider())
                    {
                        root.load_liked_ids(cx);
                    }
                    root.refresh_downloads(cx);
                    root.refresh_audio_cache_index(cx);
                    root.trim_cache_if_needed(cx);
                });
            })
            .detach();
        } else {
            root.refresh_downloads(cx);
            root.refresh_audio_cache_index(cx);
            root.trim_cache_if_needed(cx);
        }
        Self::start_heartbeat(cx);

        // 开发验证用：`SODAM_AUTOPLAY=1` 进收藏页并自动播放第一首；
        // `SODAM_POPUP=quality|queue|volume` 启动即打开对应弹层（便于截图核对）。
        if std::env::var("SODAM_AUTOLOGIN").is_ok() && !root.settings.cookie.trim().is_empty() {
            root.login_modal_open = true;
            root.start_login(cx);
        }
        if std::env::var("SODAM_AUTOPLAY").is_ok() {
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(2500))
                    .await;
                this.update(cx, |root, cx| {
                    if !root.liked.is_empty() {
                        root.play_from_arc(root.liked.clone(), 0, cx);
                    }
                });
            })
            .detach();
        }
        // 竞态复现：先播 A，300ms 后立刻换 B（验证 A 的加载结果会被丢弃）
        if std::env::var("SODAM_RACE_TEST").is_ok() {
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                for _ in 0..60 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(500))
                        .await;
                    let ready = this.update(cx, |root, _cx| root.liked.len() > 8);
                    if ready {
                        break;
                    }
                }
                // 挑两首「不在缓存里」的歌，才能真正制造「A 还在下载时就切 B」
                let picks = this.update(cx, |root, _cx| {
                    let session = root.session.as_ref()?;
                    let tracks = root.liked.as_ref();
                    let mut picks = Vec::new();
                    for (index, track) in tracks.iter().enumerate() {
                        if !session.is_cached(&track.id) {
                            picks.push(index);
                            if picks.len() == 2 {
                                break;
                            }
                        }
                    }
                    (picks.len() == 2).then_some(picks)
                });
                let Some(picks) = picks else {
                    if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                        eprintln!("[player] 竞态测试：缓存里找不到两首未下载的歌，跳过");
                    }
                    return;
                };
                if std::env::var("SODAM_PLAYER_LOG").is_ok() {
                    eprintln!("[player] 竞态测试：A=#{}, B=#{}", picks[0], picks[1]);
                }
                this.update(cx, |root, cx| {
                    root.play_from(root.liked.as_ref().clone(), picks[0], cx);
                });
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                this.update(cx, |root, cx| {
                    root.play_from(root.liked.as_ref().clone(), picks[1], cx);
                });
            })
            .detach();
        }
        if let Ok(index) = std::env::var("SODAM_JUMP_TEST") {
            let index: usize = index.trim().parse().unwrap_or(0);
            let this = cx.entity();
            cx.spawn(async move |_this, cx| {
                // 等收藏列表加载完（队列非空）再模拟点击
                for _ in 0..60 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(500))
                        .await;
                    let ready = this.update(cx, |root, _cx| root.queue.len() > index);

                    if ready {
                        break;
                    }
                }
                this.update(cx, |root, cx| {
                    root.jump_in_queue(index, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        if std::env::var("SODAM_POPUP")
            .map(|value| value.trim() == "queue")
            .unwrap_or(false)
        {
            root.queue_open = true;
        }
        root
    }
}

fn utf16_to_byte_offset(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (byte_offset, character) in text.char_indices() {
        if units >= offset {
            return byte_offset;
        }
        units += character.len_utf16();
    }
    text.len()
}

fn byte_to_utf16_offset(text: &str, offset: usize) -> usize {
    text.char_indices()
        .take_while(|(byte_offset, _)| *byte_offset < offset)
        .map(|(_, character)| character.len_utf16())
        .sum()
}

fn byte_range_from_utf16(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    let start = utf16_to_byte_offset(text, range.start);
    let end = utf16_to_byte_offset(text, range.end);
    start.min(end)..start.max(end)
}

fn utf16_range_from_byte(text: &str, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
    byte_to_utf16_offset(text, range.start)..byte_to_utf16_offset(text, range.end)
}

impl Root {
    pub fn migu_active_input(&self) -> &str {
        match self.migu_active_field {
            MiguInputField::Cookie => &self.migu_cookie_input,
            MiguInputField::Phone => &self.migu_phone_input,
            MiguInputField::Code => &self.migu_code_input,
        }
    }

    pub fn migu_active_input_mut(&mut self) -> &mut String {
        match self.migu_active_field {
            MiguInputField::Cookie => &mut self.migu_cookie_input,
            MiguInputField::Phone => &mut self.migu_phone_input,
            MiguInputField::Code => &mut self.migu_code_input,
        }
    }

    pub fn migu_input_focused(&self, window: &Window) -> bool {
        self.migu_login_modal_open && self.migu_input_focus.is_focused(window)
    }

    pub fn active_provider(&self) -> sodam_core::MusicProvider {
        self.settings.active_provider()
    }

    pub fn provider_display_name(&self, provider: sodam_core::MusicProvider) -> &'static str {
        if self.language.is_zh() {
            provider.name_zh()
        } else {
            provider.name_en()
        }
    }
}

impl EntityInputHandler for Root {
    fn text_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        actual_range: &mut Option<std::ops::Range<usize>>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.migu_input_focused(window) {
            let range = byte_range_from_utf16(self.migu_active_input(), range_utf16);
            actual_range.replace(utf16_range_from_byte(
                self.migu_active_input(),
                range.clone(),
            ));
            return Some(self.migu_active_input()[range].to_string());
        }
        if self.download_search_focus.is_focused(window) {
            let range = byte_range_from_utf16(&self.download_search_input, range_utf16);
            actual_range.replace(utf16_range_from_byte(
                &self.download_search_input,
                range.clone(),
            ));
            return Some(self.download_search_input[range].to_string());
        }
        if self.search_input_focused(window) {
            let range = self.search_byte_range_from_utf16(range_utf16);
            actual_range.replace(self.search_utf16_range_from_byte(range.clone()));
            return Some(self.search_input[range].to_string());
        }
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.migu_input_focused(window) {
            let len = self.migu_active_input().len();
            let range = self.migu_input_marked_range.clone().unwrap_or(len..len);
            return Some(UTF16Selection {
                range: utf16_range_from_byte(self.migu_active_input(), range),
                reversed: false,
            });
        }
        if self.download_search_focus.is_focused(window) {
            let range = self
                .download_search_marked_range
                .clone()
                .unwrap_or(self.download_search_input.len()..self.download_search_input.len());
            return Some(UTF16Selection {
                range: utf16_range_from_byte(&self.download_search_input, range),
                reversed: false,
            });
        }
        if self.search_input_focused(window) {
            let range = self
                .search_marked_range
                .clone()
                .unwrap_or(self.search_input.len()..self.search_input.len());
            return Some(UTF16Selection {
                range: self.search_utf16_range_from_byte(range),
                reversed: false,
            });
        }
        None
    }

    fn marked_text_range(
        &self,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        if self.migu_input_focused(window) {
            return self
                .migu_input_marked_range
                .as_ref()
                .map(|range| utf16_range_from_byte(self.migu_active_input(), range.clone()));
        }
        if self.download_search_focus.is_focused(window) {
            return self
                .download_search_marked_range
                .as_ref()
                .map(|range| utf16_range_from_byte(&self.download_search_input, range.clone()));
        }
        if self.search_input_focused(window) {
            return self
                .search_marked_range
                .as_ref()
                .map(|range| self.search_utf16_range_from_byte(range.clone()));
        }
        None
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = if self.migu_input_focused(window) {
            self.migu_input_marked_range.take().is_some()
        } else if self.download_search_focus.is_focused(window) {
            self.download_search_marked_range.take().is_some()
        } else {
            self.search_marked_range.take().is_some()
        };
        if changed {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.migu_input_focused(window) {
            let marked = self.migu_input_marked_range.take();
            let buf = self.migu_active_input_mut();
            let range = range_utf16
                .map(|r| byte_range_from_utf16(buf, r))
                .or(marked)
                .unwrap_or(buf.len()..buf.len());
            buf.replace_range(range, text);
            cx.notify();
            return;
        }
        if self.download_search_focus.is_focused(window) {
            let range = range_utf16
                .map(|range| byte_range_from_utf16(&self.download_search_input, range))
                .or_else(|| self.download_search_marked_range.clone())
                .unwrap_or(self.download_search_input.len()..self.download_search_input.len());
            self.download_search_input.replace_range(range, text);
            self.download_search_marked_range = None;
            cx.notify();
            return;
        }
        if self.search_input_focused(window) {
            let range = self.search_replacement_range(range_utf16);
            self.search_input.replace_range(range, text);
            self.search_marked_range = None;
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<std::ops::Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.migu_input_focused(window) {
            let marked = self.migu_input_marked_range.take();
            let buf = self.migu_active_input_mut();
            let range = range_utf16
                .map(|r| byte_range_from_utf16(buf, r))
                .or(marked)
                .unwrap_or(buf.len()..buf.len());
            let start = range.start;
            buf.replace_range(range, new_text);
            let end = start + new_text.len();
            self.migu_input_marked_range = Some(start..end);
            cx.notify();
            return;
        }
        if self.download_search_focus.is_focused(window) {
            let range = range_utf16
                .map(|range| byte_range_from_utf16(&self.download_search_input, range))
                .or_else(|| self.download_search_marked_range.clone())
                .unwrap_or(self.download_search_input.len()..self.download_search_input.len());
            let start = range.start;
            self.download_search_input.replace_range(range, new_text);
            let end = start + new_text.len();
            self.download_search_marked_range = Some(start..end);
            cx.notify();
            return;
        }
        if self.search_input_focused(window) {
            let range = self.search_replacement_range(range_utf16);
            let start = range.start;
            self.search_input.replace_range(range, new_text);
            let end = start + new_text.len();
            self.search_marked_range = Some(start..end);
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        element_bounds: gpui::Bounds<gpui::Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::Bounds<gpui::Pixels>> {
        (self.migu_input_focused(window)
            || self.download_search_focus.is_focused(window)
            || self.search_input_focused(window))
        .then_some(element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        if self.migu_input_focused(window) {
            return Some(self.migu_active_input().chars().map(char::len_utf16).sum());
        }
        if self.download_search_focus.is_focused(window) {
            return Some(
                self.download_search_input
                    .chars()
                    .map(char::len_utf16)
                    .sum(),
            );
        }
        if self.search_input_focused(window) {
            return Some(self.search_input.chars().map(char::len_utf16).sum());
        }
        None
    }

    fn text_length_utf16(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> Option<usize> {
        if self.migu_input_focused(window) {
            return Some(self.migu_active_input().chars().map(char::len_utf16).sum());
        }
        if self.download_search_focus.is_focused(window) {
            return Some(
                self.download_search_input
                    .chars()
                    .map(char::len_utf16)
                    .sum(),
            );
        }
        if self.search_input_focused(window) {
            return Some(self.search_input.chars().map(char::len_utf16).sum());
        }
        None
    }

    fn accepts_text_input(&self, window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.migu_input_focused(window)
            || self.download_search_focus.is_focused(window)
            || self.search_input_focused(window)
    }
}

impl Root {
    /// 计算经平滑外插且单调递增的歌词播放时钟（秒）。
    pub(crate) fn smooth_lyric_position(
        &self,
        snapshot: &sodam_core::audio::PlaybackSnapshot,
    ) -> f64 {
        let raw = snapshot.interpolated_position_seconds()
            - self.settings.lyrics_offset_ms as f64 / 1000.0;
        if self.lyric_clock.0 == snapshot.track_id && snapshot.playing {
            let prev = self.lyric_clock.1;
            if raw < prev && prev - raw < 0.18 {
                return prev;
            }
        }
        raw
    }

    /// 所有歌词界面共用同一套“当前行”判定。
    ///
    /// 只有歌词与音频引擎属于同一首歌时才返回索引，避免切歌/后台装载期间
    /// 用新歌曲的播放时间去推进上一首歌词。
    pub fn synced_lyrics_active(&self) -> Option<usize> {
        if self.lyrics.is_empty() {
            return None;
        }
        let snapshot = self.engine.snapshot();
        // 引擎已经自然/异常结束时不要继续显示最后一行；切歌正在装载时，
        // 也不要用旧引擎的进度推进上一首歌词。主页面、桌面歌词和 GNOME
        // 顶栏都调用这一方法，因此三处以同一个“音频事实源”为准。
        if snapshot.finished
            || snapshot.track_id.is_empty()
            || self.lyrics_track_id != snapshot.track_id
            || self
                .pending_track
                .as_ref()
                .is_some_and(|pending| pending.id != snapshot.track_id)
        {
            return None;
        }
        let position = self.smooth_lyric_position(&snapshot);
        self.lyrics
            .iter()
            .rposition(|line| {
                let lead = if line.words.len() > 1 { 0.08 } else { 0.20 };
                position + lead >= line.start_seconds
            })
            .or_else(|| (!self.lyrics.is_empty()).then_some(0))
    }

    pub fn tr(&self, text: &'static str) -> &'static str {
        self.language.text(text)
    }

    /// 听歌模式展示名：中文环境用服务端名，英文环境用固定映射。
    pub fn scene_display_text(&self, sub_queue_type: &str, fallback: &str) -> String {
        scene_mode_text(self.language, sub_queue_type, fallback).to_string()
    }

    pub fn localized(&self, key: &'static str, args: &[String]) -> String {
        self.language.textf(key, args)
    }

    pub fn set_status(&mut self, key: &'static str, args: &[String]) {
        self.status = self.localized(key, args);
    }

    pub fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        self.language = language;
        self.language_follows_system = false;
        self.settings.language = language.key().to_string();
        let save_result = self.settings.save();
        self.status = match save_result {
            Ok(()) => {
                if language.is_zh() {
                    language.text("语言已切换为中文").to_string()
                } else {
                    language.text("Language switched to English").to_string()
                }
            }
            Err(err) => {
                if self.language.is_zh() {
                    language.textf("语言已切换，但保存失败：{err}", &[err.to_string()])
                } else {
                    format!("Language switched, but saving failed: {err}")
                }
            }
        };
        cx.notify();
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 开发期帧耗时探针（`SODAM_FRAME_LOG=1`）：渲染超过 16ms 就打一行。
        // 排查「UI 卡死」先看这里，而不是靠感觉。
        let frame_started = std::time::Instant::now();
        if self.theme_follows_system {
            self.theme = theme::theme_from_appearance(window.appearance());
        }
        theme::set_theme(self.theme);
        theme::set_ui_font_size(self.settings.ui_font_size);
        theme::set_reduced_motion(self.settings.reduced_motion);
        theme::set_dynamic_cover_color(self.settings.dynamic_cover_color);
        if self.nav == Nav::Scenes || self.nav == Nav::Home {
            self.sync_scenes_list();
        }
        let ambient_url = self
            .pending_track
            .as_ref()
            .or_else(|| self.queue.current())
            .map(|track| track.cover.clone());
        let target_ambient = ambient_url
            .as_deref()
            .and_then(|url| self.ambient_colors.get(url).copied());
        if self.displayed_ambient_rgb.is_none() {
            if let Some((r, g, b)) = target_ambient {
                self.displayed_ambient_rgb = Some((f32::from(r), f32::from(g), f32::from(b)));
            }
        }
        let effective_ambient = if self.settings.dynamic_cover_color {
            self.displayed_ambient_rgb
                .map(|(r, g, b)| (r.round() as u8, g.round() as u8, b.round() as u8))
                .or(target_ambient)
        } else {
            None
        };
        if std::env::var("SODAM_THEME_LOG").is_ok() {
            eprintln!(
                "[theme] current={:?} url={:?} target={:?} effective={:?}",
                self.queue.current().map(|track| track.title.clone()),
                ambient_url,
                target_ambient,
                effective_ambient
            );
        }
        theme::set_ambient_rgb(effective_ambient);
        if self.nav == Nav::Lyrics || self.window_mode == theme::WindowMode::Fullscreen {
            let active = self.synced_lyrics_active();
            self.lyrics_active = active;
            self.maybe_smooth_scroll_lyrics(cx);
        }

        let viewport = window.viewport_size();
        let viewport_w = f32::from(viewport.width);
        let viewport_h = f32::from(viewport.height);

        // 根据窗口实际尺寸与手动折叠开关区分响应式层级
        let is_compact_mode = self.window_mode == theme::WindowMode::Compact
            || (viewport_w < 480.0 && viewport_h < 280.0);
        let is_fullscreen_mode =
            !is_compact_mode && self.window_mode == theme::WindowMode::Fullscreen;
        let is_narrow_window = viewport_w < theme::breakpoints::NARROW_W;
        let use_compact_sidebar = !is_narrow_window
            && (self.settings.sidebar_collapsed
                || self.window_mode == theme::WindowMode::HalfScreen
                || viewport_w < theme::breakpoints::COMPACT_W);

        let toast_left = if is_fullscreen_mode || is_compact_mode || is_narrow_window {
            theme::space::XL
        } else if use_compact_sidebar {
            theme::SIDEBAR_COMPACT_W + theme::space::XL
        } else {
            theme::SIDEBAR_W + theme::space::XL
        };

        let bg = if is_fullscreen_mode || self.nav == Nav::Lyrics {
            theme::immersive_background()
        } else {
            theme::ambient_background()
        };

        let main_stage: gpui::AnyElement = if is_compact_mode {
            views::lyrics::compact_window_view(self, cx)
        } else if is_fullscreen_mode {
            views::lyrics::fullscreen_immersive_view(self, window, cx)
        } else {
            let page_content = views::render(self, window, cx);
            let animated_page: gpui::AnyElement = if theme::motion_enabled() {
                div()
                    .size_full()
                    .child(page_content)
                    .with_animation(
                        gpui::ElementId::Name(
                            format!(
                                "page-stage-{}-{}-{}",
                                self.nav as usize,
                                self.nav_transition_seq,
                                self.theme_transition_seq
                            )
                            .into(),
                        ),
                        gpui::Animation::new(std::time::Duration::from_millis(190))
                            .with_easing(gpui::ease_in_out),
                        |this, delta| {
                            this.opacity(0.35 + delta * 0.65)
                                .mt(px((1.0 - delta) * 6.0))
                        },
                    )
                    .into_any_element()
            } else {
                div().size_full().child(page_content).into_any_element()
            };

            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .when(is_narrow_window, |this| {
                    this.child(ui::sidebar::render_top_nav(self, cx))
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h(px(0.0))
                        .when(!is_narrow_window && use_compact_sidebar, |this| {
                            this.child(ui::sidebar::render_compact(self, cx))
                        })
                        .when(!is_narrow_window && !use_compact_sidebar, |this| {
                            this.child(ui::sidebar::render(self, cx))
                        })
                        .child(div().flex_1().min_w(px(0.0)).h_full().child(animated_page))
                        .when(self.queue_open, |this| {
                            this.child(ui::player_bar::queue_drawer(self, cx))
                        }),
                )
                .when(
                    self.settings.bottom_lyrics_enabled && self.nav != Nav::Lyrics,
                    |this| this.child(ui::player_bar::bottom_lyrics_strip(self, cx)),
                )
                .child(ui::player_bar::render(self, cx))
                .into_any_element()
        };

        let text_input_focused = (!is_fullscreen_mode
            && ((self.nav == Nav::Search && self.search_focus.is_focused(window))
                || (self.nav == Nav::Downloads && self.download_search_focus.is_focused(window))))
            || self.migu_input_focused(window);
        if !text_input_focused && !self.root_focus.is_focused(window) {
            self.root_focus.focus(window, cx);
        }

        let element = div()
            .id("root-window")
            .track_focus(&self.root_focus)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(theme::ui_font_family())
            .on_key_down(
                cx.listener(|root, event: &gpui::KeyDownEvent, _window, cx| {
                    let key = event.keystroke.key.as_str();
                    if key.eq_ignore_ascii_case("escape") {
                        if matches!(root.update_state, UpdateState::Available(_)) {
                            root.update_state = UpdateState::Idle;
                            cx.notify();
                        } else if root.immersive_menu_open {
                            root.immersive_menu_open = false;
                            cx.notify();
                        } else if root.provider_menu_open {
                            root.provider_menu_open = false;
                            cx.notify();
                        } else if root.migu_login_modal_open {
                            root.migu_login_modal_open = false;
                            root.migu_sim_session_seq = root.migu_sim_session_seq.wrapping_add(1);
                            cx.notify();
                        } else if root.window_mode != theme::WindowMode::Normal {
                            root.set_window_mode(theme::WindowMode::Normal, cx);
                        }
                    } else if key.eq_ignore_ascii_case("f11") {
                        let next = if root.window_mode == theme::WindowMode::Fullscreen {
                            theme::WindowMode::Normal
                        } else {
                            theme::WindowMode::Fullscreen
                        };
                        root.set_window_mode(next, cx);
                    }
                }),
            )
            .on_mouse_move(
                cx.listener(|root, event: &gpui::MouseMoveEvent, _window, cx| {
                    if let Some(drag) = root.active_settings_slider {
                        if event.pressed_button == Some(gpui::MouseButton::Left) {
                            if let Some(next) = crate::views::settings::slider_value_from_rect(
                                drag.left,
                                drag.width,
                                f32::from(event.position.x),
                                drag.min,
                                drag.max,
                                drag.step,
                            ) {
                                (drag.preview)(root, next, cx);
                            }
                        } else {
                            root.active_settings_slider = None;
                            (drag.commit)(root, cx);
                        }
                    }
                    if root.window_mode == theme::WindowMode::Fullscreen {
                        root.fullscreen_last_interaction = std::time::Instant::now();
                        if !root.fullscreen_controls_visible {
                            root.fullscreen_controls_visible = true;
                            cx.notify();
                        }
                    }
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|root, _event, _window, cx| {
                    if let Some(drag) = root.active_settings_slider.take() {
                        (drag.commit)(root, cx);
                    }
                }),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|root, _event, _window, cx| {
                    if let Some(drag) = root.active_settings_slider.take() {
                        (drag.commit)(root, cx);
                    }
                }),
            )
            // macOS 隐藏系统标题栏，顶部留出红绿灯的高度；
            // Windows/Linux 隐藏系统标题栏后由应用自绘拖拽区与控制按钮（全屏沉浸模式隐藏顶栏）。
            .when(cfg!(target_os = "macos") && !is_fullscreen_mode, |this| {
                this.pt(px(28.0))
            })
            .when(
                cfg!(any(target_os = "windows", target_os = "linux")) && !is_fullscreen_mode,
                |this| this.child(ui::titlebar::render_root(self, viewport_w, cx)),
            )
            .bg(bg)
            .text_color(ui::theme::text())
            .child(main_stage)
            .when(cfg!(target_os = "linux"), |this| {
                this.children(ui::titlebar::resize_handles())
            })
            .when_some(crate::experience3::toast_message(), |this, message| {
                let toast_bottom = if is_fullscreen_mode && self.fullscreen_controls_visible {
                    118.0 + theme::space::LG
                } else if is_fullscreen_mode {
                    theme::space::XL
                } else {
                    theme::PLAYER_H + theme::space::LG
                };
                this.child(
                    gpui::deferred(
                        div()
                            .absolute()
                            .left(px(toast_left))
                            .right(px(theme::space::XL))
                            .bottom(px(toast_bottom))
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .max_w(px(560.0))
                                    .px(px(theme::space::LG))
                                    .py(px(theme::space::SM))
                                    .rounded(px(theme::radius::PILL))
                                    .bg(theme::surface_elevated())
                                    .border_1()
                                    .border_color(theme::border())
                                    .shadow_lg()
                                    .text_size(theme::Text::Small.size())
                                    .text_color(theme::text())
                                    .child(message),
                            ),
                    )
                    .with_priority(10),
                )
            })
            .when(self.track_menu.is_some(), |this| {
                this.child(crate::views::track_menu(self, cx))
            })
            .when(
                self.login_modal_open && self.settings.cookie.trim().is_empty(),
                |this| this.child(crate::views::login_modal(self, cx)),
            )
            .when(
                matches!(self.update_state, UpdateState::Available(_)),
                |this| this.child(views::settings::update_dialog(self, cx)),
            )
            .when(self.migu_login_modal_open, |this| {
                this.child(crate::views::migu_login_modal(self, window, cx))
            })
            .when(self.provider_menu_open && !is_fullscreen_mode, |this| {
                this.child(ui::sidebar::provider_popover(self, cx))
            })
            .when(self.immersive_menu_open && is_fullscreen_mode, |this| {
                this.child(views::lyrics::immersive_settings_popover(self, cx))
            })
            .when(
                self.queue_menu.is_some()
                    || self.track_menu.is_some()
                    || (self.immersive_menu_open && is_fullscreen_mode),
                |this| {
                    // 透明遮罩：点任何地方都关掉右键菜单或沉浸设置浮层；
                    // 菜单本身层级更高（priority 2 > 1），点菜单不会走到这里。
                    this.child(
                        gpui::deferred(
                            div()
                                .id("menu-scrim")
                                .absolute()
                                .top(px(0.0))
                                .left(px(0.0))
                                .size_full()
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|root, _event, _window, cx| {
                                        if root.queue_menu.is_some()
                                            || root.track_menu.is_some()
                                            || root.immersive_menu_open
                                        {
                                            root.queue_menu = None;
                                            root.track_menu = None;
                                            root.immersive_menu_open = false;
                                            cx.notify();
                                        }
                                    }),
                                ),
                        )
                        .with_priority(1),
                    )
                },
            );
        if std::env::var("SODAM_FRAME_LOG").is_ok() {
            let elapsed = frame_started.elapsed().as_millis();
            if elapsed > 16 {
                let rows = match self.nav {
                    Nav::Search => self.results.len(),
                    Nav::Liked => self.liked.len(),
                    Nav::Library => self.playlists.len(),
                    Nav::LocalMusic => sodam_core::local_library::tracks().len(),
                    Nav::LocalPlaylists => sodam_core::local_playlists::load().len(),
                    Nav::Recent => self.recent.len(),
                    Nav::Downloads => self.downloads.len(),
                    _ => 0,
                };
                eprintln!("[frame] {elapsed}ms nav={:?} rows={rows}", self.nav);
            }
        }
        element
    }
}
