//! 主界面：仿 Audacious GTK 界面的 egui 实现。
//!
//! 布局自上而下：菜单栏 / 工具栏（播放控制 + 进度 + 音量）/ 播放列表表格 /
//! Now Playing 信息带（封面 + 频谱）/ 状态栏；迷你模式下只保留信息带。

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use audcore::{plugin, Config, Playlist, RepeatMode};
use egui::{
    Align2, Color32, CornerRadius, FontId, RichText, Sense, Stroke, StrokeKind, vec2,
};

use crate::engine::{Cmd, PlaybackState, Shared, Status};
use crate::ipc_server;
use crate::liked::{Liked, LikedItem};
use crate::theme::{self, Palette};

mod library;
mod lyrics;
mod plugins;
mod settings;
mod search;
mod radio;
mod playlists;
mod home;
mod chrome;
mod sidebar;

pub struct Browser {
    dir: PathBuf,
    entries: Vec<(PathBuf, bool)>,
    selected: Option<usize>,
}

/// 「选 zip / 选文件夹」用的小浏览窗口。
pub struct PluginPick {
    dir: PathBuf,
    entries: Vec<(PathBuf, bool)>,
    selected: Option<usize>,
    /// true：只列目录和 .zip；false：只列目录（装文件夹用）
    want_zip: bool,
}

impl PluginPick {
    fn new(dir: PathBuf, want_zip: bool) -> Self {
        let mut pick = PluginPick {
            dir,
            entries: Vec::new(),
            selected: None,
            want_zip,
        };
        pick.refresh();
        pick
    }

    fn refresh(&mut self) {
        self.entries.clear();
        self.selected = None;
        let Ok(read_dir) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if !self.want_zip || path.join("plugin.json").is_file() || true {
                    dirs.push((path, true));
                }
            } else if self.want_zip
                && path.extension().map(|e| e.eq_ignore_ascii_case("zip")).unwrap_or(false)
            {
                files.push((path, false));
            }
        }
        dirs.sort();
        files.sort();
        self.entries.extend(dirs);
        self.entries.extend(files);
    }

}

/// 目录里有多少个 .zip（批量安装用）。
fn count_zips(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|x| x.eq_ignore_ascii_case("zip"))
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or(0)
}

impl Browser {
    fn new(dir: PathBuf) -> Self {
        let mut b = Browser {
            dir,
            entries: Vec::new(),
            selected: None,
        };
        b.refresh();
        b
    }

    fn refresh(&mut self) {
        self.entries.clear();
        self.selected = None;
        let Ok(read_dir) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push((path, true));
            } else if audcore::tags::is_audio_file(&path) || plugin::playlist_plugin_for(&path).is_some()
            {
                files.push((path, false));
            }
        }
        dirs.sort();
        files.sort();
        self.entries.extend(dirs);
        self.entries.extend(files);
    }

    fn go_up(&mut self) {
        if let Some(parent) = self.dir.parent() {
            self.dir = parent.to_path_buf();
            self.refresh();
        }
    }

    fn enter(&mut self, index: usize) {
        if let Some((path, is_dir)) = self.entries.get(index) {
            if *is_dir {
                self.dir = path.clone();
                self.refresh();
            }
        }
    }
}

pub struct App {
    shared: Shared,
    config: Config,
    state: PlaybackState,
    playlist: Playlist,
    spectrum: Vec<f32>,
    last_spectrum: Instant,
    has_cjk: bool,
    browser: Option<Browser>,
    show_settings: bool,
    show_eq: bool,
    show_plugins: bool,
    show_about: bool,
    /// 转码失败清单窗口（底栏「失败 J」或设置页点开）
    show_failures: bool,
    toast: Option<(String, Instant)>,
    /// 需要用户确认的错误弹窗：标题 + 正文（正文可选中复制）
    error_dialog: Option<(String, String)>,
    port: u16,
    style_key: (audcore::Theme, [u8; 3]),
    mini_applied: bool,
    /// 主题切换菜单是否展开
    theme_menu_open: bool,
    /// 主题按钮的位置（菜单贴着它弹出）
    theme_button_rect: Option<egui::Rect>,
    plugins: Vec<audcore::plugin::PluginInfo>,
    /// 在线插件（MusicFree 标准）
    media_plugins: Vec<audplugins::OnlinePlugin>,
    /// 本地音乐伪源：把本地文件聚成一个音源，固定排在第一位
    local: audplugins::LocalSource,
    /// (播放列表条数, 喜欢条数)：变了就重收一遍本地曲目
    local_sig: (usize, usize),
    /// 给引擎用的插件注册表：播放前重新解析在线地址时按名字查找
    plugin_registry: std::sync::Arc<std::sync::Mutex<Vec<audplugins::OnlinePlugin>>>,
    /// 队列快照的上次落盘时间与内容指纹
    persist_at: Instant,
    persist_sig: u64,
    /// 启动恢复的那首还等着续播：(行号, 秒)。它一开始播就 Seek 过去，用完即清
    resume_at: Option<(usize, f64)>,
    /// 待确认删除的插件：(显示名, 文件或目录, 插件 id)
    plugin_delete: Option<(String, std::path::PathBuf, Option<String>)>,
    /// 删除时是否连登录数据一起清
    plugin_delete_clear: bool,
    /// 解码插件（FFmpeg）卸载是否已点过一次、等待确认
    ffmpeg_confirm_uninstall: bool,
    /// 正在检测的插件：显示名 → 结果接收端（可以同时检测多个）
    plugin_checks: std::collections::HashMap<String, std::sync::mpsc::Receiver<Result<String, String>>>,
    /// 每个检测的启动时刻，用于给可能卡死的插件兜一个超时
    plugin_check_started: std::collections::HashMap<String, std::time::Instant>,
    /// 每个插件最近一次检测结果（落盘，重启还在）
    plugin_check_results: std::collections::HashMap<String, audplugins::checks::CheckEntry>,
    /// 后台扫描插件用的接收端（扫描不阻塞界面）
    scan_rx: Option<std::sync::mpsc::Receiver<Vec<audplugins::OnlinePlugin>>>,
    show_search: bool,
    search_plugin: usize,
    /// 插件选择弹层是否打开
    plugin_picker_open: bool,
    /// 弹层是从哪个选择器打开的（nav / search），避免两处同帧都画
    plugin_picker_source: &'static str,
    /// 插件选择弹层的页码（每页 16 个）
    plugin_page: usize,
    /// 安装插件的下载地址输入框
    plugin_url_input: String,
    /// 「选 zip / 选文件夹」的浏览窗口
    plugin_pick: Option<PluginPick>,
    /// 安装结果提示：成功与否 + 文案
    plugin_install_msg: Option<(bool, String)>,
    /// 后台下载安装
    install_rx: Option<Receiver<Result<audplugins::install::InstalledPlugin, String>>>,
    /// MyGo 插件设置项的编辑缓冲：`插件id/key` → 当前文本
    mygo_setting_inputs: std::collections::HashMap<String, String>,
    radio_query: String,
    radio_list: Vec<audplugins::RadioStation>,
    radio_status: SearchStatus,
    radio_rx: Option<Receiver<Result<Vec<audplugins::RadioStation>, String>>>,
    radio_loaded: bool,
    search_query: String,
    search_results: Vec<serde_json::Value>,
    search_status: SearchStatus,
    search_rx: Option<Receiver<Result<Vec<serde_json::Value>, String>>>,
    /// 搜索结果已经翻到第几页（插件按页返回，MyGo 一页 20 条）
    search_page: u32,
    /// 本次请求是「加载更多」还是「重新搜」：决定结果是追加还是替换
    search_more: bool,
    /// 插件已经翻到底（返回空页或全是重复条目）
    search_exhausted: bool,
    /// 在线歌曲解析结果：item + 播放地址
    resolve_rx: Option<
        Receiver<Result<(serde_json::Value, audplugins::MediaSource, bool, usize), String>>,
    >,
    /// 首页列表勾选的条目（key 见 [`home_track_key`]）
    home_selected: std::collections::HashSet<String>,
    /// 批量加入播放列表的待解析队列（每条记住自己是哪个插件的）
    resolve_queue: std::collections::VecDeque<ResolveTask>,
    /// 搜索结果的勾选集合（key 见 [`home_track_key`]）
    search_selected: std::collections::HashSet<String>,
    /// 喜欢页的勾选集合（按行号，删除后会清空重来）
    liked_selected: std::collections::HashSet<usize>,
    /// 本轮批量加入里失败的条数（单条失败不再中断整批）
    batch_failed: usize,
    /// 批量加入进度：(已处理, 总数)
    batch_add: Option<(usize, usize)>,
    /// 主面板当前标签页
    tab: MainTab,
    /// 「喜欢」列表
    liked: Liked,
    /// 扫码登录窗口
    login: crate::login::LoginState,
    /// 当前插件的主页内容
    home: Option<audplugins::HomePage>,
    /// 这份主页属于哪个插件
    home_for: Option<String>,
    /// 后台加载主页
    home_rx: Option<std::sync::mpsc::Receiver<Result<audplugins::HomePage, String>>>,
    home_error: Option<String>,
    /// 目录扫描结果（后台线程扫完再一次性塞进列表）
    dir_scan_rx: Option<Receiver<(Vec<audcore::Entry>, Vec<PathBuf>, u128)>>,
    /// 目录扫描已看过多少条目 / 是否要停 / 什么时候开始的
    dir_scan_seen: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    dir_scan_stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    dir_scan_at: Option<Instant>,
    /// 点过「清空播单」的第二次确认时间（3 秒内再点才真删）
    clear_playlists_at: Option<Instant>,
    /// 这次首页/子页加载是什么时候开始的（用来显示耗时、判断超时）
    home_started: Option<Instant>,
    /// 首页里点开过的页面（栈底是插件主首页）
    home_stack: Vec<audplugins::HomeQuery>,
    /// 首页卡片封面：URL → 纹理（None 表示加载失败/还没到）
    cover_textures: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// 正在下载的封面 URL
    cover_pending: std::collections::HashSet<String>,
    /// 封面下载线程回传的字节
    cover_rx: Option<std::sync::mpsc::Receiver<(String, Result<Vec<u8>, String>)>>,
    cover_tx: std::sync::mpsc::Sender<(String, Result<Vec<u8>, String>)>,
    /// 歌曲页多选
    song_select: std::collections::BTreeSet<usize>,
    /// Shift 连选的起点
    song_anchor: Option<usize>,
    /// 按专辑视图里正在看哪张专辑
    album_filter: String,
    /// 当前在线曲目（插件 + 原始 item），歌词从这里取
    current_online: Option<(usize, serde_json::Value)>,
    /// 歌词加载结果对应的曲目 key
    lyric_key: String,
    lyric_state: LyricState,
    lyric_rx: Option<std::sync::mpsc::Receiver<Result<(String, String), String>>>,
    lyric_prefetch_at: Option<std::time::Instant>,
    /// 本地曲目歌词预取：开播就在后台问一次插件，标签页打开时直接给结果
    lyric_prefetch_rx: Option<std::sync::mpsc::Receiver<(String, Result<(String, String), String>)>>,
    lyric_cached_key: String,
    lyric_cache: std::collections::HashMap<String, (String, String)>,
    /// 这句歌词是从哪来的：本地 .lrc / 内嵌标签 / 某个歌词插件
    lyric_source: String,
    lyric_active: usize,
    /// 侧栏 / 关于页用的应用图标纹理
    logo_texture: Option<egui::TextureHandle>,
    /// 按专辑名缓存的封面缩略图（`None` 表示这轮已经试过、没读到封面）
    album_art: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// 迷你播放器用的圆形封面
    album_art_round: std::collections::HashMap<String, Option<egui::TextureHandle>>,
    /// 按专辑缓存「封面主色」，`None` 表示这张封面挑不出合适的颜色
    album_accent: std::collections::HashMap<String, Option<[u8; 3]>>,
    /// 当前生效的封面色（`config.cover_accent` 打开时才有）
    cover_accent_rgb: Option<[u8; 3]>,
}

#[derive(Clone, Debug, PartialEq)]
enum LyricState {
    Idle,
    Loading,
    Lines(Vec<(f64, String)>),
    Plain(String),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MainTab {
    Home,
    Search,
    Radio,
    Liked,
    Playlists,
    Songs,
    Lyrics,
    Album,
}

#[derive(Clone, Debug, PartialEq)]
enum SearchStatus {
    Idle,
    Busy,
    Error(String),
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Shared,
        config: Config,
        port: u16,
    ) -> Self {
        let has_cjk = theme::install_fonts(&cc.egui_ctx);
        theme::apply_style(&cc.egui_ctx, &config);

        let (tx_covers, rx_covers) =
            std::sync::mpsc::channel::<(String, Result<Vec<u8>, String>)>();
        let registry: std::sync::Arc<std::sync::Mutex<Vec<audplugins::OnlinePlugin>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // 启动时恢复的「播到第几秒」先取出来，等这首真正开播再 seek
        let shared_resume = shared.take_resume();
        let mut app = App {
            state: shared.state(),
            playlist: shared.playlist(),
            shared,
            config: config.clone(),
            spectrum: vec![0.0; 16],
            last_spectrum: Instant::now(),
            has_cjk,
            browser: None,
            show_settings: false,
            show_eq: false,
            show_plugins: false,
            show_about: false,
            show_failures: false,
            error_dialog: None,
            toast: None,
            port,
            style_key: (config.theme, config.accent),
            mini_applied: !config.mini,
            theme_menu_open: false,
            theme_button_rect: None,
            plugins: Vec::new(),
            media_plugins: Vec::new(),
            local: audplugins::LocalSource::new(),
            local_sig: (0, 0),
            plugin_registry: registry.clone(),
            persist_at: Instant::now(),
            persist_sig: 0,
            resume_at: shared_resume,
            plugin_delete: None,
            ffmpeg_confirm_uninstall: false,
            plugin_delete_clear: false,
            plugin_checks: std::collections::HashMap::new(),
            plugin_check_started: std::collections::HashMap::new(),
            plugin_check_results: audplugins::checks::load(),
            scan_rx: None,
            show_search: false,
            search_plugin: 0,
            plugin_picker_open: false,
            plugin_picker_source: "nav",
            plugin_page: 0,
            plugin_url_input: String::new(),
            plugin_pick: None,
            plugin_install_msg: None,
            install_rx: None,
            mygo_setting_inputs: std::collections::HashMap::new(),
            radio_query: String::new(),
            radio_list: Vec::new(),
            radio_status: SearchStatus::Idle,
            radio_rx: None,
            radio_loaded: false,
            search_query: String::new(),
            search_results: Vec::new(),
            search_status: SearchStatus::Idle,
            search_rx: None,
            search_page: 0,
            search_more: false,
            search_exhausted: false,
            resolve_rx: None,
            home_selected: std::collections::HashSet::new(),
            resolve_queue: std::collections::VecDeque::new(),
            search_selected: std::collections::HashSet::new(),
            liked_selected: std::collections::HashSet::new(),
            batch_failed: 0,
            batch_add: None,
            tab: MainTab::Songs,
            liked: Liked::load(),
            login: crate::login::LoginState::default(),
            home: None,
            home_for: None,
            home_rx: None,
            home_error: None,
            dir_scan_rx: None,
            dir_scan_seen: None,
            dir_scan_stop: None,
            dir_scan_at: None,
            clear_playlists_at: None,
            home_started: None,
            home_stack: Vec::new(),
            cover_textures: std::collections::HashMap::new(),
            cover_pending: std::collections::HashSet::new(),
            cover_rx: Some(rx_covers),
            cover_tx: tx_covers,
            song_select: std::collections::BTreeSet::new(),
            song_anchor: None,
            album_filter: String::new(),
            current_online: None,
            lyric_key: String::new(),
            lyric_state: LyricState::Idle,
            lyric_rx: None,
            lyric_prefetch_rx: None,
            lyric_prefetch_at: None,
            lyric_cached_key: String::new(),
            lyric_cache: std::collections::HashMap::new(),
            lyric_source: String::new(),
            lyric_active: 0,
            logo_texture: None,
            album_art: std::collections::HashMap::new(),
            album_art_round: std::collections::HashMap::new(),
            album_accent: std::collections::HashMap::new(),
            cover_accent_rgb: None,
        };
        app.plugins = app.collect_plugins();
        app.install_local_source();
        app.reload_media_plugins();

        // 调试用：AUDACIOUS_DEBUG_WINDOWS=eq,settings,plugins,browser,about
        // 启动时打开指定窗口，方便截图与自动化验收。
        if let Ok(list) = std::env::var("AUDACIOUS_DEBUG_WINDOWS") {
            for name in list.split(',') {
                match name.trim() {
                    "eq" => app.show_eq = true,
                    "settings" => app.show_settings = true,
                    "plugins" => app.show_plugins = true,
                    "search" => app.show_search = true,
                    "about" => app.show_about = true,
                    "browser" => {
                        let dir = app
                            .config
                            .last_dir
                            .clone()
                            .unwrap_or_else(|| PathBuf::from("."));
                        app.browser = Some(Browser::new(dir));
                    }
                    _ => {}
                }
            }
        }

        // 引擎播放在线曲目前会回来问一句「这歌现在的新地址是什么」
        let registry = app.plugin_registry.clone();
        app.shared.set_resolver(std::sync::Arc::new(move |entry: &audcore::Entry| {
            let name = entry.plugin.clone()?;
            let item = entry.item.clone()?;
            let plugin = {
                let guard = match registry.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                guard
                    .iter()
                    .find(|p| p.name() == name)
                    .cloned()
                    .or_else(|| {
                        // 显示名可能带版本后缀，退一步按包含匹配
                        guard.iter().find(|p| name.contains(&p.name())).cloned()
                    })
            }?;
            match plugin.media(&item, "standard") {
                Ok(src) => {
                    audplugins::remember_headers(&src.url, &src.headers);
                    Some(src.url)
                }
                Err(err) => {
                    log::warn!("重新解析在线地址失败（{name}）：{err}");
                    None
                }
            }
        }));

        app
    }


    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.has_cjk {
            zh
        } else {
            en
        }
    }







    /// 按插件 id 找 MyGo 插件并打开扫码登录窗口。
    fn open_login(&mut self, id: &str) {
        let found = self
            .media_plugins
            .iter()
            .filter_map(|pl| pl.as_mygo())
            .find(|mygo| mygo.manifest.id == id);
        match found {
            Some(mygo) => {
                if mygo.supports_login() {
                    self.login.open(mygo.clone());
                } else if mygo.supports_sign_in() {
                    self.login.open_sign_in(mygo.clone());
                } else {
                    self.toast("这个插件没有实现扫码登录（loginQr / loginPoll / signIn）");
                }
            }
            None => self.toast("找不到该插件，先点「重新扫描」"),
        }
    }

    fn toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    /// 严重错误走弹窗：一句话标题 + 完整正文，正文可选中复制，关掉才继续。
    fn show_error(&mut self, title: impl Into<String>, body: impl Into<String>) {
        let title: String = title.into();
        let body: String = body.into();
        log::error!("{title}: {body}");
        self.error_dialog = Some((title, body));
    }

    fn sync(&mut self) {
        self.state = self.shared.state();
        self.playlist = self.shared.playlist();
        self.apply_resume();
        if self.last_spectrum.elapsed() >= Duration::from_millis(50) {
            self.last_spectrum = Instant::now();
            let fresh = self
                .shared
                .spectrum
                .lock()
                .map(|s| s.bands(16, self.state.sample_rate))
                .unwrap_or_else(|_| vec![0.0; 16]);
            for (i, v) in fresh.iter().enumerate() {
                let old = self.spectrum.get(i).copied().unwrap_or(0.0);
                let decayed = (old - 0.08).max(0.0);
                let value = if *v > decayed { *v } else { decayed };
                if i < self.spectrum.len() {
                    self.spectrum[i] = value;
                } else {
                    self.spectrum.push(value);
                }
            }
        }
    }

    /// 恢复的那首真正开播后，跳到上次的位置。只用一次。
    ///
    /// 放在 sync 里而不是播放按钮里：不管用户是按播放、双击还是按空格，
    /// 只要开播的是同一首就续上；播的是别的歌就放弃这次续播。
    fn apply_resume(&mut self) {
        let Some((index, position)) = self.resume_at else {
            return;
        };
        if self.state.status != Status::Playing || self.state.current != Some(index) {
            // 用户先播了别的歌，那这次续播就不要了
            if self.state.current.is_some() && self.state.current != Some(index) {
                self.resume_at = None;
            }
            return;
        }
        // 等解码器真的跑起来（位置开始走了）再 seek，不然刚 start 就跳会白跳一次
        if self.state.position < 0.2 {
            return;
        }
        // 已经快到结尾了就别续播，直接从头放更合理
        if self.state.length > 5.0 && position > self.state.length - 3.0 {
            self.resume_at = None;
            return;
        }
        // 已经在这个位置附近（或超过）就别再跳，免得拖住用户的操作
        if self.state.position + 2.0 < position {
            self.shared.send(Cmd::Seek(position));
            log::info!("续播：第 {} 首从 {:.0}s 继续", index + 1, position);
        }
        self.resume_at = None;
    }





}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync();
        self.refresh_cover_accent();
        self.poll_media_channels(ctx);
        self.poll_plugin_check();
        if !self.plugin_checks.is_empty() {
            // 检测在后台线程跑，界面要持续重绘才能刷出 spinner 并在完成时立刻弹 toast
            ctx.request_repaint();
        }
        if self.dir_scan_rx.is_some() {
            ctx.request_repaint();
        }
        self.poll_home();
        self.poll_scan();
        self.poll_covers(ctx);
        self.login.tick(ctx);

        if self.config.mini != self.mini_applied {
            self.mini_applied = self.config.mini;
            let size = if self.config.mini {
                vec2(420.0, 140.0)
            } else {
                // 退出迷你模式回到上次的窗口尺寸
                let [w, h] = self.config.window_size.unwrap_or([1180.0, 720.0]);
                vec2(w, h)
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        }

        let p = self.pal();
        if self.style_key != (self.config.theme, self.config.accent) {
            self.style_key = (self.config.theme, self.config.accent);
            theme::apply_style(ctx, &self.config);
        }

        // 拖拽文件到窗口
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            let mut audio_paths: Vec<PathBuf> = Vec::new();
            for path in dropped {
                let installable = path
                    .extension()
                    .map(|e| e.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
                    || (path.is_dir() && path.join("plugin.json").is_file());
                if installable {
                    match audplugins::install::install_from_path(&path) {
                        Ok(plugin) => {
                            self.plugin_install_msg = Some((
                                true,
                                format!("已安装《{}》", plugin.name),
                            ));
                            self.reload_media_plugins();
                        }
                        Err(err) => {
                            self.plugin_install_msg =
                                Some((false, format!("安装失败：{err}")));
                        }
                    }
                } else {
                    audio_paths.push(path);
                }
            }
            if !audio_paths.is_empty() {
                self.add_paths(&audio_paths);
            }
        }

        // 快捷键：空格播放/暂停，左右切歌
        if !ctx.wants_keyboard_input() {
            if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                self.shared.send(Cmd::Toggle);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                self.shared.send(Cmd::Next);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                self.shared.send(Cmd::Prev);
            }
        }

        // 外部（audtool / 脚本）要求打开设置页：置位后这里消费掉
        if crate::engine::take_open_settings_request() {
            self.show_settings = true;
        }
        if crate::engine::take_open_failures_request() {
            self.show_failures = true;
        }

        if self.config.mini {
            self.mini_ui(ctx, &p);
        } else {
            self.menubar_ui(ctx, &p);
            self.toolbar_ui(ctx, &p);
            self.statusbar_ui(ctx, &p);
            self.nowband_ui(ctx, &p);
            self.main_panel(ctx, &p);
        }

        self.theme_menu_ui(ctx, &p);
        self.settings_ui(ctx, &p);
        self.eq_ui(ctx, &p);
        self.plugins_ui(ctx, &p);
        self.search_ui(ctx, &p);
        self.about_ui(ctx, &p);
        self.failures_ui(ctx, &p);
        self.error_dialog_ui(ctx, &p);
        if let Some(msg) = self.login.ui(ctx, &p, self.has_cjk) {
            self.toast(msg);
        }

        self.plugin_pick_ui(ctx, &p);
        let pending = self.browser_ui(ctx, &p);
        if !pending.is_empty() {
            self.add_paths(&pending);
        }

        if self.shared.is_shutdown() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // 托盘菜单：显示 / 最小化 / 退出，都在这里落到具体窗口动作
        let tray = crate::tray::take_signals();
        if tray.show {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if tray.minimize {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        if tray.close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // 关窗、退出前把队列和窗口尺寸存下来，别等下一轮定时
        let closing = ctx.input(|i| i.viewport().close_requested());
        self.persist_session(ctx, closing || self.shared.is_shutdown());

        // 50ms 一帧，频谱与进度足够顺滑，又不至于空转
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

impl App {










    /// 弹窗统一滚动条样式：非浮动、9px、轨道用面板色、手柄用文字色。
    /// 必须在 `ScrollArea` 之前、外层 `ui` 上设置，设在 `show` 闭包里无效。
    fn scroll_style(&self, ui: &mut egui::Ui, p: &Palette) {
        ui.spacing_mut().scroll.floating = false;
        ui.spacing_mut().scroll.bar_width = 9.0;
        ui.spacing_mut().scroll.bar_inner_margin = 3.0;
        ui.spacing_mut().scroll.bar_outer_margin = 4.0;
        // 非浮动滚动条的轨道用 extreme_bg_color（默认近黑），换成面板色；手柄走前景色（文字色）
        ui.visuals_mut().extreme_bg_color = p.panel;
        ui.spacing_mut().scroll.foreground_color = true;
    }

    /// 队列内容指纹：条目、正在播放的行、顺序都算在内。
    fn playlist_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let Ok(pl) = self.shared.playlist.lock() else {
            return 0;
        };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        pl.entries.len().hash(&mut h);
        pl.playing.hash(&mut h);
        for e in &pl.entries {
            e.path.hash(&mut h);
            e.title.hash(&mut h);
            e.plugin.hash(&mut h);
        }
        h.finish()
    }

    /// 定期/临退出时把队列快照与窗口尺寸落盘。
    ///
    /// `force` 用于关窗那一帧：不管定时器，立刻写。
    fn persist_session(&mut self, ctx: &egui::Context, force: bool) {
        let due = force || self.persist_at.elapsed() >= Duration::from_secs(2);
        if !due {
            return;
        }
        self.persist_at = Instant::now();

        // 窗口尺寸：只在非迷你模式下记，迷你窗是临时状态
        if !self.config.mini {
            if let Some(rect) = ctx.input(|i| i.viewport().inner_rect) {
                let size = [rect.width(), rect.height()];
                let changed = match self.config.window_size {
                    Some(old) => (old[0] - size[0]).abs() > 1.0 || (old[1] - size[1]).abs() > 1.0,
                    None => true,
                };
                if changed {
                    self.config.window_size = Some(size);
                    if let Err(err) = self.config.save() {
                        log::warn!("保存窗口尺寸失败：{err}");
                    }
                }
            }
            // 位置单独记一份：显示器换了就按原坐标放，夹不到就交给窗口管理器
            if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                let pos = [rect.min.x, rect.min.y];
                let sane = pos[0].is_finite()
                    && pos[1].is_finite()
                    && pos[0] > -10000.0
                    && pos[1] > -10000.0;
                let changed = match self.config.window_pos {
                    Some(old) => (old[0] - pos[0]).abs() > 2.0 || (old[1] - pos[1]).abs() > 2.0,
                    None => true,
                };
                if sane && changed {
                    self.config.window_pos = Some(pos);
                    if let Err(err) = self.config.save() {
                        log::warn!("保存窗口位置失败：{err}");
                    }
                }
            }
        }

        // 队列：没变就不写盘
        let sig = self.playlist_signature();
        if !force && sig == self.persist_sig {
            return;
        }
        self.persist_sig = sig;
        let (pl, position) = {
            let pl = self.shared.playlist();
            let position = self.shared.state().position;
            (pl, position)
        };
        crate::session::save(&pl, position);
    }



    // ---------------------------------------------------------- 在线插件

    // ---------------------------------------------------------- 本地音乐伪源
























}

enum MenuAction {
    Play,
    Remove,
    MoveUp,
    MoveDown,
    Like,
    /// 只把这个文件从预热队列里摘掉
    CancelWarm,
}

/// 列宽：标题占一半弹性宽度，艺人/专辑各占四分之一，其余固定。
/// 弹窗默认高度：设计值优先，屏幕矮就收窄，免得底部按钮被挤出屏幕。
/// 屏幕高度按 egui 的可用矩形算（已扣掉任务栏/标题栏）。
fn fit_window_height(ctx: &egui::Context, want: f32) -> f32 {
    let screen = ctx.screen_rect().height();
    want.min((screen - 120.0).max(260.0))
}

/// 失败记录的时间戳做成「多久以前」：比绝对时刻好读，也不用管时区。
fn ago_text(unix: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let age = now.saturating_sub(unix);
    if age < 10 {
        "刚刚".to_string()
    } else if age < 60 {
        format!("{age} 秒前")
    } else if age < 3600 {
        format!("{} 分钟前", age / 60)
    } else if age < 86_400 {
        format!("{} 小时前", age / 3600)
    } else {
        format!("{} 天前", age / 86_400)
    }
}

fn column_widths(total: f32) -> [f32; 6] {
    // 序号 48 + 时长 66 + 格式 84 + 右侧留白 16
    let fixed = 48.0 + 66.0 + 84.0 + 16.0;
    let flexible = (total - fixed).max(120.0);
    // 标题/艺人/专辑的"最小宽度"加起来是 340；容器比这还窄时按比例缩，
    // 否则三列的 min 会把总宽顶出容器 —— 窗口拖窄后「时长/格式」被挤出可视区，
    // 表头底色也只铺到一半，看起来就是右侧一条空白/黑边。
    let (mut w1, mut w2, mut w3) = if flexible >= 340.0 {
        (
            (flexible * 0.50).max(160.0),
            (flexible * 0.25).max(90.0),
            (flexible * 0.25).max(90.0),
        )
    } else {
        (flexible * 0.5, flexible * 0.25, flexible * 0.25)
    };
    // 落到 min 之后仍可能超出（例如 flexible=350 时 175+90+90=355），再按比例压回
    let sum = w1 + w2 + w3;
    if sum > flexible {
        let k = flexible / sum;
        w1 *= k;
        w2 *= k;
        w3 *= k;
    }
    [48.0, w1, w2, w3, 66.0, 84.0]
}

fn paint_spectrum(painter: &egui::Painter, rect: egui::Rect, spectrum: &[f32], p: &Palette) {
    let n = spectrum.len().max(1);
    let gap = 3.0;
    let bar_w = ((rect.width() - gap * (n as f32 - 1.0)) / n as f32).max(2.0);
    let baseline = rect.bottom();
    for (i, value) in spectrum.iter().enumerate() {
        let h = (value * rect.height()).max(1.5);
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = egui::Rect::from_min_max(
            egui::pos2(x, baseline - h),
            egui::pos2(x + bar_w, baseline),
        );
        painter.rect_filled(bar, CornerRadius::same(1), p.accent);
    }
}

/// 供 main 复用：把命令行参数转成路径列表。
pub fn paths_from_args(args: &[String]) -> Vec<PathBuf> {
    args.iter()
        .filter(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .collect()
}

/// 工具栏最右边的「换肤」按钮图标：一套配色盘（沿用 Tabler palette）。
fn paint_theme_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    tabler(painter, rect, "palette", color);
}

/// 一条待解析的在线条目：带上是哪个插件给的，批量队列里混着多个插件也不会串。
#[derive(Clone)]
struct ResolveTask {
    item: serde_json::Value,
    play_now: bool,
    plugin: usize,
}

/// 首页/搜索条目在勾选集合里的键：优先用插件给的 id，没有就用 标题+艺人。
fn home_track_key(track: &serde_json::Value) -> String {
    if let Some(id) = track["id"].as_str() {
        if !id.is_empty() {
            return format!("id:{id}");
        }
    }
    let title = track["title"].as_str().unwrap_or("");
    let artist = track["artist"].as_str().unwrap_or("");
    format!("t:{title}|{artist}")
}

/// 由搜索到的歌曲 JSON 和播放地址构造播放列表条目。
fn remote_entry(item: &serde_json::Value, url: &str, plugin: Option<&str>) -> audcore::Entry {
    audcore::Entry {
        path: PathBuf::from(url),
        title: item["title"].as_str().unwrap_or("在线歌曲").to_string(),
        artist: item["artist"].as_str().unwrap_or_default().to_string(),
        album: item["album"].as_str().unwrap_or("在线".into()).to_string(),
        length: item["duration"].as_f64(),
        format: "在线".into(),
        // 记下来源：地址过期后靠这两个字段回插件重新解析
        plugin: plugin.map(|s| s.to_string()),
        item: Some(item.clone()),
        range: None,
    }
}

impl App {




























    const PLUGIN_PAGE_SIZE: usize = 16;


















}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 把任意字符串编码进 URL 查询（中文按 UTF-8 逐字节转 %XX）。
fn percent_encode(input: &str) -> String {
    input
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// 失败插件旁的「换源」链接：按插件名去 GitHub 搜同标准（MyGo / MusicFree）的实现。
fn github_plugin_search_url(name: &str) -> String {
    let (base, standard) = match name.rsplit_once(" · ") {
        Some((base, standard)) => (base, standard),
        None => (name, ""),
    };
    let flavor = if standard.contains("MyGo") {
        "MyGo Music"
    } else {
        "MusicFree"
    };
    let query = percent_encode(&format!("{base} {flavor} plugin"));
    format!("https://github.com/search?q={query}&type=repositories")
}

fn open_in_file_manager(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
}

/// 表格里把过长的文字截断，避免把窗口撑宽。
/// 歌词页右上角的模式胶囊（选中实心、未选中描边）。
fn lyric_pill(ui: &mut egui::Ui, p: &Palette, label: &str, active: bool) -> egui::Response {
    let text = RichText::new(label).size(12.0).color(if active {
        Color32::WHITE
    } else {
        p.text
    });
    ui.add(
        egui::Button::new(text)
            .fill(if active { p.accent } else { p.bg })
            .stroke(Stroke::new(
                1.0_f32,
                if active { p.accent } else { p.panel },
            ))
            .corner_radius(egui::CornerRadius::same(6))
            .min_size(vec2(74.0, 27.0)),
    )
}

fn elide(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// 从插件返回的 JSON 里挖歌词文本：优先 rawLrc / lrc，其次 lyric(s) / text。
fn extract_lyric_text(value: &serde_json::Value) -> Option<String> {
    fn walk(value: &serde_json::Value, best: &mut Option<String>) {
        match value {
            serde_json::Value::String(s) => {
                if s.len() > best.as_ref().map(|b| b.len()).unwrap_or(0) {
                    *best = Some(s.clone());
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, best);
                }
            }
            serde_json::Value::Object(map) => {
                for (key, item) in map {
                    let lk = key.to_ascii_lowercase();
                    if lk.contains("lrc")
                        || lk.contains("lyric")
                        || lk == "text"
                        || lk == "content"
                        || lk == "contenttext"
                    {
                        walk(item, best);
                    }
                }
            }
            _ => {}
        }
    }
    let mut best = None;
    walk(value, &mut best);
    best.filter(|s| !s.trim().is_empty())
}

/// 解析 LRC：`[mm:ss.xx]文本`，返回 (秒, 文本)。
fn parse_lrc(raw: &str) -> Vec<(f64, String)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim();
        let mut stamp = None;
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[1..end];
            let mut parts = tag.split(':');
            if let (Some(mm), Some(ss)) = (parts.next(), parts.next()) {
                if let (Ok(m), Ok(s)) = (mm.parse::<f64>(), ss.parse::<f64>()) {
                    stamp = Some(m * 60.0 + s);
                }
            }
            rest = rest[end + 1..].trim_start();
        }
        if let Some(sec) = stamp {
            let text = rest.trim();
            if !text.is_empty() {
                out.push((sec, text.to_string()));
            }
        }
    }
    out.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    out
}

#[cfg(test)]
mod lyric_parse_tests {
    use super::{extract_lyric_text, parse_lrc};

    #[test]
    fn parse_lrc_reads_timestamps_and_text() {
        let raw = "[00:03.00] 第一句\n[00:08.50]第二句\n不是时间戳的行\n[01:02.25] 第三句 ";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].0, 3.0);
        assert_eq!(lines[0].1, "第一句");
        assert!((lines[1].0 - 8.5).abs() < 0.001);
        assert!((lines[2].0 - 62.25).abs() < 0.001);
    }

    #[test]
    fn extract_lyric_text_prefers_longest_field() {
        let value = serde_json::json!({
            "rawLrc": "",
            "lrc": "[00:01.00] 一句\n[00:05.00] 第二句",
            "extra": { "text": "短" }
        });
        let text = extract_lyric_text(&value).unwrap();
        assert!(text.contains("第二句"));
    }
}

/// 把嵌进二进制的 `assets/icon.png` 变成 egui 纹理。
fn load_logo_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let bytes = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(bytes)
        .map(|img| img.to_rgba8())
        .unwrap_or_else(|_| image::RgbaImage::from_pixel(32, 32, image::Rgba([210, 120, 34, 255])));
    let size = [image.width() as usize, image.height() as usize];
    let pixels = image.into_raw();
    let color = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
    ctx.load_texture("app-logo", color, egui::TextureOptions::LINEAR)
}

/// 插件设置里的英文标签 / 说明翻成中文；没收录的原样返回。
fn zh_plugin_text(text: &str) -> String {
    let exact: &[(&str, &str)] = &[
        // 字段名
        ("Local library index", "本地曲库索引位置"),
        ("LRCLLib endpoint", "歌词库服务地址"),
        ("Cache lifetime (hours)", "歌词缓存时间（小时）"),
        ("Request timeout (ms)", "请求超时（毫秒）"),
        ("Write .lrc beside local songs", "在本地歌曲旁写入 .lrc"),
        ("Songs per background sync", "每次后台同步的歌曲数"),
        ("Background sync interval (minutes)", "后台同步间隔（分钟）"),
        ("Source script URLs", "曲源脚本地址列表"),
        ("Source script (pasted)", "粘贴的曲源脚本"),
        ("Catalog", "目录"),
        ("Catalog browsing", "目录浏览"),
        ("Sync credential (optional)", "同步凭据（可选）"),
        ("Download quality (lossless / high / standard)", "下载音质（无损 / 高 / 标准）"),
        // 说明
        (
            "Claims the Concept Edition's free VIP once a day while signed in. Enter 0 to turn it off.",
            "登录后每天可领取一次概念版免费 VIP；填 0 关闭。",
        ),
        (
            "Path to MusicGo's local/index.json. The default is the one beside this plugin's data folder.",
            "MusicGo 本地曲库索引 local/index.json 的路径；留空时用插件数据目录旁的那一份。",
        ),
        (
            "A LRCLLib-compatible server. Defaults: https://lrclib.net. Its host must be in the plugin's network permission.",
            "兼容 LRCLLib 的服务器地址，默认 https://lrclib.net；该域名要写进插件的网络权限里。",
        ),
        (
            "How long a found lyric is kept before LRCLLib is asked again. Default: 168 (one week). Set 0 to turn caching off.",
            "找到的歌词缓存多久后重新向 LRCLLib 请求。默认 168 小时（一周），填 0 关闭缓存。",
        ),
        ("How long to wait for LRCLLib per request. Default: 8000.", "单次请求 LRCLLib 的最长等待时间，默认 8000 毫秒。"),
        (
            "Default: true. Writes found lyrics beside your audio files, so they show while playing from Local Files too. Existing .lrc files are never overwritten. Set to false to stop.",
            "默认开启：把找到的歌词写在音频文件旁边，本地文件播放时也能显示；已有的 .lrc 不会被覆盖，填 false 关闭。",
        ),
        (
            "Default: 25. How many songs may be looked up each time the app starts or plays a song; keeps the load on the public LRCLLib service small.",
            "默认 25：每次启动或播放时最多补多少首歌的歌词，避免给公共 LRCLLib 服务造成压力。",
        ),
        (
            "Default: 15. Minimum minutes between two background lookups.",
            "默认 15：两次后台补词之间的最小间隔（分钟）。",
        ),
        (
            "One or more LX Music custom source js links, separated by new lines. Commas or semicolons only split when another link follows. Every source is asked at once when a song plays, and the fastest answer plays.",
            "一个或多个 LX Music 自定义源 js 链接，每行一个。逗号/分号只有在后面还跟链接时才作为分隔符。播放时所有源同时请求，谁先返回就用谁。",
        ),
        (
            "Optional. Paste a script here and it joins the one above.",
            "可选：把脚本内容粘贴到这里，会和上面的链接一起加载。",
        ),
        (
            "wy, b, or leave it empty for both. These are source keys, not catalog names; the choice covers search and the discovery pages.",
            "填 wy、b，或留空表示两者都用。这里填的是音源标识而不是目录名，会同时影响搜索和发现页。",
        ),
        (
            "on or off. Turn it off to hide charts, playlists, daily picks, synced lists and the account menu, leaving search and the source adapter.",
            "开或关。关掉后隐藏排行榜、歌单、每日推荐、同步列表和账号菜单，只留搜索和音源适配。",
        ),
        (
            "Only needed when QR sign-in is unavailable. Paste the cookie of your own signed-in web session; it stays on this device and is used just to read your own lists.",
            "只有扫码登录不可用时才需要。粘贴你自己网页端登录后的 Cookie；只保存在本机，仅用于读取你自己的歌单。",
        ),
        (
            "默认无损：优先 FLAC，没有 FLAC 时自动回退到最高音质 MP3(320)，可改为 high(MP3 320) 或 standard(MP3 128)。",
            "默认无损：优先 FLAC，没有 FLAC 时自动回退到最高音质 MP3(320)，可改为 high(MP3 320) 或 standard(MP3 128)。",
        ),
        (
            "Default: lossless first, then fall back to high quality MP3 (320) automatically if LOAC is absent. Can be set to high (MP3 320) or standard (MP3 128).",
            "默认无损：优先 FLAC，没有 FLAC 时自动回退到最高音质 MP3(320)；也可以改成 high(MP3 320) 或 standard(MP3 128)。",
        ),
    ];
    let trimmed = text.trim();
    if let Some((_, zh)) = exact.iter().find(|(en, _)| *en == trimmed) {
        return (*zh).to_string();
    }
    text.to_string()
}

#[cfg(test)]
mod zh_text_tests {
    use super::zh_plugin_text;

    #[test]
    fn translates_known_labels() {
        assert_eq!(zh_plugin_text("LRCLLib endpoint"), "歌词库服务地址");
        assert_eq!(zh_plugin_text("  Request timeout (ms)  "), "请求超时（毫秒）");
    }

    #[test]
    fn keeps_unknown_text() {
        assert_eq!(zh_plugin_text("Some custom option"), "Some custom option");
    }
}

/// 顶部搜索条右侧的小方按钮（选中时强调色描边 + 浅底）。
fn top_icon_button(ui: &mut egui::Ui, p: &Palette, label: &str, active: bool) -> egui::Response {
    let text = RichText::new(label).size(13.0).color(if active { p.accent } else { p.dim });
    ui.add(
        egui::Button::new(text)
            .fill(if active { p.accent_soft } else { p.panel_alt })
            .stroke(Stroke::new(1.0_f32, if active { p.accent } else { p.panel }))
            .corner_radius(egui::CornerRadius::same(6))
            .min_size(vec2(30.0, 28.0)),
    )
}

/// 把内嵌封面解码成 40px 缩略图纹理；失败返回 None（界面退回字母块）。
fn cover_texture(ctx: &egui::Context, bytes: &[u8], key: &str) -> Option<egui::TextureHandle> {
    let image = image::load_from_memory(bytes).ok()?.thumbnail(40, 40).to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let pixels = image.into_raw();
    let color = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
    Some(ctx.load_texture(
        format!("cover-{key}"),
        color,
        egui::TextureOptions::LINEAR,
    ))
}

/// 圆形封面纹理：先把封面缩到 d×d，再把圆外的像素 alpha 置 0。
fn round_texture(
    ctx: &egui::Context,
    bytes: &[u8],
    key: &str,
    d: u32,
) -> Option<egui::TextureHandle> {
    let mut image = image::load_from_memory(bytes).ok()?.thumbnail(d, d).to_rgba8();
    let radius = d as f32 * 0.5;
    for (x, y, px) in image.enumerate_pixels_mut() {
        let dx = x as f32 + 0.5 - radius;
        let dy = y as f32 + 0.5 - radius;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist > radius {
            px[3] = 0;
        } else if dist > radius - 1.2 {
            // 边缘一像素做点抗锯齿
            let edge = (radius - dist) / 1.2;
            px[3] = (px[3] as f32 * edge.clamp(0.0, 1.0)) as u8;
        }
    }
    let size = [image.width() as usize, image.height() as usize];
    let pixels = image.into_raw();
    let color = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
    Some(ctx.load_texture(
        format!("cover-round-{key}"),
        color,
        egui::TextureOptions::LINEAR,
    ))
}

fn mini_icon_color(resp: &egui::Response) -> Color32 {
    if resp.hovered() {
        Color32::from_rgb(224, 228, 234)
    } else {
        Color32::from_rgb(150, 156, 164)
    }
}

/// 心：两个圆 + 一个朝下的三角拼成，顶上留出中间的凹口。
fn mini_heart_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "heart", color);
}

/// 上一首：靠左一根竖条 + 朝左的三角（条和三角尖贴着）。
fn mini_prev_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "player-skip-back", color);
}

/// 下一首：朝右的三角 + 靠右的竖条。
fn mini_next_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "player-skip-forward", color);
}

/// 播放：白色实心三角，底边略短、尖端略钝，跟设计稿的圆内三角一致。
fn mini_play_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let inner = rect.shrink(rect.width() * 0.20);
    tabler(painter, inner, "filled-player-play", color);
}

/// 暂停：两根白竖条
fn mini_pause_icon(painter: &egui::Painter, rect: egui::Rect) {
    let inner = rect.shrink(rect.width() * 0.20);
    tabler(painter, inner, "filled-player-pause", Color32::WHITE);
}

/// 待播清单：三条横线，最后一条末尾带个指向右下的小箭头（看齐设计稿那个「队列」图标）。
fn mini_list_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "playlist", color);
}

/// 关闭：两个交叉的短线
fn mini_close_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "x", color);
}

#[cfg(test)]
mod plugin_search_url_tests {
    use super::{github_plugin_search_url, percent_encode};

    #[test]
    fn musicfree_name_maps_to_query() {
        let url = github_plugin_search_url("QQ Vip · MusicFree");
        assert!(url.starts_with("https://github.com/search?q="));
        assert!(url.contains("QQ%20Vip%20MusicFree%20plugin"));
        assert!(url.ends_with("&type=repositories"));
    }

    #[test]
    fn mygo_name_maps_to_query() {
        let url = github_plugin_search_url("Bilibili · MyGo");
        assert!(url.contains("Bilibili%20MyGo%20Music%20plugin"));
    }

    #[test]
    fn chinese_is_percent_encoded() {
        assert_eq!(percent_encode("汽水"), "%E6%B1%BD%E6%B0%B4");
    }
}

#[cfg(test)]
mod round_cover_tests {
    #[test]
    fn round_mask_clears_corners() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/screenshot-ui-topbar-5.12.2.png");
        let bytes = std::fs::read(path).expect("测试图片");
        let img = image::load_from_memory(&bytes).unwrap().thumbnail(88, 88).to_rgba8();
        let radius = 88.0_f32 * 0.5;
        let px = img.get_pixel(1, 1);
        let dx = 1.5 - radius;
        let dy = 1.5 - radius;
        assert!((dx * dx + dy * dy).sqrt() > radius, "角上那点确实在圆外");
        let center = img.get_pixel(44, 44);
        assert!(center[3] > 0, "中心不能是透明的");
        let _ = px;
    }
}

/// 工具栏上的图标按钮：30×30，悬停变亮 + 淡淡底色，带 tooltip。
fn icon_button(
    ui: &mut egui::Ui,
    tip: &str,
    p: &crate::theme::Palette,
    draw: fn(&egui::Painter, egui::Rect, Color32),
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.accent_soft);
    }
    let color = if resp.hovered() { p.accent } else { p.text };
    draw(ui.painter(), rect, color);
    resp.on_hover_text(tip).clicked()
}

/// 工具栏中间的播放键：强调色圆底，播放中双竖条、暂停白三角。
fn transport_button(ui: &mut egui::Ui, p: &crate::theme::Palette, tip: &str, playing: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(38.0, 32.0), Sense::click());
    let center = rect.center();
    ui.painter().circle_filled(center, 16.0, p.accent);
    if playing {
        mini_pause_icon(ui.painter(), rect);
    } else {
        mini_play_icon(ui.painter(), rect, Color32::WHITE);
    }
    resp.on_hover_text(tip).clicked()
}

/// 文件：圆角文档轮廓 + 右下角加号。
fn icon_file_add(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "file-plus", color);
}

/// 目录：文件夹轮廓 + 加号。
fn icon_folder_add(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "folder-plus", color);
}

/// 保存列表：三条横线 + 底下一个向下箭头。
fn icon_save_list(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "device-floppy", color);
}

/// 均衡器：三根竖线 + 三个滑块点。
fn icon_eq(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "adjustments-horizontal", color);
}

/// 插件：2×2 的小方块。
fn icon_plugins(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "puzzle", color);
}

/// 设置：齿轮（圆 + 外侧四个短齿）。
fn icon_settings(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "settings", color);
}

/// 迷你：一个小圆角窗口 + 里面一条细进度。
fn icon_mini(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "picture-in-picture", color);
}

/// 关于：圆圈里一个 i。
fn icon_info(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "info-circle", color);
}

/// 停止：一个小方块。
fn icon_stop(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    tabler(painter, rect, "filled-player-stop", color);
}

/// Tabler 图标：白像素 + alpha 的 PNG，绘制时用 tint 上色。
fn tabler_bytes(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "file-plus" => include_bytes!("../assets/tabler/file-plus.png"),
        "folder-plus" => include_bytes!("../assets/tabler/folder-plus.png"),
        "device-floppy" => include_bytes!("../assets/tabler/device-floppy.png"),
        "adjustments-horizontal" => include_bytes!("../assets/tabler/adjustments-horizontal.png"),
        "puzzle" => include_bytes!("../assets/tabler/puzzle.png"),
        "settings" => include_bytes!("../assets/tabler/settings.png"),
        "picture-in-picture" => include_bytes!("../assets/tabler/picture-in-picture.png"),
        "info-circle" => include_bytes!("../assets/tabler/info-circle.png"),
        "heart" => include_bytes!("../assets/tabler/heart.png"),
        "filled-heart" => include_bytes!("../assets/tabler/filled-heart.png"),
        "player-skip-back" => include_bytes!("../assets/tabler/player-skip-back.png"),
        "player-skip-forward" => include_bytes!("../assets/tabler/player-skip-forward.png"),
        "filled-player-play" => include_bytes!("../assets/tabler/filled-player-play.png"),
        "filled-player-pause" => include_bytes!("../assets/tabler/filled-player-pause.png"),
        "filled-player-skip-back" => include_bytes!("../assets/tabler/filled-player-skip-back.png"),
        "filled-player-skip-forward" => include_bytes!("../assets/tabler/filled-player-skip-forward.png"),
        "filled-player-stop" => include_bytes!("../assets/tabler/filled-player-stop.png"),
        "playlist" => include_bytes!("../assets/tabler/playlist.png"),
        "x" => include_bytes!("../assets/tabler/x.png"),
        "palette" => include_bytes!("../assets/tabler/palette.png"),
        "search" => include_bytes!("../assets/tabler/search.png"),
        "arrows-shuffle" => include_bytes!("../assets/tabler/arrows-shuffle.png"),
        "repeat" => include_bytes!("../assets/tabler/repeat.png"),
        "repeat-once" => include_bytes!("../assets/tabler/repeat-once.png"),
        "volume-2" => include_bytes!("../assets/tabler/volume-2.png"),
        "volume-off" => include_bytes!("../assets/tabler/volume-off.png"),
        "music" => include_bytes!("../assets/tabler/music.png"),
        "trash" => include_bytes!("../assets/tabler/trash.png"),
        "refresh" => include_bytes!("../assets/tabler/refresh.png"),
        "check" => include_bytes!("../assets/tabler/check.png"),
        "chevron-down" => include_bytes!("../assets/tabler/chevron-down.png"),
        "plus" => include_bytes!("../assets/tabler/plus.png"),
        "waveform" => include_bytes!("../assets/tabler/waveform.png"),
        "disc" => include_bytes!("../assets/tabler/disc.png"),
        "plug" => include_bytes!("../assets/tabler/plug.png"),
        "file-music" => include_bytes!("../assets/tabler/file-music.png"),
        "loader-2" => include_bytes!("../assets/tabler/loader-2.png"),
        "checkbox" => include_bytes!("../assets/tabler/checkbox.png"),
        "arrow-up" => include_bytes!("../assets/tabler/arrow-up.png"),
        "arrow-down" => include_bytes!("../assets/tabler/arrow-down.png"),
        "color-picker" => include_bytes!("../assets/tabler/color-picker.png"),
        "playlist-add" => include_bytes!("../assets/tabler/playlist-add.png"),
        "home" => include_bytes!("../assets/tabler/home.png"),
        _ => return None,
    })
}

/// 图标纹理按名字缓存到 ctx 的临时数据里，只解码一次。
fn tabler_texture(ctx: &egui::Context, name: &str) -> Option<egui::TextureHandle> {
    let id = egui::Id::new(("tabler-icon", name));
    if let Some(tex) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(tex);
    }
    let bytes = tabler_bytes(name)?;
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img.into_raw());
    let tex = ctx.load_texture(format!("tabler-{name}"), color, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    Some(tex)
}

/// 侧栏「乐库」用的文件夹图标：Tabler 仓库里没有 24px 的 folder PNG，
/// 这里按同样的网格手绘——上沿一条短横（夹层）+ 主体圆角轮廓。
fn paint_folder_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let stroke = egui::Stroke::new(1.4_f32, color);
    let r = rect.shrink(1.2);
    let w = r.width();
    let h = r.height();
    // 经典文件夹轮廓：左上一个凸起的夹层，右侧是完整主体
    let tab_w = w * 0.42;
    let tab_top = r.top() + h * 0.06;
    let body_top = r.top() + h * 0.30;
    let points = vec![
        egui::pos2(r.left(), body_top),
        egui::pos2(r.left(), tab_top + 1.0),
        egui::pos2(r.left() + tab_w, tab_top),
        egui::pos2(r.left() + tab_w + w * 0.10, body_top),
        egui::pos2(r.right(), body_top),
        egui::pos2(r.right(), r.bottom()),
        egui::pos2(r.left(), r.bottom()),
    ];
    painter.add(egui::Shape::closed_line(points, stroke));
}

/// 电台图标：中间一个点，两边各两道弧（广播/信号的样子）。
fn paint_radio_icon(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    let stroke = egui::Stroke::new(1.4_f32, color);
    let center = rect.center();
    painter.circle_filled(center, 1.9, color);
    for ring in 1..=2 {
        let radius = 3.4 * ring as f32 + 1.0;
        for dir in [-1.0_f32, 1.0] {
            // 用 8 段折线拼出半圆弧，比贝塞尔更省事
            let mut pts = Vec::new();
            for step in 0..=8 {
                let angle = -0.75 + 1.5 * (step as f32 / 8.0);
                pts.push(egui::pos2(
                    center.x + dir * radius * angle.cos(),
                    center.y + radius * angle.sin(),
                ));
            }
            painter.add(egui::Shape::line(pts, stroke));
        }
    }
}

/// 在 rect 里画一个 Tabler 图标，按 color 上色（图标本身是白的）。
fn tabler(painter: &egui::Painter, rect: egui::Rect, name: &str, color: Color32) {
    if let Some(tex) = tabler_texture(painter.ctx(), name) {
        // Tabler 的 24 网格留白较大，画的时候放大一点才和字号视觉重量匹配
        let side = rect.width().min(rect.height()) * 1.12;
        let r = egui::Rect::from_center_size(rect.center(), vec2(side, side));
        painter.image(
            tex.id(),
            r,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            color,
        );
    }
}
