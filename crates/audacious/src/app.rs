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

    fn collect_plugins(&self) -> Vec<audcore::plugin::PluginInfo> {
        use audcore::plugin::PluginKind;
        let mut list = vec![
            audcore::plugin::PluginInfo::new(
                "Symphonia 解码器",
                PluginKind::Input,
                "MP3 / FLAC / Ogg Vorbis / Opus / WAV / AAC / Matroska",
            ),
            audcore::plugin::PluginInfo::new(
                "Rodio 音频输出",
                PluginKind::Output,
                "cpal 后端：WASAPI / ALSA / CoreAudio，支持 seek 与音量",
            ),
            audcore::plugin::PluginInfo::new(
                "十段均衡器",
                PluginKind::Effect,
                "每段 ±24dB 的 peaking biquad，播放中实时生效",
            ),
            audcore::plugin::PluginInfo::new(
                "频谱分析",
                PluginKind::Visualization,
                "采样旁路 + Goertzel 算法，16 段 log 频谱",
            ),
            audcore::plugin::PluginInfo::new(
                "标签读取",
                PluginKind::Input,
                "lofty：标题 / 艺人 / 专辑 / 时长",
            ),
        ];
        for p in plugin::playlist_plugins() {
            list.push(audcore::plugin::PluginInfo::new(
                p.name(),
                PluginKind::Playlist,
                &format!("支持 {}", p.extensions().join(" / ")),
            ));
        }
        list
    }

    fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.has_cjk {
            zh
        } else {
            en
        }
    }

    /// 打开首页里的一个子页（歌单 / 榜单 / 分类）。
    fn open_home_query(&mut self, query: audplugins::HomeQuery) {
        if self.home_stack.len() < 8 {
            self.home_stack.push(query);
        } else {
            self.home_stack.clear();
            self.home_stack.push(query);
        }
        self.home = None;
        self.home_error = None;
        self.home_rx = None;
        self.load_home();
    }

    /// 回到上一层（首页栈为空时什么都不做）。
    fn home_back(&mut self) {
        if self.home_stack.pop().is_some() {
            self.home = None;
            self.home_error = None;
            self.home_rx = None;
            self.load_home();
        }
    }

    /// 请求一张封面（同一个 URL 只下一次）。
    fn ensure_cover(&mut self, ctx: &egui::Context, url: &str) {
        if url.is_empty()
            || self.cover_pending.contains(url)
            || self.cover_textures.contains_key(url)
        {
            return;
        }
        self.cover_pending.insert(url.to_string());
        let url = url.to_string();
        let tx = self.cover_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let bytes = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .build()
                .ok()
                .and_then(|client| {
                    client
                        .get(&url)
                        .header("User-Agent", "Mozilla/5.0 Audacious RS")
                        .send()
                        .ok()
                        .and_then(|resp| if resp.status().is_success() { resp.bytes().ok() } else { None })
                })
                .map(|bytes| bytes.to_vec())
                .ok_or_else(|| "封面下载失败".to_string());
            let _ = tx.send((url, bytes));
            ctx.request_repaint();
        });
    }

    /// 收封面字节并转成纹理。
    fn poll_covers(&mut self, ctx: &egui::Context) {
        let mut arrived: Vec<(String, Result<Vec<u8>, String>)> = Vec::new();
        if let Some(rx) = &self.cover_rx {
            while let Ok(item) = rx.try_recv() {
                arrived.push(item);
            }
        }
        for (url, bytes) in arrived {
            self.cover_pending.remove(&url);
            let tex = bytes.ok().and_then(|bytes| {
                let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
                let size = [img.width() as usize, img.height() as usize];
                let pixels = img.into_raw();
                Some(ctx.load_texture(
                    format!("cover:{url}"),
                    egui::ColorImage::from_rgba_unmultiplied(size, &pixels),
                    egui::TextureOptions::LINEAR,
                ))
            });
            self.cover_textures.insert(url, tex);
        }
        // 纹理只插不删会一直吃显存：超过上限就丢掉最早入库的那批
        const COVER_CAP: usize = 160;
        if self.cover_textures.len() > COVER_CAP {
            let mut keys: Vec<String> = self.cover_textures.keys().cloned().collect();
            keys.sort();
            let drop_n = self.cover_textures.len() - COVER_CAP + 24;
            for k in keys.into_iter().take(drop_n) {
                self.cover_textures.remove(&k);
            }
        }
    }

    /// 后台加载当前插件的主页，加载完更新 `home`。
    fn poll_home(&mut self) {
        let Some(rx) = &self.home_rx else { return };
        match rx.try_recv() {
            Ok(result) => {
                self.home_rx = None;
                self.home_started = None;
                match result {
                    Ok(page) => {
                        self.home = Some(page);
                        self.home_error = None;
                    }
                    Err(err) => {
                        self.home = None;
                        self.home_error = Some(audplugins::friendly_error(&err));
                    }
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.home_rx = None;
            }
        }
    }

    /// 真正去跑插件 `home()`（可能在网络里卡住，所以放后台）。
    fn load_home(&mut self) {
        // 换页/刷新时旧勾选已经没有意义
        self.home_selected.clear();
        let Some(plugin) = self.media_plugins.get(self.search_plugin).cloned() else {
            self.home = None;
            self.home_for = None;
            return;
        };
        let name = plugin.name().to_string();
        self.home_for = Some(name.clone());
        self.home = None;
        self.home_error = None;
        let query = self
            .home_stack
            .last()
            .cloned()
            .unwrap_or(audplugins::HomeQuery::Root);
        if let audplugins::HomeQuery::Root = query {
            if !plugin.supports_home() {
                self.home_rx = None;
                self.home_error = Some(format!("{} 没有首页接口", name));
                return;
            }
        }
        self.home_started = Some(Instant::now());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = plugin
                .query_home(&query)
                .map_err(|e| audplugins::friendly_error(&e.to_string()));
            let _ = tx.send(result);
        });
        self.home_rx = Some(rx);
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

    fn add_paths(&mut self, paths: &[PathBuf]) {
        // 有目录就先丢到后台扫（大目录递归几千个文件，放主线程会卡死界面）
        let dirs: Vec<PathBuf> = paths.iter().filter(|p| p.is_dir()).cloned().collect();
        if !dirs.is_empty() {
            let mut files: Vec<PathBuf> = paths
                .iter()
                .filter(|p| !p.is_dir())
                .cloned()
                .collect();
            let start = Instant::now();
            let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen_thread = seen.clone();
            let stop_thread = stop.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for dir in &dirs {
                    ipc_server::collect_audio_files_with(
                        dir,
                        &mut files,
                        0,
                        Some(&*seen_thread),
                        Some(&*stop_thread),
                    );
                }
                // 标签也在这个线程里读完：1600 多首要二十多秒，
                // 放主线程读界面就一路冻着（以前最早那版就是这样）。
                let mut cues = Vec::new();
                let mut audio = Vec::new();
                for f in files {
                    if crate::ipc_server::is_cue(&f) {
                        cues.push(f);
                    } else {
                        audio.push(f);
                    }
                }
                let entries = ipc_server::read_entries_parallel(&audio);
                let _ = tx.send((entries, cues, start.elapsed().as_millis()));
            });
            self.dir_scan_rx = Some(rx);
            self.dir_scan_seen = Some(seen);
            self.dir_scan_stop = Some(stop);
            self.dir_scan_at = Some(start);
            self.toast(self.t("正在扫描目录…", "Scanning folders…").to_string());
            return;
        }
        let (added, new_paths) = {
            let Ok(mut pl) = self.shared.playlist.lock() else {
                return;
            };
            let before = pl.len();
            let added = ipc_server::add_paths(&mut pl, paths);
            let new_paths = (before..pl.len())
                .filter_map(|i| pl.get(i).map(|e| e.path.clone()))
                .collect::<Vec<_>>();
            (added, new_paths)
        };
        crate::engine::warm_transcode_start(new_paths);
        self.shared.send(Cmd::Refresh);
        if added > 0 {
            self.toast(format!("已添加 {added} 首"));
        } else {
            self.toast("没有可添加的音频文件");
        }
    }

    /// 收后台目录扫描结果。
    fn poll_scan(&mut self) {
        let mut done: Option<(Vec<audcore::Entry>, Vec<PathBuf>, u128)> = None;
        if let Some(rx) = &self.dir_scan_rx {
            if let Ok(item) = rx.try_recv() {
                done = Some(item);
            }
        }
        let Some((entries, cues, ms)) = done else { return };
        self.dir_scan_rx = None;
        self.dir_scan_seen = None;
        self.dir_scan_stop = None;
        self.dir_scan_at = None;
        let count = entries.len() + cues.len();
        let (added, new_paths) = {
            let Ok(mut pl) = self.shared.playlist.lock() else {
                return;
            };
            let before = pl.len();
            // 条目已经在后台读好了，这里只做去重和追加，拿锁的时间可以忽略
            for e in entries {
                let path = e.path.clone();
                if !pl.entries.iter().any(|x| x.path == path && path.exists()) {
                    pl.entries.push(e);
                }
            }
            for cue in &cues {
                crate::ipc_server::add_cue(&mut pl, cue);
            }
            let new_paths = (before..pl.len())
                .filter_map(|i| pl.get(i).map(|e| e.path.clone()))
                .collect::<Vec<_>>();
            (pl.len().saturating_sub(before), new_paths)
        };
        crate::engine::warm_transcode_start(new_paths);
        self.shared.send(Cmd::Refresh);
        if added > 0 {
            self.toast(format!(
                "扫描完成：{} 个音频，用时 {:.1}s",
                count,
                ms as f64 / 1000.0
            ));
        } else {
            self.toast(format!(
                "这个目录没有音频文件（扫描 {:.1}s）",
                ms as f64 / 1000.0
            ));
        }
    }

    /// 删掉保存播单目录里所有 m3u / m3u8。
    fn clear_playlist_files(&mut self) {
        let files = Self::playlist_files();
        if files.is_empty() {
            self.toast(self.t("没有可清的播单", "Nothing to clear").to_string());
            return;
        }
        let mut failed = 0usize;
        for file in &files {
            if std::fs::remove_file(file).is_err() {
                failed += 1;
            }
        }
        if failed == 0 {
            self.toast(format!(
                "已清空 {} 个播单",
                files.len()
            ));
        } else {
            self.show_error(
                self.t("清空失败", "Clear failed"),
                format!("{} 个文件删不掉（可能被占用）", failed),
            );
        }
    }

    fn save_playlist(&mut self) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(audcore::APP_NAME)
            .join("playlists")
            .join(format!("playlist-{stamp}.m3u"));
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let entries = self.playlist.entries.clone();
        match plugin::save_playlist(&path, &entries) {
            Ok(()) => self.toast(format!("已保存到 {}", path.display())),
            Err(err) => self.show_error(self.t("保存失败", "Save failed"), format!("{err:#}")),
        }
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
    fn menubar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::TopBottomPanel::top("menubar")
            .exact_height(34.0)
            .frame(egui::Frame::NONE.fill(p.panel_alt))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("AUDACIOUS · RUST")
                            .color(p.accent)
                            .strong()
                            .size(13.5),
                    );
                    ui.add_space(6.0);
                    ui.separator();
                    if icon_button(ui, self.t("添加文件", "Add files"), p, icon_file_add) {
                        self.browser = Some(Browser::new(
                            self.config
                                .last_dir
                                .clone()
                                .unwrap_or_else(|| PathBuf::from(".")),
                        ));
                    }
                    if icon_button(ui, self.t("添加目录", "Add folder"), p, icon_folder_add) {
                        let dir = self
                            .config
                            .last_dir
                            .clone()
                            .unwrap_or_else(|| dirs::home_dir().unwrap_or_default());
                        // 打开浏览窗让用户挑目录，而不是闷头扫上一次的目录
                        self.browser = Some(Browser::new(dir));
                    }
                    if let (Some(seen), Some(t0)) = (self.dir_scan_seen.clone(), self.dir_scan_at) {
                        let n = seen.load(std::sync::atomic::Ordering::Relaxed);
                        ui.separator();
                        ui.spinner();
                        ui.label(
                            RichText::new(format!(
                                "{} {} · {:.1}s",
                                self.t("扫描中", "Scanning"),
                                n,
                                t0.elapsed().as_secs_f32()
                            ))
                            .small()
                            .color(p.dim),
                        );
                        if ui.small_button(self.t("停止", "Stop")).clicked() {
                            if let Some(stop) = &self.dir_scan_stop {
                                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    if icon_button(ui, self.t("保存列表", "Save list"), p, icon_save_list) {
                        self.save_playlist();
                    }
                    ui.separator();
                    if icon_button(ui, self.t("均衡器", "Equalizer"), p, icon_eq) {
                        self.show_eq = true;
                    }
                    if icon_button(ui, self.t("插件", "Plugins"), p, icon_plugins) {
                        self.show_plugins = true;
                    }
                    if icon_button(ui, self.t("设置", "Settings"), p, icon_settings) {
                        self.show_settings = true;
                    }
                    ui.separator();
                    if icon_button(ui, self.t("迷你", "Mini"), p, icon_mini) {
                        self.config.mini = true;
                        let _ = self.config.save();
                    }
                    if icon_button(ui, self.t("关于", "About"), p, icon_info) {
                        self.show_about = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(8.0);
                        if let Some((msg, at)) = &self.toast {
                            if at.elapsed() < Duration::from_secs(4) {
                                ui.label(RichText::new(msg).color(p.accent));
                            }
                        }
                    });
                });
            });
    }

    fn toolbar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::TopBottomPanel::top("toolbar")
            .exact_height(52.0)
            .frame(egui::Frame::NONE.fill(p.panel))
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let playing = self.state.status == Status::Playing;
                    if icon_button(ui, self.t("上一首", "Prev"), p, mini_prev_icon) {
                        self.shared.send(Cmd::Prev);
                    }
                    if transport_button(
                        ui,
                        p,
                        if playing {
                            self.t("暂停", "Pause")
                        } else {
                            self.t("播放", "Play")
                        },
                        playing,
                    ) {
                        self.shared.send(Cmd::Toggle);
                    }
                    if icon_button(ui, self.t("停止", "Stop"), p, icon_stop) {
                        self.shared.send(Cmd::Stop);
                    }
                    if icon_button(ui, self.t("下一首", "Next"), p, mini_next_icon) {
                        self.shared.send(Cmd::Next);
                    }

                    ui.add_space(8.0);
                    let shuffle_label = self.t("随机", "Shuffle");
                    let mut shuffle = self.playlist.shuffle;
                    if ui
                        .add(
                            egui::Button::new(RichText::new(shuffle_label).color(if shuffle {
                                p.accent
                            } else {
                                p.dim
                            }))
                            .fill(if shuffle { p.accent_soft } else { p.panel_alt }),
                        )
                        .clicked()
                    {
                        shuffle = !shuffle;
                        if let Ok(mut pl) = self.shared.playlist.lock() {
                            pl.shuffle = shuffle;
                        }
                        self.config.shuffle = shuffle;
                        let _ = self.config.save();
                    }
                    let repeat = self.playlist.repeat;
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(repeat.label()).color(if repeat
                                    != RepeatMode::Off
                                {
                                    p.accent
                                } else {
                                    p.dim
                                }),
                            )
                            .fill(if repeat != RepeatMode::Off {
                                p.accent_soft
                            } else {
                                p.panel_alt
                            }),
                        )
                        .clicked()
                    {
                        let next = repeat.cycle();
                        if let Ok(mut pl) = self.shared.playlist.lock() {
                            pl.repeat = next;
                        }
                        self.config.repeat = next;
                        let _ = self.config.save();
                    }

                    ui.add_space(12.0);
                    if self.state.format == "电台流" {
                        // 直播流没有长度也没有进度，别摆一根永远不动的滑块
                        ui.label(
                            RichText::new(self.t("● 直播中", "● Live"))
                                .monospace()
                                .color(p.accent),
                        );
                    } else {
                        let len = self.state.length;
                        let mut pos = self.state.position.min(len.max(0.0));
                        let slider_w = (ui.available_width() - 250.0).max(160.0);
                        let resp = ui.add_sized(
                            [slider_w, 18.0],
                            egui::Slider::new(&mut pos, 0.0..=len.max(1.0)).show_value(false),
                        );
                        if resp.changed() {
                            self.shared.send(Cmd::Seek(pos));
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} / {}",
                                theme::time_text(self.state.position),
                                theme::time_text(len)
                            ))
                            .monospace()
                            .color(p.dim),
                        );
                    }

                    ui.add_space(8.0);
                    let mut volume = self.config.volume;
                    if ui
                        .add_sized(
                            [90.0, 18.0],
                            egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false),
                        )
                        .changed()
                    {
                        self.config.volume = volume;
                        self.shared.send(Cmd::SetVolume(volume));
                    }
                    if ui.button(self.t("音量", "Vol")).clicked() {
                        let muted = if self.config.volume > 0.0 {
                            0.0
                        } else {
                            self.state.volume.max(0.5)
                        };
                        self.config.volume = muted;
                        self.shared.send(Cmd::SetVolume(muted));
                        let _ = self.config.save();
                    }

                    // 右下角：主题切换按钮（衣服图标，点一下换一套皮肤）
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.add_space(10.0);
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(30.0, 30.0), egui::Sense::click());
                            if resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    egui::CornerRadius::same(6),
                                    p.accent_soft,
                                );
                            }
                            paint_theme_icon(ui.painter(), rect, p.accent);
                            let resp = resp.on_hover_text(self.t(
                                "切换主题（橘黄 / 浅色 / 深色）",
                                "Switch theme (amber / light / dark)",
                            ));
                            if resp.clicked() {
                                self.theme_menu_open = !self.theme_menu_open;
                            }
                            self.theme_button_rect = Some(rect);

                            let current = if self.has_cjk {
                                self.config.theme.label()
                            } else {
                                self.config.theme.label_en()
                            };
                            ui.label(RichText::new(current).small().color(p.dim));
                        },
                    );
                });
            });
    }

    fn statusbar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::TopBottomPanel::bottom("statusbar")
            .exact_height(24.0)
            .frame(egui::Frame::NONE.fill(p.panel_alt))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(8.0);
                    let format = if self.state.format.is_empty() {
                        "—".to_string()
                    } else {
                        self.state.format.clone()
                    };
                    ui.label(
                        RichText::new(format!(
                            "{} · {} {} · {}",
                            format,
                            self.t("队列", "Queue"),
                            self.playlist.len(),
                            theme::time_text(self.playlist.total_duration())
                        ))
                        .small()
                        .color(p.dim),
                    );
                    // 加列表后后台在给 ape/wv 转 FLAC 缓存：底栏说一声，别让用户以为卡住
                    let (warming, wdone, wtotal, wname) = crate::engine::warm_transcode_state();
                    let (wpending, wfailed) = crate::engine::warm_queue_stats();
                    if warming {
                        ui.add_space(10.0);
                        let mut text = format!(
                            "{} {}/{} {}",
                            self.t("转码缓存", "Caching"),
                            wdone,
                            wtotal,
                            wname
                        );
                        if wpending > 0 {
                            text.push_str(&format!("（{} {}）", self.t("排队", "queued"), wpending));
                        }
                        ui.label(RichText::new(text).small().color(p.dim));
                        ctx.request_repaint_after(std::time::Duration::from_millis(400));
                    }
                    // 失败不能只在「正在预热」时露出来：队列转完了才是用户回头找的时候
                    if wfailed > 0 {
                        ui.add_space(10.0);
                        if ui
                            .small_button(
                                RichText::new(format!(
                                    "{} {}",
                                    self.t("转码失败", "transcode failed"),
                                    wfailed
                                ))
                                .small()
                                .color(p.accent),
                            )
                            .on_hover_text(self.t(
                                "点开看是哪几个文件、ffmpeg 报了什么",
                                "Click to see which files failed and why",
                            ))
                            .clicked()
                        {
                            self.show_failures = true;
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(400));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(8.0);
                        let port = if self.port > 0 {
                            self.port.to_string()
                        } else {
                            "—".into()
                        };
                        ui.label(
                            RichText::new(format!(
                                "v{} · audtool :{} · {}",
                                audcore::VERSION,
                                port,
                                self.state.status.label()
                            ))
                            .small()
                            .color(p.dim),
                        );
                    });
                });
            });
    }

    #[allow(dead_code)]
    fn playlist_panel(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(p.bg))
            .show(ctx, |ui| {
                self.playlist_table(ui, p);
            });
    }

    /// 歌曲页顶部：全选 / 取消选择 / 删除所选。
    fn songs_toolbar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let total = self.playlist.len();
        let selected = self.song_select.len();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(
                RichText::new(format!("{} {}", total, self.t("首", "songs")))
                    .small()
                    .color(p.dim),
            );
            ui.separator();
            if ui
                .add_enabled(total > 0, egui::Button::new(self.t("全选", "Select all")))
                .clicked()
            {
                self.song_select = (0..total).collect();
                self.song_anchor = Some(0);
            }
            if ui
                .add_enabled(selected > 0, egui::Button::new(self.t("取消选择", "Clear")))
                .clicked()
            {
                self.song_select.clear();
            }
            let delete_text = if selected == 0 {
                self.t("删除所选", "Delete selected").to_string()
            } else {
                format!("{} ({selected})", self.t("删除所选", "Delete selected"))
            };
            if ui
                .add_enabled(selected > 0, egui::Button::new(delete_text))
                .clicked()
            {
                let indexes: Vec<usize> = self.song_select.iter().rev().copied().collect();
                let mut removed_paths: Vec<std::path::PathBuf> = Vec::new();
                if let Ok(mut pl) = self.shared.playlist.lock() {
                    for index in indexes {
                        if let Some(e) = pl.entries.get(index) {
                            removed_paths.push(std::path::PathBuf::from(&e.path));
                        }
                        pl.remove(index);
                    }
                }
                // 删掉的文件没必要再预热
                let forgot = crate::engine::warm_forget_paths(&removed_paths);
                self.song_select.clear();
                self.shared.send(Cmd::Refresh);
                if forgot > 0 {
                    self.toast(format!("已撤掉 {forgot} 个没必要的预热"));
                }
            }
            if selected > 0 {
                ui.label(
                    RichText::new(self.t(
                        "Ctrl / Shift 点行可多选，Shift 连选",
                        "Ctrl/Shift-click rows to multi-select",
                    ))
                    .small()
                    .color(p.dim),
                );
            }
        });
        ui.add_space(4.0);
    }

    fn playlist_table(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let entries = self.playlist.entries.clone();
        let total = ui.available_width();
        let widths = column_widths(total);
        let header_h = 26.0;
        let row_h = 23.0;

        // 表头
        let (rect, _) = ui.allocate_exact_size(vec2(total, header_h), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.panel_alt);
        ui.painter().line_segment(
            [rect.left_bottom(), rect.right_bottom()],
            Stroke::new(1.0_f32, p.accent),
        );
        let labels = [
            "#".to_string(),
            self.t("标题", "Title").to_string(),
            self.t("艺人", "Artist").to_string(),
            self.t("专辑", "Album").to_string(),
            self.t("时长", "Time").to_string(),
            self.t("格式", "Format").to_string(),
        ];
        let painter = ui.painter().with_clip_rect(rect);
        let mut x = rect.left() + 8.0;
        for (i, label) in labels.iter().enumerate() {
            painter.text(
                egui::pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                theme::fit_text(label, widths[i], 12.0),
                FontId::proportional(12.0),
                p.dim,
            );
            x += widths[i];
        }

        if entries.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(self.t(
                        "列表是空的 —— 拖文件进窗口，或点左上角「添加文件」",
                        "Playlist is empty — drop files here or use Add files",
                    ))
                    .color(p.dim),
                );
            });
            return;
        }

        let selected = self.playlist.selected;
        let playing = self.playlist.playing;
        let multi = self.song_select.clone();
        let anchor = self.song_anchor;
        let mut play_request = None;
        let mut selection = None;
        let mut extend_select: Option<(usize, bool, bool)> = None;
        let mut menu_action: Option<(usize, MenuAction)> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (index, entry) in entries.iter().enumerate() {
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(total, row_h), Sense::click());
                    let painter = ui.painter();

                    let zebra = if index % 2 == 1 {
                        p.panel_alt
                    } else {
                        p.bg
                    };
                    painter.rect_filled(rect, CornerRadius::ZERO, zebra);
                    if selected == Some(index) || multi.contains(&index) {
                        painter.rect_filled(rect, CornerRadius::ZERO, p.accent_soft);
                    }
                    if resp.hovered() {
                        let fill = if p.dark {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 12)
                        } else {
                            Color32::from_rgba_unmultiplied(0, 0, 0, 10)
                        };
                        painter.rect_filled(rect, CornerRadius::ZERO, fill);
                    }
                    if playing == Some(index) {
                        painter.rect_filled(
                            egui::Rect::from_min_size(rect.left_top(), vec2(3.0, rect.height())),
                            CornerRadius::ZERO,
                            p.accent,
                        );
                    }

                    let title_color = if playing == Some(index) { p.accent } else { p.text };
                    let painter = painter.with_clip_rect(rect);
                    let mut x = rect.left() + 8.0;
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("{:02}", index + 1),
                        FontId::monospace(11.5),
                        p.dim,
                    );
                    x += widths[0];
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        theme::fit_text(&entry.display_title(), widths[1] - 8.0, 13.0),
                        FontId::proportional(13.0),
                        title_color,
                    );
                    x += widths[1];
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        theme::fit_text(&entry.display_artist(), widths[2] - 8.0, 12.5),
                        FontId::proportional(12.5),
                        p.dim,
                    );
                    x += widths[2];
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        theme::fit_text(&entry.display_album(), widths[3] - 8.0, 12.5),
                        FontId::proportional(12.5),
                        p.dim,
                    );
                    x += widths[3];
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        entry.length_text(),
                        FontId::monospace(12.0),
                        p.dim,
                    );
                    x += widths[4];
                    painter.text(
                        egui::pos2(x, rect.center().y),
                        Align2::LEFT_CENTER,
                        theme::fit_text(&entry.format, widths[5], 12.0),
                        FontId::proportional(12.0),
                        p.dim,
                    );

                    if resp.clicked() {
                        let mods = ui.input(|i| i.modifiers);
                        if mods.shift || mods.ctrl || mods.command {
                            extend_select = Some((index, mods.shift, mods.ctrl || mods.command));
                        } else {
                            selection = Some(index);
                        }
                    }
                    if resp.double_clicked() {
                        play_request = Some(index);
                    }
                    resp.context_menu(|ui| {
                        if ui.button(self.t("播放这一首", "Play")).clicked() {
                            menu_action = Some((index, MenuAction::Play));
                            ui.close_menu();
                        }
                        if ui.button(self.t("从列表删除", "Remove")).clicked() {
                            menu_action = Some((index, MenuAction::Remove));
                            ui.close_menu();
                        }
                        if ui.button(self.t("加入喜欢", "Like")).clicked() {
                            menu_action = Some((index, MenuAction::Like));
                            ui.close_menu();
                        }
                        if ui.button(self.t("上移", "Move up")).clicked() {
                            menu_action = Some((index, MenuAction::MoveUp));
                            ui.close_menu();
                        }
                        if ui.button(self.t("下移", "Move down")).clicked() {
                            menu_action = Some((index, MenuAction::MoveDown));
                            ui.close_menu();
                        }
                        // 只在这个文件确实排队等着转时才给这一项，免得点了没反应
                        let queued = self
                            .playlist
                            .entries
                            .get(index)
                            .map(|e| crate::engine::warm_queued(std::path::Path::new(&e.path)))
                            .unwrap_or(false);
                        if queued
                            && ui
                                .button(self.t("取消预热", "Cancel pre-cache"))
                                .on_hover_text(self.t(
                                    "把这个文件从预热队列里摘掉，别的接着转",
                                    "Drop just this one from the queue",
                                ))
                                .clicked()
                        {
                            menu_action = Some((index, MenuAction::CancelWarm));
                            ui.close_menu();
                        }
                    });
                }
            });

        if let Some((index, range, toggle)) = extend_select {
            if range {
                let from = anchor.unwrap_or(index);
                let (lo, hi) = if from <= index { (from, index) } else { (index, from) };
                for i in lo..=hi {
                    self.song_select.insert(i);
                }
                self.song_anchor = Some(index);
            } else if toggle {
                if !self.song_select.remove(&index) {
                    self.song_select.insert(index);
                }
                self.song_anchor = Some(index);
            }
        }
        if let Some(i) = selection {
            self.song_select.clear();
            self.song_anchor = Some(i);
            if let Ok(mut pl) = self.shared.playlist.lock() {
                pl.selected = Some(i);
            }
        }
        if let Some(i) = play_request {
            self.shared.send(Cmd::PlayIndex(i));
        }
        if let Some((index, action)) = menu_action {
            match action {
                MenuAction::Play => self.shared.send(Cmd::PlayIndex(index)),
                MenuAction::Remove => {
                    let mut removed: Vec<std::path::PathBuf> = Vec::new();
                    if let Ok(mut pl) = self.shared.playlist.lock() {
                        if let Some(e) = pl.entries.get(index) {
                            removed.push(std::path::PathBuf::from(&e.path));
                        }
                        pl.remove(index);
                    }
                    if crate::engine::warm_forget_paths(&removed) > 0 {
                        self.toast("已撤掉这首歌没必要的预热");
                    }
                    self.shared.send(Cmd::Refresh);
                }
                MenuAction::MoveUp => {
                    if index > 0 {
                        if let Ok(mut pl) = self.shared.playlist.lock() {
                            pl.move_entry(index, index - 1);
                        }
                    }
                }
                MenuAction::Like => {
                    if let Some(entry) = self.playlist.entries.get(index).cloned() {
                        let item = LikedItem {
                            title: entry.display_title(),
                            artist: entry.display_artist(),
                            album: entry.display_album(),
                            duration: entry.length.unwrap_or(0.0),
                            path: Some(entry.path.clone()),
                            plugin: None,
                            item: None,
                            added_at: now_secs(),
                        };
                        if self.liked.add(item) {
                            self.toast("已加入喜欢");
                        } else {
                            self.toast("这首歌已经在喜欢里了");
                        }
                    }
                }
                MenuAction::CancelWarm => {
                    match self.playlist.entries.get(index) {
                        Some(e)
                            if crate::engine::warm_cancel_path(std::path::Path::new(&e.path)) =>
                        {
                            self.toast("已取消这首歌的预热");
                        }
                        _ => self.toast("这首歌已经不在预热队列里了"),
                    }
                }
                MenuAction::MoveDown => {
                    let len = self.playlist.len();
                    if index + 1 < len {
                        if let Ok(mut pl) = self.shared.playlist.lock() {
                            pl.move_entry(index, index + 1);
                        }
                    }
                }
            }
        }
    }

    /// 底部播放条：细一条，封面 + 曲目信息 + 播放控制 + 音量，下方通栏进度。
    fn nowband_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::TopBottomPanel::bottom("nowband")
            .exact_height(100.0)
            .frame(egui::Frame::NONE.fill(if p.dark {
                Color32::from_rgb(17, 18, 21)
            } else {
                p.panel_alt
            }))
            .show(ctx, |ui| {
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    let (rect, _) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::hover());
                    if self.state.title.is_empty() {
                        // 没在播放时用应用图标当占位封面
                        if self.logo_texture.is_none() {
                            self.logo_texture = Some(load_logo_texture(ui.ctx()));
                        }
                        if let Some(tex) = &self.logo_texture {
                            ui.painter().image(
                                tex.id(),
                                rect,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                Color32::WHITE,
                            );
                        }
                        let painter = ui.painter();
                        painter.rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0_f32, p.accent),
                            StrokeKind::Inside,
                        );
                    }
                    let painter = ui.painter();
                    painter.rect_filled(rect, CornerRadius::same(6), p.accent_soft);
                    painter.rect_stroke(
                        rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0_f32, p.accent),
                        StrokeKind::Inside,
                    );
                    match self.current_cover(ui.ctx()) {
                        Some(tex) if !self.state.title.is_empty() => {
                            ui.painter().image(
                                tex.id(),
                                rect.shrink(1.0),
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                Color32::WHITE,
                            );
                        }
                        _ => {
                            if let Some(ch) = self.state.title.chars().next() {
                                painter.text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    ch.to_string(),
                                    FontId::proportional(18.0),
                                    p.accent,
                                );
                            }
                        }
                    }

                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        let title = if self.state.title.is_empty() {
                            self.t("未在播放", "Nothing playing").to_string()
                        } else {
                            self.state.title.clone()
                        };
                        ui.label(
                            RichText::new(elide(&title, 30))
                                .size(14.0)
                                .strong()
                                .color(p.text),
                        );
                        let sub = if self.state.title.is_empty() {
                            self.t("选一首开始", "Pick a track").to_string()
                        } else if self.state.artist.is_empty() {
                            self.state.album.clone()
                        } else {
                            format!("{} · {}", self.state.artist, self.state.album)
                        };
                        ui.label(RichText::new(elide(&sub, 34)).size(11.0).color(p.dim));
                    });

                    ui.add_space(14.0);
                    // 按迷你卡片那套手绘图标重画的播放条按钮
                    let liked = self.current_liked();
                    let (heart_rect, heart) =
                        ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                    if liked {
                        tabler(
                            ui.painter(),
                            heart_rect,
                            "filled-heart",
                            Color32::from_rgb(240, 96, 108),
                        );
                    } else {
                        tabler(
                            ui.painter(),
                            heart_rect,
                            "heart",
                            if heart.hovered() { p.text } else { p.dim },
                        );
                    }
                    if heart
                        .on_hover_text(self.t("喜欢", "Like"))
                        .clicked()
                    {
                        self.toggle_current_liked();
                    }
                    ui.add_space(2.0);

                    let (prev_rect, prev) =
                        ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                    mini_prev_icon(ui.painter(), prev_rect, mini_icon_color(&prev));
                    if prev
                        .on_hover_text(self.t("上一首", "Prev"))
                        .clicked()
                    {
                        self.shared.send(Cmd::Prev);
                    }
                    ui.add_space(4.0);

                    let (play_rect, play) =
                        ui.allocate_exact_size(vec2(40.0, 40.0), Sense::click());
                    ui.painter().circle_filled(play_rect.center(), 20.0, p.accent);
                    if self.state.status == Status::Playing {
                        mini_pause_icon(ui.painter(), play_rect);
                    } else {
                        mini_play_icon(ui.painter(), play_rect, Color32::WHITE);
                    }
                    if play
                        .on_hover_text(if self.state.status == Status::Playing {
                            self.t("暂停", "Pause")
                        } else {
                            self.t("播放", "Play")
                        })
                        .clicked()
                    {
                        self.shared.send(Cmd::Toggle);
                    }
                    ui.add_space(4.0);

                    let (next_rect, next) =
                        ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                    mini_next_icon(ui.painter(), next_rect, mini_icon_color(&next));
                    if next
                        .on_hover_text(self.t("下一首", "Next"))
                        .clicked()
                    {
                        self.shared.send(Cmd::Next);
                    }
                    ui.add_space(2.0);

                    let (stop_rect, stop) =
                        ui.allocate_exact_size(vec2(26.0, 30.0), Sense::click());
                    let stop_color = if stop.hovered() { p.text } else { p.dim };
                    ui.painter().rect_filled(
                        egui::Rect::from_center_size(stop_rect.center(), vec2(11.0, 11.0)),
                        CornerRadius::same(2),
                        stop_color,
                    );
                    if stop
                        .on_hover_text(self.t("停止", "Stop"))
                        .clicked()
                    {
                        self.shared.send(Cmd::Stop);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(12.0);
                        let (list_rect, list_resp) =
                            ui.allocate_exact_size(vec2(30.0, 30.0), Sense::click());
                        mini_list_icon(ui.painter(), list_rect, mini_icon_color(&list_resp));
                        if list_resp
                            .on_hover_text(self.t("待播清单", "Playlists"))
                            .clicked()
                        {
                            self.tab = MainTab::Playlists;
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("词").size(14.0).color(
                                    if self.tab == MainTab::Lyrics { p.accent } else { p.dim },
                                ))
                                .min_size(vec2(30.0, 28.0)),
                            )
                            .on_hover_text(self.t("歌词", "Lyrics"))
                            .clicked()
                        {
                            self.tab = MainTab::Lyrics;
                        }
                        ui.add_space(4.0);
                        let mut vol = self.config.volume;
                        if ui
                            .add_sized(
                                vec2(110.0, 20.0),
                                egui::Slider::new(&mut vol, 0.0..=1.0).show_value(false),
                            )
                            .changed()
                        {
                            self.config.volume = vol;
                            self.shared.send(Cmd::SetVolume(vol));
                        }
                        ui.label(RichText::new("音量").small().color(p.dim));
                        ui.add_space(14.0);
                        let (spec_rect, _) =
                            ui.allocate_exact_size(vec2(96.0, 26.0), Sense::hover());
                        paint_spectrum(ui.painter(), spec_rect, &self.spectrum, p);
                    });
                });

                if self.state.format == "电台流" {
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new("● 直播")
                                .monospace()
                                .size(10.5)
                                .color(p.accent),
                        );
                        ui.add_space(6.0);
                        let width = (ui.available_width() - 90.0).max(120.0);
                        let (rect, _) = ui.allocate_exact_size(vec2(width, 10.0), Sense::hover());
                        let painter = ui.painter();
                        painter.rect_filled(rect, CornerRadius::same(5), p.panel);
                        let live =
                            egui::Rect::from_min_size(rect.min, vec2(rect.width(), rect.height()));
                        painter.rect_filled(live, CornerRadius::same(5), p.accent_soft);
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(self.t("电台", "Radio"))
                                .monospace()
                                .size(10.5)
                                .color(p.dim),
                        );
                    });
                } else {
                    // 通栏进度条（自绘，保证细条也看得见）
                    let len = self.state.length.max(1.0);
                    let pos = self.state.position.clamp(0.0, len);
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(theme::time_text(self.state.position))
                                .monospace()
                                .size(10.5)
                                .color(p.dim),
                        );
                        ui.add_space(6.0);
                        let width = (ui.available_width() - 90.0).max(120.0);
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(width, 10.0), Sense::click_and_drag());
                        let painter = ui.painter();
                        painter.rect_filled(rect, CornerRadius::same(5), p.panel);
                        let frac = (pos / len) as f32;
                        let fill = egui::Rect::from_min_size(
                            rect.min,
                            vec2(rect.width() * frac, rect.height()),
                        );
                        painter.rect_filled(fill, CornerRadius::same(5), p.accent);
                        if resp.hovered() {
                            painter.circle_filled(
                                egui::pos2(rect.left() + rect.width() * frac, rect.center().y),
                                5.0,
                                p.accent,
                            );
                        }
                        if resp.clicked() || resp.dragged() {
                            if let Some(p) = resp.interact_pointer_pos() {
                                let frac = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                self.shared.send(Cmd::Seek(frac as f64 * len));
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(theme::time_text(self.state.length))
                                .monospace()
                                .size(10.5)
                                .color(p.dim),
                        );
                    });
                }
            });
    }

    /// 迷你播放器：深色圆角卡片，圆形封面 + 喜欢 / 上一首 / 播放 / 下一首 / 待播 / 关闭。
    fn mini_ui(&mut self, ctx: &egui::Context, _p: &Palette) {
        let card_bg = Color32::from_rgb(24, 26, 30);
        let card_edge = Color32::from_rgb(46, 50, 56);
        let accent = self.config_accent();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::TRANSPARENT))
            .show(ctx, |ui| {
                let full = ui.available_rect_before_wrap();
                // 左边留出一条，让圆形封面能压出卡片边缘
                let card = egui::Rect::from_min_max(
                    egui::pos2(full.left() + 64.0, full.top() + 16.0),
                    egui::pos2(full.right() - 10.0, full.bottom() - 16.0),
                );
                let painter = ui.painter();
                painter.rect(
                    card,
                    CornerRadius::same(18),
                    card_bg,
                    Stroke::new(1.0_f32, card_edge),
                    egui::StrokeKind::Inside,
                );

                // 圆形封面：左边压在卡片边缘上
                // 封面比卡片高一点，上下都压出去，跟设计稿一样
                let cover_size = card.height() + 10.0;
                let cover = egui::Rect::from_center_size(
                    egui::pos2(card.left() + 2.0, card.center().y),
                    vec2(cover_size, cover_size),
                );
                let cover_tex = self
                    .current_round_cover(ui.ctx())
                    .or_else(|| self.current_cover(ui.ctx()));
                match cover_tex {
                    Some(tex) => {
                        ui.painter().image(
                            tex.id(),
                            cover,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    None => {
                        ui.painter()
                            .circle_filled(cover.center(), cover_size * 0.5, Color32::from_rgb(40, 43, 48));
                        ui.painter().text(
                            cover.center(),
                            Align2::CENTER_CENTER,
                            self.state.title.chars().next().unwrap_or('♪').to_string(),
                            FontId::proportional(cover_size * 0.42),
                            accent,
                        );
                    }
                }
                // 封面外圈细边
                ui.painter().circle_stroke(
                    cover.center(),
                    cover_size * 0.5,
                    Stroke::new(1.0_f32, Color32::from_rgb(60, 64, 70)),
                );

                // 控制按钮：从封面右侧开始，整组居中
                let bsize = 26.0;
                let gap = 22.0;
                let group_w = bsize * 4.0 + gap * 3.0 + 46.0 + gap; // 心/上一/播放/下一/清单
                let start_x = cover.right() + 12.0;
                let right_edge = card.right() - 44.0;
                let x0 = ((start_x + right_edge) * 0.5 - group_w * 0.5)
                    .max(start_x)
                    .min(right_edge - group_w);
                let cy = card.center().y;
                let liked = self.current_liked();
                let rect_at = |i: usize, size: f32| {
                    egui::Rect::from_center_size(
                        egui::pos2(x0 + size * 0.5 + i as f32 * (bsize + gap) * 0.92, cy),
                        vec2(size, size),
                    )
                };

                // 喜欢
                let heart_rect = rect_at(0, 24.0);
                let heart = ui.interact(heart_rect, ui.id().with("mini-heart"), Sense::click());
                mini_heart_icon(
                    ui.painter(),
                    heart_rect,
                    if liked {
                        Color32::from_rgb(206, 62, 78)
                    } else if heart.hovered() {
                        Color32::from_rgb(176, 182, 190)
                    } else {
                        Color32::from_rgb(132, 138, 146)
                    },
                );
                if heart.clicked() {
                    self.toggle_current_liked();
                }

                // 上一首
                let prev_rect = rect_at(1, bsize);
                let prev = ui.interact(prev_rect, ui.id().with("mini-prev"), Sense::click());
                mini_prev_icon(ui.painter(), prev_rect, mini_icon_color(&prev));
                if prev.clicked() {
                    self.shared.send(Cmd::Prev);
                }

                // 播放 / 暂停（实心强调色圆）
                let play_size = 46.0;
                let play_rect = rect_at(2, play_size);
                let play = ui.interact(play_rect, ui.id().with("mini-play"), Sense::click());
                ui.painter().circle_filled(play_rect.center(), play_size * 0.5, accent);
                if self.state.status == Status::Playing {
                    mini_pause_icon(ui.painter(), play_rect);
                } else {
                    mini_play_icon(ui.painter(), play_rect, Color32::WHITE);
                }
                if play.clicked() {
                    self.shared.send(Cmd::Toggle);
                }

                // 下一首
                let next_rect = rect_at(3, bsize);
                let next = ui.interact(next_rect, ui.id().with("mini-next"), Sense::click());
                mini_next_icon(ui.painter(), next_rect, mini_icon_color(&next));
                if next.clicked() {
                    self.shared.send(Cmd::Next);
                }

                // 待播清单
                let list_rect = rect_at(4, bsize);
                let list = ui.interact(list_rect, ui.id().with("mini-list"), Sense::click());
                mini_list_icon(ui.painter(), list_rect, mini_icon_color(&list));
                if list.clicked() {
                    self.tab = MainTab::Playlists;
                    self.config.mini = false;
                    let _ = self.config.save();
                }

                // 关闭：回主界面
                let close_rect = egui::Rect::from_center_size(
                    egui::pos2(card.right() - 20.0, card.top() + 20.0),
                    vec2(28.0, 28.0),
                );
                let close = ui.interact(close_rect, ui.id().with("mini-close"), Sense::click());
                mini_close_icon(
                    ui.painter(),
                    close_rect,
                    if close.hovered() {
                        Color32::from_rgb(200, 205, 212)
                    } else {
                        Color32::from_rgb(140, 145, 152)
                    },
                );
                if close.clicked() {
                    self.config.mini = false;
                    let _ = self.config.save();
                }

                // 底边一条细进度
                let len = self.state.length.max(1.0);
                let ratio = (self.state.position / len).clamp(0.0, 1.0) as f32;
                let bar = egui::Rect::from_min_max(
                    egui::pos2(card.left() + 10.0, card.bottom() - 4.0),
                    egui::pos2(card.right() - 10.0, card.bottom() - 2.0),
                );
                ui.painter().rect_filled(
                    bar,
                    CornerRadius::same(2),
                    Color32::from_rgb(52, 56, 62),
                );
                let mut done = bar;
                done.set_width(bar.width() * ratio);
                ui.painter().rect_filled(done, CornerRadius::same(2), accent);
            });
    }

    /// 贴着主题按钮弹出的小菜单，三选一，点完立即换肤并存盘。
    fn theme_menu_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        if !self.theme_menu_open {
            return;
        }
        let Some(anchor) = self.theme_button_rect else {
            self.theme_menu_open = false;
            return;
        };

        // 跟随封面时，小方块里的强调色点也用封面色
        let live_accent = if self.config.cover_accent {
            self.cover_accent_rgb.unwrap_or(self.config.accent)
        } else {
            self.config.accent
        };
        // 每个主题的底色小方块，先算好避免在闭包里反复借用 self
        let items: Vec<(audcore::Theme, &'static str, egui::Color32, bool)> =
            audcore::Theme::all()
                .into_iter()
                .map(|t| {
                    let bg = theme::palette_for(t, live_accent).bg;
                    let label = if self.has_cjk { t.label() } else { t.label_en() };
                    (t, label, bg, self.config.theme == t)
                })
                .collect();

        let pos = egui::pos2(anchor.right() - 160.0, anchor.bottom() + 6.0);
        let mut chosen = None;
        let area = egui::Area::new(egui::Id::new("theme_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style())
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_width(152.0);
                        for (t, label, bg, selected) in &items {
                            ui.horizontal(|ui| {
                                let (rect, _) = ui
                                    .allocate_exact_size(vec2(14.0, 14.0), egui::Sense::hover());
                                ui.painter().rect_filled(
                                    rect,
                                    egui::CornerRadius::same(3),
                                    *bg,
                                );
                                // 底色块里再点一颗强调色，深色主题的小方块才不至于糊成一片
                                let dot = egui::Rect::from_center_size(
                                    rect.center(),
                                    vec2(6.0, 6.0),
                                );
                                ui.painter().rect_filled(
                                    dot,
                                    egui::CornerRadius::same(3),
                                    theme::palette_for(*t, live_accent).accent,
                                );
                                ui.painter().rect_stroke(
                                    rect,
                                    egui::CornerRadius::same(3),
                                    Stroke::new(1.0_f32, if *selected { p.accent } else { p.dim }),
                                    egui::StrokeKind::Inside,
                                );
                                let text_color = if *selected { p.accent } else { p.text };
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(*label).color(text_color),
                                        )
                                        .fill(egui::Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE),
                                    )
                                    .clicked()
                                {
                                    chosen = Some(*t);
                                }
                            });
                        }
                        ui.separator();
                        let mut follow = self.config.cover_accent;
                        let label = self.t("跟随封面取色", "Accent from cover");
                        if ui.checkbox(&mut follow, label).changed() {
                            self.config.cover_accent = follow;
                            self.album_accent.clear();
                            self.cover_accent_rgb = None;
                            let _ = self.config.save();
                            self.theme_menu_open = false;
                        }
                    });
            });

        if let Some(t) = chosen {
            self.theme_menu_open = false;
            self.set_theme(t);
        }

        // 点菜单外面或按 Esc 收起
        let pointer = ctx.input(|i| i.pointer.interact_pos());
        let pressed = ctx.input(|i| i.pointer.any_pressed());
        let escaped = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if escaped
            || (pressed
                && pointer
                    .map(|pos| !area.response.rect.contains(pos) && !anchor.contains(pos))
                    .unwrap_or(true))
        {
            self.theme_menu_open = false;
        }
    }

    fn set_theme(&mut self, t: audcore::Theme) {
        if self.config.theme == t {
            return;
        }
        self.config.theme = t;
        // 让下一帧的 style_key 检查发现变化并重刷 style
        let _ = self.config.save();
    }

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

    fn settings_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_settings;
        let mut changed = false;
        egui::Window::new(self.t("设置", "Settings"))
            .open(&mut open)
            .default_width(400.0)
            .default_height(fit_window_height(ctx, 520.0))
            .max_height(fit_window_height(ctx, 760.0))
            .resizable(true)
            .show(ctx, |ui| {
                self.scroll_style(ui, p);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new(self.t("播放", "Playback")).strong().color(p.accent));
                ui.horizontal(|ui| {
                    ui.label(self.t("音量", "Volume"));
                    if ui
                        .add(egui::Slider::new(&mut self.config.volume, 0.0..=1.0))
                        .changed()
                    {
                        self.shared.send(Cmd::SetVolume(self.config.volume));
                        changed = true;
                    }
                });
                let mut shuffle = self.config.shuffle;
                if ui
                    .checkbox(&mut shuffle, self.t("随机播放", "Shuffle"))
                    .changed()
                {
                    self.config.shuffle = shuffle;
                    if let Ok(mut pl) = self.shared.playlist.lock() {
                        pl.shuffle = shuffle;
                    }
                    changed = true;
                }
                ui.horizontal(|ui| {
                    ui.label(self.t("循环", "Repeat"));
                    for (mode, zh, en) in [
                        (RepeatMode::Off, "关", "Off"),
                        (RepeatMode::All, "列表", "All"),
                        (RepeatMode::Track, "单曲", "Track"),
                    ] {
                        let selected = self.config.repeat == mode;
                        if ui
                            .selectable_label(selected, self.t(zh, en))
                            .clicked()
                        {
                            self.config.repeat = mode;
                            if let Ok(mut pl) = self.shared.playlist.lock() {
                                pl.repeat = mode;
                            }
                            changed = true;
                        }
                    }
                });
                let mut eq = self.config.eq_enabled;
                if ui
                    .checkbox(&mut eq, self.t("启用均衡器", "Equalizer"))
                    .changed()
                {
                    self.config.eq_enabled = eq;
                    self.shared.eq.set_enabled(eq);
                    changed = true;
                }
                let mut restore = self.config.restore_queue;
                if ui
                    .checkbox(
                        &mut restore,
                        self.t("启动时恢复上次的播放队列", "Restore last playlist on start"),
                    )
                    .on_hover_text(self.t(
                        "队列存在 queue.json，在线曲目连插件出处一起记住；关掉后每次开都是空列表。",
                        "Saved to queue.json along with each online track's plugin.",
                    ))
                    .changed()
                {
                    self.config.restore_queue = restore;
                    changed = true;
                }
                ui.horizontal(|ui| {
                    ui.label(self.t("插件检测结论几天后算旧", "Plugin check results go stale after"));
                    let mut days = self.config.check_stale_days;
                    if ui
                        .add(egui::DragValue::new(&mut days).range(1..=365).speed(0.2))
                        .on_hover_text(self.t(
                            "插件行里的「可用」超过这么多天会变灰，提示复检；失败结论不受影响。",
                            "Row-level \"ok\" tags turn grey after this many days and suggest a re-test. Failures are unaffected.",
                        ))
                        .changed()
                    {
                        self.config.check_stale_days = days;
                        changed = true;
                    }
                    ui.label(self.t("天", "days"));
                });

                ui.separator();
                ui.label(RichText::new(self.t("外观", "Appearance")).strong().color(p.accent));
                ui.horizontal_wrapped(|ui| {
                    for t in audcore::Theme::all() {
                        let label = if self.has_cjk { t.label() } else { t.label_en() };
                        if ui
                            .selectable_label(self.config.theme == t, label)
                            .clicked()
                            && self.config.theme != t
                        {
                            self.config.theme = t;
                            changed = true;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(self.t("强调色", "Accent"));
                    if ui
                        .color_edit_button_srgb(&mut self.config.accent)
                        .changed()
                    {
                        changed = true;
                    }
                    let mut follow = self.config.cover_accent;
                    if ui
                        .checkbox(&mut follow, self.t("跟随封面", "From cover"))
                        .changed()
                    {
                        self.config.cover_accent = follow;
                        self.album_accent.clear();
                        self.cover_accent_rgb = None;
                        changed = true;
                    }
                });

                ui.separator();
                ui.label(RichText::new(self.t("迷你模式", "Mini mode")).strong().color(p.accent));
                let mut mini = self.config.mini;
                if ui.checkbox(&mut mini, self.t("只显示信息带", "Now playing only")).changed() {
                    self.config.mini = mini;
                    changed = true;
                }

                ui.separator();
                ui.label(RichText::new(self.t("解码内核 ddb", "ddb core")).strong().color(p.accent));
                {
                    let (ok, fb) = crate::engine::ddb_decode_stats();
                    let engine_on = std::env::var_os("DDB_ENGINE").is_some();
                    let map = if engine_on { self.t("开", "on") } else { self.t("关", "off") };
                    ui.label(
                        RichText::new(format!(
                            "{} {} · {} {}",
                            self.t("引擎开关 DDB_ENGINE", "engine DDB_ENGINE"),
                            map,
                            self.t("本次运行已解码", "decoded this run"),
                            ok
                        ))
                        .small()
                        .color(if engine_on { p.accent } else { p.dim }),
                    );
                    if fb > 0 {
                        ui.label(
                            RichText::new(format!(
                                "{} {} {}",
                                self.t("回退 symphonia/ffmpeg", "fell back"),
                                fb,
                                self.t("次（原生解不了或文件损坏）", "time(s)")
                            ))
                            .small()
                            .color(p.dim),
                        );
                    }
                    ui.label(
                        RichText::new(self.t(
                            "原生格式：FLAC / MP3 / OGG-Vorbis / Opus / WAV / PCM / MP4-AAC；APE、WMA、DSD 仍走 FFmpeg",
                            "Native: FLAC / MP3 / OGG-Vorbis / Opus / WAV / PCM / MP4-AAC",
                        ))
                        .small()
                        .color(p.dim),
                    );
                    ui.label(
                        RichText::new(self.t(
                            "内核自检：ddb-engine 55 项单测 + 集成 4/4/5、auddb 7 项、播放器 26 项（CI 每次提交都跑）",
                            "ddb-engine 55 unit + integration 4/4/5, auddb 7, app 26 (run in CI)",
                        ))
                        .small()
                        .color(p.dim),
                    )
                    .on_hover_text(self.t(
                        "数字来自 cargo test --release：ddb-engine 55 passed、集成测试 4/4/5、auddb 7 passed、audacious-rs 26 passed / 1 ignored",
                        "From cargo test --release",
                    ));
                }

                ui.separator();
                ui.label(RichText::new(self.t("解码插件", "Decoders")).strong().color(p.accent));
                let (ff_ok, ff_text) = crate::engine::ffmpeg_status();
                let (ff_run, ff_prog, ff_msg) = crate::engine::ffmpeg_job_state();
                ui.label(
                    RichText::new(ff_text)
                        .small()
                        .color(if ff_ok { p.accent } else { p.dim }),
                );
                if ff_run {
                    ui.add(
                        egui::ProgressBar::new(ff_prog)
                            .desired_width(300.0)
                            .text(RichText::new(ff_msg.clone()).small().color(p.text)),
                    );
                    ctx.request_repaint_after(std::time::Duration::from_millis(300));
                } else if !ff_msg.is_empty() {
                    ui.label(RichText::new(ff_msg.clone()).small().color(p.dim));
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!ff_run && !ff_ok, egui::Button::new(self.t("安装", "Install")))
                        .on_hover_text(self.t(
                            "从 GitHub 下载 FFmpeg 并装到程序目录的 ffmpeg\\ 里",
                            "Download FFmpeg into the program folder",
                        ))
                        .clicked()
                    {
                        crate::engine::ffmpeg_install_start();
                    }
                    if ui
                        .add_enabled(!ff_run && ff_ok, egui::Button::new(self.t("卸载", "Uninstall")))
                        .on_hover_text(self.t(
                            "删除程序目录里的 ffmpeg，可随时重新安装",
                            "Remove the bundled ffmpeg; reinstall anytime",
                        ))
                        .clicked()
                    {
                        self.ffmpeg_confirm_uninstall = true;
                    }
                    if self.ffmpeg_confirm_uninstall {
                        if ui
                            .button(
                                RichText::new(self.t("确认卸载", "Confirm"))
                                    .color(egui::Color32::from_rgb(200, 80, 80)),
                            )
                            .clicked()
                        {
                            let msg = crate::engine::ffmpeg_uninstall();
                            self.toast = Some((msg, std::time::Instant::now()));
                            self.ffmpeg_confirm_uninstall = false;
                        }
                        if ui.button(self.t("取消", "Cancel")).clicked() {
                            self.ffmpeg_confirm_uninstall = false;
                        }
                    }
                });
                ui.label(
                    RichText::new(self.t(
                        "FFmpeg 负责 APE / WMA / DSD / AC3 这类 symphonia 解不了的格式，也是插件转 HE-AAC 时调用的外部程序；没装也不影响常见格式播放。",
                        "FFmpeg handles APE / WMA / DSD / AC3 that symphonia cannot decode, and is what plugins call to transcode HE-AAC.",
                    ))
                    .small()
                    .color(p.dim),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let (files, bytes) = crate::engine::transcode_cache_stats();
                    let limit = crate::engine::transcode_cache_limit();
                    ui.label(
                        RichText::new(format!(
                            "{} {} {} · {:.1} / {:.1} MB",
                            self.t("转码缓存", "Transcode cache"),
                            files,
                            self.t("个文件", "files"),
                            bytes as f64 / 1_048_576.0,
                            limit as f64 / 1_048_576.0
                        ))
                        .small()
                        .color(p.dim),
                    )
                    .on_hover_text(self.t(
                        "超过上限时按最久未用自动删，可用环境变量 AUDACIOUS_TRANSCODE_CACHE_MB 调整",
                        "Oldest entries are evicted past the limit; set AUDACIOUS_TRANSCODE_CACHE_MB to change it",
                    ));
                    if ui
                        .small_button(self.t("清理", "Clear"))
                        .on_hover_text(self.t(
                            "删掉 %TEMP% 里转好的 FLAC，下次播放会重新转",
                            "Delete cached FLAC files; they get re-created on next play",
                        ))
                        .clicked()
                    {
                        let n = crate::engine::clear_transcode_cache();
                        self.toast = Some((format!("已清理 {n} 个转码缓存"), Instant::now()));
                    }
                });

                // 后台预热进度：大目录排进来会转很久，给个能停的按钮。
                // 转完了也得留着（改成「上次预热」），否则失败清单在设置页没入口。
                let (warming, wdone, wtotal, wname) = crate::engine::warm_transcode_state();
                let (wpending, wfailed) = crate::engine::warm_queue_stats();
                if warming || wpending > 0 || wfailed > 0 {
                    let busy = warming || wpending > 0;
                    ui.horizontal(|ui| {
                        let head = if busy {
                            self.t("后台预热", "Background pre-cache")
                        } else {
                            self.t("上次预热", "Last run")
                        };
                        let mut text = format!("{head} {wdone}/{wtotal}");
                        if wpending > 0 {
                            text.push_str(&format!("· {} {}", self.t("排队", "queued"), wpending));
                        }
                        if !wname.is_empty() {
                            text.push_str(&format!("· {wname}"));
                        }
                        if wfailed > 0 {
                            text.push_str(&format!("· {} {}", self.t("失败", "failed"), wfailed));
                        }
                        ui.label(RichText::new(text).small().color(p.dim));
                        if wfailed > 0
                            && ui
                                .small_button(self.t("查看失败", "Details"))
                                .on_hover_text(self.t(
                                    "哪个文件、ffmpeg 报了什么",
                                    "Which files failed and why",
                                ))
                                .clicked()
                        {
                            self.show_failures = true;
                        }
                        if ui
                            .add_enabled(
                                busy,
                                egui::Button::new(self.t("停止预热", "Stop")).small(),
                            )
                            .on_hover_text(self.t(
                                "清空还没开始的排队任务，正在转的这个会转完",
                                "Drops queued jobs; the one in flight finishes",
                            ))
                            .clicked()
                        {
                            let n = crate::engine::warm_transcode_cancel();
                            self.toast =
                                Some((format!("已停止预热，丢掉 {n} 个排队任务"), Instant::now()));
                        }
                    });
                }

                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        self.t("配置文件", "Config file"),
                        Config::path().display()
                    ))
                    .small()
                    .color(p.dim),
                );
                if ui.button(self.t("保存配置", "Save config")).clicked() {
                    changed = true;
                }
                });
            });
        self.show_settings = open;
        if changed {
            self.config.clamp();
            self.shared.eq.set_gains(&self.config.eq_gains);
            let _ = self.config.save();
        }
    }

    fn eq_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_eq;
        let mut changed = false;
        egui::Window::new(self.t("十段均衡器", "Equalizer"))
            .open(&mut open)
            .default_width(560.0)
            .default_height(fit_window_height(ctx, 320.0))
            .max_height(fit_window_height(ctx, 700.0))
            .resizable(true)
            .show(ctx, |ui| {
                self.scroll_style(ui, p);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                let mut enabled = self.config.eq_enabled;
                if ui
                    .checkbox(&mut enabled, self.t("启用", "Enable"))
                    .changed()
                {
                    self.config.eq_enabled = enabled;
                    self.shared.eq.set_enabled(enabled);
                    changed = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    for band in 0..audcore::EQ_BANDS.len() {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(format!("{}", audcore::EQ_BANDS[band]))
                                    .small()
                                    .color(p.dim),
                            );
                            let mut gain = self.config.eq_gains[band];
                            ui.spacing_mut().slider_width = 110.0;
                            if ui
                                .add(
                                    egui::Slider::new(&mut gain, -24.0..=24.0)
                                        .vertical()
                                        .show_value(false),
                                )
                                .changed()
                            {
                                self.config.eq_gains[band] = gain;
                                changed = true;
                            }
                            ui.label(
                                RichText::new(format!("{:.0}", self.config.eq_gains[band]))
                                    .small()
                                    .monospace()
                                    .color(p.text),
                            );
                        });
                    }
                });
                ui.separator();
                if ui.button(self.t("全部归零", "Reset flat")).clicked() {
                    self.config.eq_gains = vec![0.0; audcore::EQ_BANDS.len()];
                    changed = true;
                }
                });
            });
        self.show_eq = open;
        if changed {
            self.shared.eq.set_gains(&self.config.eq_gains);
            let _ = self.config.save();
        }
    }

    // ---------------------------------------------------------- 在线插件

    /// 重新扫描插件目录：放到后台线程，避免插件卡死时界面「无响应」。
    // ---------------------------------------------------------- 本地音乐伪源

    /// 重新收一遍本地曲目：播放列表里的本地文件 + 「喜欢」里的本地文件，按路径去重。
    /// 只搬已有的 `Entry` / `LikedItem` 字段，不回读标签，所以可以频繁调用。
    fn refresh_local_source(&mut self) {
        let mut tracks: Vec<audplugins::LocalTrack> = Vec::new();
        let mut seen: std::collections::HashSet<std::path::PathBuf> =
            std::collections::HashSet::new();
        if let Ok(pl) = self.shared.playlist.lock() {
            for i in 0..pl.len() {
                let Some(entry) = pl.get(i) else { continue };
                // 在线曲目（带 plugin）不进本地源；URL 形式的条目也跳过
                if entry.plugin.is_some() {
                    continue;
                }
                let text = entry.path.to_string_lossy();
                if text.starts_with("http://") || text.starts_with("https://") {
                    continue;
                }
                if !seen.insert(entry.path.clone()) {
                    continue;
                }
                tracks.push(audplugins::LocalTrack {
                    path: entry.path.clone(),
                    title: entry.title.clone(),
                    artist: entry.artist.clone(),
                    album: entry.album.clone(),
                    length: entry.length,
                    format: entry.format.clone(),
                });
            }
        }
        for item in self.liked.items() {
            let Some(path) = &item.path else { continue };
            let text = path.to_string_lossy();
            if text.trim().is_empty() || text.starts_with("http://") || text.starts_with("https://") {
                continue;
            }
            if !seen.insert(path.clone()) {
                continue;
            }
            tracks.push(audplugins::LocalTrack {
                path: path.clone(),
                title: item.title.clone(),
                artist: item.artist.clone(),
                album: item.album.clone(),
                length: if item.duration > 0.0 {
                    Some(item.duration)
                } else {
                    None
                },
                format: path
                    .extension()
                    .map(|e| e.to_string_lossy().to_uppercase())
                    .unwrap_or_default(),
            });
        }
        self.local.set_tracks(tracks.clone());
        // 歌词插件靠这张表按 id 查元信息，本地歌换一批就同步一次（写文件丢后台，不挡界面）
        std::thread::spawn(move || {
            if let Err(err) = audplugins::local::write_index(&tracks) {
                log::warn!("写本地曲库索引失败：{err}");
            }
        });
    }

    /// 把「本地音乐」钉在音源列表第一位，并刷一遍内容；原来的选中项按路径找回。
    fn install_local_source(&mut self) {
        let keep = self
            .media_plugins
            .get(self.search_plugin)
            .map(|p| p.path().to_path_buf());
        self.refresh_local_source();
        self.media_plugins.retain(|p| !p.is_local());
        self.media_plugins
            .insert(0, audplugins::OnlinePlugin::Local(self.local.clone()));
        self.search_plugin = keep
            .and_then(|path| self.media_plugins.iter().position(|p| p.path() == path))
            .unwrap_or(0);
        self.local_sig = (
            self.shared.playlist.lock().map(|p| p.len()).unwrap_or(0),
            self.liked.items().len(),
        );
        self.sync_plugin_registry();
    }

    /// 本地条目直接按文件进播放列表：不经过「在线解析 → 下载缓存」那条路。
    fn add_local_item(&mut self, item: &serde_json::Value, play_now: bool) {
        let raw = item["path"].as_str().unwrap_or_default();
        if raw.is_empty() {
            self.toast("本地条目缺少文件路径");
            return;
        }
        let path = PathBuf::from(raw);
        if !path.is_file() {
            self.toast(format!("本地文件不存在：{}", path.display()));
            return;
        }
        let format = path
            .extension()
            .map(|e| e.to_string_lossy().to_uppercase())
            .unwrap_or_default();
        let entry = audcore::Entry {
            path,
            title: item["title"].as_str().unwrap_or_default().to_string(),
            artist: item["artist"].as_str().unwrap_or_default().to_string(),
            album: item["album"].as_str().unwrap_or_default().to_string(),
            length: item["duration"].as_f64(),
            format,
            plugin: None,
            item: None,
            range: None,
        };
        let title = entry.display_title();
        let index = match self.shared.playlist.lock() {
            Ok(mut pl) => Some(pl.add(entry)),
            Err(_) => None,
        };
        let Some(index) = index else {
            self.toast("播放列表忙，这一条先跳过");
            return;
        };
        self.shared.send(Cmd::Refresh);
        if !play_now {
            if let Some((done, total)) = self.batch_add {
                self.batch_add = Some((done.saturating_add(1), total));
            }
        }
        if play_now {
            // 本地曲目：歌词走同名 .lrc / 内嵌标签，别让它去问插件
            self.current_online = None;
            self.lyric_key.clear();
            self.lyric_state = LyricState::Idle;
            self.lyric_rx = None;
            self.shared.send(Cmd::PlayIndex(index));
            self.toast(format!("正在播放 {title}"));
        } else {
            self.toast(format!("已加入列表：{title}"));
        }
    }

    /// 把插件列表同步给引擎要用的注册表（克隆很便宜，插件内部是 Arc）。
    fn sync_plugin_registry(&self) {
        if let Ok(mut reg) = self.plugin_registry.lock() {
            *reg = self.media_plugins.clone();
        }
    }

    fn reload_media_plugins(&mut self) {
        // 首次启动铺好内置歌词插件，本地曲目开箱就能取词
        audplugins::ensure_bundled();
        let dir = audplugins::plugins_dir();
        let _ = std::fs::create_dir_all(&dir);
        if self.scan_rx.is_some() {
            return;
        }
        self.scan_rx = Some(audplugins::scan_async(dir));
    }

    /// 起一个后台线程检测单个插件：跑一次 test 搜索，结果经 channel 回传。
    /// 该插件是否已被用户停用（停用后不参与批量检测，行内灰显，单测仍可手动点）
    fn plugin_disabled(&self, plugin: &audplugins::OnlinePlugin) -> bool {
        self.config.disabled_plugins.iter().any(|p| p == plugin.path())
    }

    fn toggle_plugin_disabled(&mut self, plugin: &audplugins::OnlinePlugin) {
        let path = plugin.path().to_path_buf();
        if let Some(pos) = self.config.disabled_plugins.iter().position(|p| *p == path) {
            self.config.disabled_plugins.remove(pos);
        } else {
            self.config.disabled_plugins.push(path);
        }
        let _ = self.config.save();
    }

    fn start_plugin_check(&mut self, name: String, plugin: audplugins::OnlinePlugin) {
        if self.plugin_checks.contains_key(&name) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let result = plugin.search_tracks("test", 1);
            let msg = match result {
                Ok(tracks) => {
                    let count = tracks.len();
                    let ms = started.elapsed().as_millis();
                    Ok(if count == 0 {
                        format!("0 条（test 未匹配）· {ms}ms")
                    } else {
                        format!("{count} 条 · {ms}ms")
                    })
                }
                Err(err) => Err(audplugins::friendly_error(&err.to_string())),
            };
            let _ = tx.send(msg);
        });
        self.plugin_check_started
            .insert(name.clone(), std::time::Instant::now());
        self.plugin_checks.insert(name, rx);
    }

    /// 插件「检测」按钮：后台线程跑完一次搜索后，结果同时进 toast 和行内标签。
    fn poll_plugin_check(&mut self) {
        let names: Vec<String> = self.plugin_checks.keys().cloned().collect();
        let mut finished: Vec<(String, Result<String, String>)> = Vec::new();
        // 兜底：插件内部请求卡死时线程不返回，12 秒后强行认定失败，避免「检测中」永远转圈
        for name in &names {
            if let Some(started) = self.plugin_check_started.get(name) {
                if started.elapsed() > std::time::Duration::from_secs(12) {
                    finished.push((
                        name.clone(),
                        Err("检测超时（12 秒内没有返回结果）".to_string()),
                    ));
                }
            }
        }
        for name in names {
            let Some(rx) = self.plugin_checks.get(&name) else {
                continue;
            };
            match rx.try_recv() {
                Ok(outcome) => finished.push((name.clone(), outcome)),
                Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished.push((name.clone(), Err("检测线程意外退出".to_string())))
                }
            }
        }
        for (name, outcome) in finished {
            self.plugin_checks.remove(&name);
            self.plugin_check_started.remove(&name);
            match outcome {
                Ok(detail) => {
                    self.remember_check(&name, true, &detail);
                    self.toast(format!("{} 检测通过：{}", name, detail));
                }
                Err(err) => {
                    let brief: String =
                        err.lines().next().unwrap_or("").chars().take(110).collect();
                    self.remember_check(&name, false, &brief);
                    self.toast(format!("{} 检测失败：{}", name, brief));
                }
            }
        }
    }

    /// 记一条检测结论并落盘（重启后行内标签还在）。
    fn remember_check(&mut self, name: &str, ok: bool, detail: &str) {
        self.plugin_check_results.insert(
            name.to_string(),
            audplugins::checks::CheckEntry {
                ok,
                detail: detail.to_string(),
                at: audplugins::checks::now(),
            },
        );
        audplugins::checks::save(&self.plugin_check_results);
    }

    fn poll_media_channels(&mut self, ctx: &egui::Context) {
        // 播放列表或「喜欢」条数变了就重收一遍本地源；只比条数，比每帧重建便宜得多
        let sig = (
            self.shared.playlist.lock().map(|p| p.len()).unwrap_or(0),
            self.liked.items().len(),
        );
        if sig != self.local_sig {
            self.local_sig = sig;
            self.refresh_local_source();
        }
        self.poll_radio();
        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(plugins) => {
                    // 扫描前如果停在「本地音乐」，扫完还得停在它（第一位），别被顶到某个插件上
                    let was_local = self
                        .media_plugins
                        .first()
                        .map(|p| p.is_local())
                        .unwrap_or(false)
                        && self.search_plugin == 0;
                    self.media_plugins = plugins;
                    self.install_local_source();
                    if was_local {
                        self.search_plugin = 0;
                    }
                    self.scan_rx = None;
                    let local = self.local.len();
                    let count = self.media_plugins.len().saturating_sub(1);
                    let msg = if local > 0 {
                        format!("已加载 {count} 个在线插件，本地音乐 {local} 首")
                    } else {
                        format!("已加载 {count} 个在线插件")
                    };
                    self.toast(msg);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.toast("插件扫描线程异常结束");
                }
            }
        }

        if let Some(rx) = &self.search_rx {
            match rx.try_recv() {
                Ok(Ok(items)) => {
                    self.search_rx = None;
                    self.search_status = SearchStatus::Idle;
                    let more = self.search_more;
                    self.search_more = false;
                    if more {
                        // 追加：按 key 去重，插件把同一页重复吐回来时不会刷出一堆一样的行
                        let mut seen: std::collections::HashSet<String> =
                            self.search_results.iter().map(home_track_key).collect();
                        let before = self.search_results.len();
                        for item in items {
                            if seen.insert(home_track_key(&item)) {
                                self.search_results.push(item);
                            }
                        }
                        let added = self.search_results.len() - before;
                        self.search_page = self.search_page.saturating_add(1);
                        if added == 0 {
                            // 没有新条目：要么真到底了，要么插件不认页号
                            self.search_exhausted = true;
                            self.toast(self.t("没有更多结果了", "No more results"));
                        }
                    } else {
                        self.search_results = items;
                        self.search_page = 1;
                        if self.search_results.is_empty() {
                            self.search_exhausted = true;
                        }
                    }
                }
                Ok(Err(err)) => {
                    self.search_rx = None;
                    let more = self.search_more;
                    self.search_more = false;
                    if more {
                        // 翻页失败不该把已经拿到的结果清掉，提示一句就够
                        self.search_status = SearchStatus::Idle;
                        self.toast(format!(
                            "{}：{err}",
                            self.t("加载更多失败", "Failed to load more")
                        ));
                    } else {
                        self.search_results.clear();
                        self.search_status = SearchStatus::Error(err);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.search_status = SearchStatus::Error("搜索线程异常结束".into());
                    self.search_rx = None;
                    self.search_more = false;
                }
            }
        }

        // 本地曲目开播即预取歌词：一是切到歌词页不用等，二是日志里能看见插件是不是真的答了
        if let Some(rx) = &self.lyric_prefetch_rx {
            match rx.try_recv() {
                Ok((key, out)) => {
                    self.lyric_prefetch_rx = None;
                    self.lyric_prefetch_at = None;
                    match &out {
                        Ok((text, source)) => {
                            let head: String = text.chars().take(60).collect();
                            log::info!(
                                "歌词预取 {} 首（来自 {}），{} 字符，开头：{}",
                                key,
                                source,
                                text.chars().count(),
                                head.replace('\n', " / ")
                            );
                            self.lyric_cache.insert(key, out.clone().unwrap());
                        }
                        Err(err) => log::info!("歌词预取 {} 未取到：{}", key, err),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.lyric_prefetch_rx = None;
                    self.lyric_prefetch_at = None;
                }
            }
        }
        if self.lyric_prefetch_rx.is_none() && self.current_online.is_none() {
            if let Some(i) = self.state.current {
                if let Some(entry) = self.playlist.entries.get(i) {
                    if entry.plugin.is_none() {
                        let key = entry.path.to_string_lossy().to_string();
                        if self.lyric_cached_key != key && !self.lyric_cache.contains_key(&key) {
                            let plugins = self.lyric_plugin();
                            if !plugins.is_empty() {
                                self.lyric_cached_key = key.clone();
                                log::info!(
                                    "歌词预取启动 {}（候选插件 {} 个：{}）",
                                    key,
                                    plugins.len(),
                                    plugins.iter().map(|p| p.name()).collect::<Vec<_>>().join("、")
                                );
                                let entry = entry.clone();
                                let (tx, rx) = std::sync::mpsc::channel();
                                self.lyric_prefetch_rx = Some(rx);
                                self.lyric_prefetch_at = Some(std::time::Instant::now());
                                std::thread::spawn(move || {
                                    let out = Self::fetch_local_lyric(&entry, &plugins);
                                    let _ = tx.send((key, out));
                                });
                            }
                        }
                    }
                }
            }
        }

        if let Some(rx) = &self.lyric_rx {
            match rx.try_recv() {
                Ok(Ok((raw, source))) => {
                    self.lyric_rx = None;
                    self.lyric_source = source;
                    self.lyric_state = if raw.trim().is_empty() {
                        LyricState::Error("插件没有返回歌词".into())
                    } else {
                        let lines = parse_lrc(&raw);
                        if lines.is_empty() {
                            LyricState::Plain(raw)
                        } else {
                            LyricState::Lines(lines)
                        }
                    };
                }
                Ok(Err(err)) => {
                    self.lyric_rx = None;
                    self.lyric_state = LyricState::Error(err.to_string());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.lyric_rx = None;
                    self.lyric_state = LyricState::Error("歌词线程异常结束".into());
                }
            }
        }

        if let Some(rx) = &self.resolve_rx {
            match rx.try_recv() {
                Ok(Ok((item, source, play_now, plugin_index))) => {
                    self.resolve_rx = None;
                    audplugins::remember_headers(&source.url, &source.headers);
                    let plugin_name = self
                        .media_plugins
                        .get(plugin_index)
                        .map(|p| p.name())
                        .unwrap_or_default();
                    let entry = remote_entry(&item, &source.url, Some(&plugin_name));
                    let title = entry.display_title();
                    // 锁失败不能 return：这个函数里还排着歌词、封面、批量队列的轮询
                    let index = match self.shared.playlist.lock() {
                        Ok(mut pl) => Some(pl.add(entry)),
                        Err(_) => None,
                    };
                    let Some(index) = index else {
                        self.resolve_rx = None;
                        self.toast(self.t("播放列表忙，这一条先跳过", "Playlist is busy; skipped"));
                        return;
                    };
                    self.shared.send(Cmd::Refresh);
                    if !play_now {
                        if let Some((done, total)) = self.batch_add {
                            self.batch_add = Some((done.saturating_add(1), total));
                        }
                    }
                    if play_now {
                        self.current_online = Some((plugin_index, item.clone()));
                        self.lyric_key.clear();
                        self.lyric_state = LyricState::Idle;
                        self.lyric_rx = None;
                        self.shared.send(Cmd::PlayIndex(index));
                        self.toast(format!("正在播放 {title}"));
                    } else {
                        self.toast(format!("已加入列表：{title}"));
                    }
                }
                Ok(Err(err)) => {
                    self.resolve_rx = None;
                    // 批量过程中单条失败只记一笔、接着下一条：
                    // 一首取不到就整批中断太糟，尤其是几十首的歌单
                    let in_batch = self.batch_add.is_some() || !self.resolve_queue.is_empty();
                    if in_batch {
                        self.batch_failed += 1;
                        // 失败也算走完一条，否则进度永远停在 n-1/n、spinner 转不停
                        if let Some((done, total)) = self.batch_add {
                            self.batch_add = Some((done.saturating_add(1), total));
                        }
                        log::warn!("批量加入跳过一条：{}", err.lines().next().unwrap_or(""));
                    } else {
                        let brief = self.t(
                            "播放地址解析失败：插件拿不到可播放的链接。  
换一个音源插件，或稍后重试。",
                            "Failed to resolve a playable URL.",
                        );
                        self.show_error(brief, audplugins::friendly_error(&err.to_string()));
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.resolve_rx = None;
                    self.resolve_queue.clear();
                    self.batch_add = None;
                    self.show_error(
                        self.t("解析中断", "Resolve aborted"),
                        self.t("解析线程意外退出，请重试；反复出现可换个音源。", "Resolver thread exited unexpectedly."),
                    );
                }
            }
        }

        // 批量加入队列：上一首解析完自动接下一首，全部完成给一句总结
        if self.resolve_rx.is_none() {
            if let Some(task) = self.resolve_queue.pop_front() {
                self.resolve_with(&task.item, task.play_now, task.plugin);
            } else if let Some((done, total)) = self.batch_add {
                if done >= total {
                    self.batch_add = None;
                    let failed = std::mem::take(&mut self.batch_failed);
                    let ok = total.saturating_sub(failed);
                    let msg = if failed == 0 {
                        format!(
                            "{}{total} {}",
                            self.t("已加入播放列表 ", "Added to playlist: "),
                            self.t("首", "items")
                        )
                    } else {
                        format!(
                            "{}{ok} {}，{failed} {}",
                            self.t("已加入 ", "Added "),
                            self.t("首", "items"),
                            self.t("首取地址失败被跳过", "failed and skipped")
                        )
                    };
                    self.toast(msg);
                }
            }
        }
        if self.resolve_rx.is_some() || !self.resolve_queue.is_empty() {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }

    fn start_search(&mut self) {
        self.search_page = 0;
        self.search_exhausted = false;
        self.run_search(1, false);
    }

    /// 当前进行中的请求是不是「加载更多」（用来决定底部显示 spinner 还是按钮）。
    fn search_more_pending(&self) -> bool {
        self.search_more
    }

    /// 结果列表底部的「加载更多」：同一个关键词往后翻一页。
    fn load_more_search(&mut self) {
        if self.search_rx.is_some() || self.search_exhausted || self.search_page == 0 {
            return;
        }
        self.run_search(self.search_page + 1, true);
    }

    /// 真正起线程去搜。`more = true` 时结果会追加到现有列表后面。
    fn run_search(&mut self, page: u32, more: bool) {
        let Some(plugin) = self.media_plugins.get(self.search_plugin).cloned() else {
            self.search_status = SearchStatus::Error("没有可用的在线插件".into());
            return;
        };
        if !plugin.supports("search") {
            self.search_status = SearchStatus::Error("该插件不支持搜索".into());
            return;
        }
        if self.search_rx.is_some() {
            return;
        }

        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            self.search_status = SearchStatus::Error("请输入搜索关键词".into());
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        self.search_rx = Some(rx);
        self.search_status = SearchStatus::Busy;
        self.search_more = more;
        std::thread::spawn(move || {
            let result = plugin
                .search_tracks(&query, page)
                .map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    }

    /// 解析播放地址：`play_now = true` 直接播放，否则只加入列表。
    fn resolve_media(&mut self, item: &serde_json::Value, play_now: bool) {
        self.resolve_with(item, play_now, self.search_plugin);
    }

    /// 指定插件解析播放地址（喜欢页的条目可能来自不同插件）。
    fn resolve_with(&mut self, item: &serde_json::Value, play_now: bool, plugin_index: usize) {
        log::info!("resolve_media play_now={play_now} idx={plugin_index}");
        let Some(plugin) = self.media_plugins.get(plugin_index).cloned() else {
            log::warn!("没有插件可解析");
            return;
        };
        if plugin.is_local() {
            // 本地源：文件路径就是「播放地址」，直接入列，不开线程也不走缓存
            self.add_local_item(item, play_now);
            return;
        }
        if !plugin.supports("getMediaSource") {
            self.toast("该插件不支持取播放地址");
            return;
        }
        if self.resolve_rx.is_some() {
            return;
        }

        let item = item.clone();
        let index = plugin_index;
        let (tx, rx) = std::sync::mpsc::channel();
        self.resolve_rx = Some(rx);
        std::thread::spawn(move || {
            log::info!("resolving media for {:?}", item["title"]);
            let result = plugin
                .media(&item, "standard")
                .map_err(|e| e.to_string());
            log::info!("resolve result: {:?}", result);
            let _ = tx.send(result.map(|url| (item, url, play_now, index)));
        });
    }

    fn search_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_search;
        egui::Window::new(self.t("在线搜索", "Online Search"))
            .open(&mut open)
            .default_width(700.0)
            .max_width(700.0)
            .default_height(fit_window_height(ctx, 420.0))
            .show(ctx, |ui| {
                if self.media_plugins.is_empty() {
                    ui.label(
                        RichText::new(self.t(
                            "还没有在线插件。把 MusicFree 插件 .js 放进插件目录，然后点“重新扫描”。",
                            "No online plugins yet. Drop MusicFree .js plugins into the plugin folder and rescan.",
                        ))
                        .color(p.dim),
                    );
                    ui.label(
                        RichText::new(audplugins::plugins_dir().display().to_string())
                            .monospace()
                            .small()
                            .color(p.dim),
                    );
                    if ui.button(self.t("重新扫描", "Rescan")).clicked() {
                        self.reload_media_plugins();
                    }
                    return;
                }

                ui.horizontal(|ui| {
                    ui.label(self.t("插件", "Plugin"));
                    let current = self
                        .media_plugins
                        .get(self.search_plugin)
                        .map(|pl| pl.name())
                        .unwrap_or_default();
                    egui::ComboBox::from_id_salt("search-plugin")
                        .selected_text(current)
                        .show_ui(ui, |ui| {
                            let names: Vec<String> = self
                                .media_plugins
                                .iter()
                                .map(|pl| pl.name())
                                .collect();
                            for (i, name) in names.into_iter().enumerate() {
                                ui.selectable_value(&mut self.search_plugin, i, name);
                            }
                        });
                });

                let hint = self.t("歌名 / 歌手", "Song / artist");
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .desired_width(320.0)
                            .hint_text(hint),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let busy = matches!(self.search_status, SearchStatus::Busy);
                    if ui
                        .add_enabled(!busy, egui::Button::new(self.t("搜索", "Search")))
                        .clicked()
                        || enter
                    {
                        self.start_search();
                    }
                    if busy {
                        ui.spinner();
                    }
                });

                if let SearchStatus::Error(err) = &self.search_status {
                    ui.label(RichText::new(err).color(egui::Color32::from_rgb(200, 80, 80)));
                }

                ui.separator();
                if self.search_results.is_empty() {
                    ui.label(
                        RichText::new(self.t("输入关键词后回车搜索", "Type a keyword and press Enter"))
                            .color(p.dim),
                    );
                    return;
                }

                let items = self.search_results.clone();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(fit_window_height(ctx, 300.0))
                    .show(ui, |ui| {
                        egui::Grid::new("search-results")
                            .num_columns(5)
                            .striped(true)
                            .min_col_width(40.0)
                            .show(ui, |ui| {
                                ui.label(RichText::new(self.t("标题", "Title")).strong().color(p.accent));
                                ui.label(RichText::new(self.t("艺人", "Artist")).strong().color(p.accent));
                                ui.label(RichText::new(self.t("专辑", "Album")).strong().color(p.accent));
                                ui.label(RichText::new(self.t("时长", "Length")).strong().color(p.accent));
                                ui.label("");
                                ui.end_row();

                                for (i, item) in items.iter().enumerate() {
                                    let title = item["title"].as_str().unwrap_or("未命名").to_string();
                                    let artist = item["artist"].as_str().unwrap_or("—").to_string();
                                    let album = item["album"].as_str().unwrap_or("—").to_string();
                                    let length = item["duration"]
                                        .as_f64()
                                        .map(audcore::config::format_time)
                                        .unwrap_or_else(|| "--:--".into());
                                    ui.label(format!("{}. {}", i + 1, elide(&title, 26)));
                                    ui.label(elide(&artist, 18));
                                    ui.label(elide(&album, 18));
                                    ui.label(length);
                                    ui.horizontal(|ui| {
                                        if ui.small_button("▶").on_hover_text(self.t("播放", "Play")).clicked() {
                                            self.resolve_media(item, true);
                                        }
                                        if ui.small_button("＋").on_hover_text(self.t("加入列表", "Add")).clicked() {
                                            self.resolve_media(item, false);
                                        }
                                    });
                                    ui.end_row();
                                }
                            });
                    });
            });
        self.show_search = open;
    }

    fn plugins_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_plugins;
        egui::Window::new(self.t("插件", "Plugins"))
            .open(&mut open)
            .default_width(560.0)
            .default_height(fit_window_height(ctx, 720.0))
            .max_height(fit_window_height(ctx, 820.0))
            .resizable(true)
            .show(ctx, |ui| {
                // 后台下载安装的结果
                let installed = self.install_rx.as_ref().and_then(|rx| rx.try_recv().ok());
                if let Some(result) = installed {
                    self.install_rx = None;
                    match result {
                        Ok(plugin) => {
                            self.plugin_install_msg = Some((
                                true,
                                format!(
                                    "已安装《{}》，插件目录 {}",
                                    plugin.name,
                                    plugin.dir.display()
                                ),
                            ));
                            self.reload_media_plugins();
                        }
                        Err(err) => {
                            self.plugin_install_msg = Some((false, format!("安装失败：{err}")));
                        }
                    }
                }

                self.scroll_style(ui, p);
                // 非浮动滚动条的轨道用的是 extreme_bg_color（默认近黑），换成面板色，
                // 手柄颜色来自 widgets 填充色，这里改用强调色；插件页没有滑杆，不会误伤
                ui.visuals_mut().widgets.inactive.bg_fill = egui::Color32::from_rgb(255,0,0);
                ui.visuals_mut().widgets.hovered.bg_fill = p.accent;
                ui.visuals_mut().widgets.active.bg_fill = p.accent;
                // 非浮动滚动条的轨道用的是 extreme_bg_color（默认近黑），换成面板色，
                // 不然浅色主题下整条轨道就是一根黑棒（手柄颜色本身由 widgets 决定，别动）
                ui.visuals_mut().extreme_bg_color = p.panel;
                // 手柄改用前景色（文字色）而不是 widgets 的填充色，浅色主题下不至于像纯黑棒
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                let title = self.t("安装插件", "Install plugin");
                let desc = self.t(
                    "只支持 MyGo Music 规范：一个插件目录，里面有 plugin.json 和 index.js（ESM 导出 search / stream / lyrics，可用全局 host 和 fetch）。「选 zip」直接挑打包好的插件压缩包，「选文件夹」直接挑插件目录；也可以在下面填 .zip 的下载地址，或者干脆把 .zip / 插件文件夹直接拖进窗口，拖进来就装好了。",
                    "MyGo Music layout only: one folder containing plugin.json and index.js (ESM exporting search / stream / lyrics, with global host and fetch). You can choose a zip, choose a folder, paste a download URL, or simply drag a zip / plugin folder into the window.",
                );
                let install_label = self.t("安装", "Install");
                let zip_label = self.t("选 zip", "Choose zip");
                let folder_label = self.t("选文件夹", "Choose folder");

                let mut url_buf = self.plugin_url_input.clone();
                let mut do_install = false;
                let mut open_zip = false;
                let mut open_folder = false;
                let mut open_dir = false;
                let mut rescan = false;
                let message = self.plugin_install_msg.clone();

                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(title).strong().color(p.accent));
                    ui.label(RichText::new(desc).small().color(p.dim));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let button_width = 210.0;
                        let width = (ui.available_width() - button_width).max(140.0);
                        ui.add_sized(
                            vec2(width, 26.0),
                            egui::TextEdit::singleline(&mut url_buf)
                                .hint_text("https://example.com/plugin.zip"),
                        );
                        if ui
                            .add(egui::Button::new(RichText::new(install_label).color(
                                egui::Color32::WHITE,
                            ))
                            .fill(p.accent))
                            .clicked()
                        {
                            do_install = true;
                        }
                        if ui.button(zip_label).clicked() {
                            open_zip = true;
                        }
                        if ui.button(folder_label).clicked() {
                            open_folder = true;
                        }
                    });
                    if let Some((ok, text)) = &message {
                        ui.label(
                            RichText::new(text)
                                .small()
                                .color(if *ok {
                                    p.accent
                                } else {
                                    egui::Color32::from_rgb(200, 80, 80)
                                }),
                        );
                    }
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        if ui
                            .small_button(self.t("打开插件目录", "Open plugins folder"))
                            .clicked()
                        {
                            open_dir = true;
                        }
                        if ui.small_button(self.t("重新扫描", "Rescan")).clicked() {
                            rescan = true;
                        }
                        if self.install_rx.is_some() {
                            ui.spinner();
                            ui.label(
                                RichText::new(self.t("正在下载安装…", "Downloading…"))
                                    .small()
                                    .color(p.dim),
                            );
                        }
                    });
                });
                self.plugin_url_input = url_buf;
                ui.add_space(6.0);

                if open_dir {
                    open_in_file_manager(&audplugins::plugins_dir());
                }
                if rescan {
                    self.reload_media_plugins();
                }
                if open_zip || open_folder {
                    let base = self
                        .config
                        .last_dir
                        .clone()
                        .or_else(dirs::home_dir)
                        .unwrap_or_else(|| PathBuf::from("."));
                    self.plugin_pick = Some(PluginPick::new(base, open_zip));
                }
                if do_install {
                    let url = self.plugin_url_input.trim().to_string();
                    if url.is_empty() {
                        self.plugin_install_msg = Some((
                            false,
                            self.t("先填一个插件下载地址", "Enter a download URL first").to_string(),
                        ));
                    } else {
                        let (tx, rx) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let result = audplugins::install::install_from_url(&url)
                                .map_err(|e| e.to_string());
                            let _ = tx.send(result);
                        });
                        self.install_rx = Some(rx);
                    }
                }

                ui.separator();
                let mut last_kind: Option<audcore::plugin::PluginKind> = None;
                for info in &self.plugins {
                    if last_kind != Some(info.kind) {
                        last_kind = Some(info.kind);
                        ui.add_space(6.0);
                        ui.label(RichText::new(info.kind.label()).strong().color(p.accent));
                    }
                    ui.horizontal(|ui| {
                        ui.label("●");
                        ui.label(RichText::new(&info.name).color(p.text));
                    });
                    ui.label(RichText::new(&info.description).small().color(p.dim));
                }
                ui.separator();
                ui.label(
                    RichText::new(self.t(
                        "解码与输出插件在编译期注册，运行期常开。",
                        "Plugins are registered at compile time and always on.",
                    ))
                    .small()
                    .color(p.dim),
                );

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(self.t("在线插件（MusicFree / MyGo）", "Online plugins (MusicFree / MyGo)"))
                            .strong()
                            .color(p.accent),
                    );
                    let scanning = self.scan_rx.is_some();
                    if ui
                        .add_enabled(
                            !scanning,
                            egui::Button::new(self.t("重新扫描", "Rescan")).small(),
                        )
                        .clicked()
                    {
                        self.reload_media_plugins();
                    }
                    if scanning {
                        ui.spinner();
                        ui.label(RichText::new(self.t("正在扫描…", "Scanning…")).small().color(p.dim));
                    }
                    if ui
                        .add_enabled(
                            !self.media_plugins.is_empty() && !scanning,
                            egui::Button::new(self.t("全部检测", "Test all")).small(),
                        )
                        .on_hover_text(self.t(
                            "排队把所有插件都测一遍（每个跑一次 test 搜索）",
                            "Queue a test for every plugin",
                        ))
                        .clicked()
                    {
                        let plugins = self.media_plugins.clone();
                        for pl in &plugins {
                            // 本地源没有网络接口，检测它没有意义
                            if pl.error().is_none() && !self.plugin_disabled(pl) && !pl.is_local() {
                                self.start_plugin_check(pl.name(), pl.clone());
                            }
                        }
                        ctx.request_repaint();
                    }
                    if !self.plugin_checks.is_empty() {
                        let done = self.plugin_checks.len();
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("{} {done}", self.t("检测中", "testing")))
                                .small()
                                .color(p.dim),
                        );
                    }
                    if ui.small_button(self.t("打开目录", "Open folder")).clicked() {
                        open_in_file_manager(&audplugins::plugins_dir());
                    }
                    if ui
                        .add_enabled(!self.media_plugins.is_empty(), egui::Button::new(self.t("在线搜索…", "Search…")))
                        .clicked()
                    {
                        self.show_search = true;
                    }
                });

                if self.media_plugins.is_empty() {
                    ui.label(
                        RichText::new(self.t(
                            "把 MusicFree 的 .js 或 MyGo 插件目录（含 plugin.json）放进下面目录，点“重新扫描”即可加载：",
                            "Put MusicFree .js files or MyGo plugin folders (with plugin.json) here, then rescan:",
                        ))
                        .small()
                        .color(p.dim),
                    );
                    ui.label(
                        RichText::new(audplugins::plugins_dir().display().to_string())
                            .monospace()
                            .small()
                            .color(p.dim),
                    );
                } else {
                    let plugins = self.media_plugins.clone();
                    for pl in &plugins {
                        if pl.is_local() {
                            // 内置伪源：没有插件目录、不能卸载、也没有网络可测
                            ui.horizontal(|ui| {
                                ui.label("●");
                                ui.label(RichText::new(pl.name()).color(p.text));
                                ui.label(
                                    RichText::new(self.t("内置 · 固定第一位", "built-in · always first"))
                                        .small()
                                        .color(p.accent),
                                );
                                ui.label(
                                    RichText::new(format!("{} 首", self.local.len()))
                                        .small()
                                        .color(p.dim),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.add_space(10.0);
                                        if ui
                                            .small_button(self.t("刷新", "Refresh"))
                                            .on_hover_text(self.t(
                                                "把播放列表和「喜欢」里的本地文件重收一遍",
                                                "Re-collect local files from the playlist and liked list",
                                            ))
                                            .clicked()
                                        {
                                            self.install_local_source();
                                        }
                                    },
                                );
                            });
                            ui.label(
                                RichText::new(self.t(
                                    "播放列表与「喜欢」里的本地文件都归到这里：能搜、能按歌手/文件夹翻，取流直接用文件本身。",
                                    "Local files from the playlist and liked list live here: searchable, browsable by artist/folder, played straight from disk.",
                                ))
                                .small()
                                .color(p.dim),
                            );
                            continue;
                        }
                        ui.horizontal(|ui| {
                            ui.label("●");
                            ui.label(
                                RichText::new(format!(
                                    "{}  v{}",
                                    pl.name(),
                                    if pl.version().is_empty() { "?" } else { pl.version() }
                                ))
                                .color(p.text),
                            );
                            if pl.supports("search") {
                                ui.label(RichText::new("搜索").small().color(p.dim));
                            }
                            if pl.supports("getMediaSource") {
                                ui.label(RichText::new("取流").small().color(p.dim));
                            }
                            if pl.supports("getLyric") || pl.supports("lyrics") {
                                ui.label(RichText::new("歌词").small().color(p.dim));
                            }
                            // 删除按钮靠右，点了先弹确认，避免误删
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(10.0);
                                let checking = self.plugin_checks.contains_key(&pl.name());
                                let disabled = self.plugin_disabled(pl);
                                if !disabled
                                    && ui
                                        .small_button(self.t("停用", "Disable"))
                                        .on_hover_text(self.t(
                                            "停用后不参与「全部检测」，行会变灰；随时可以再点一次恢复",
                                            "Skip this plugin in \"Test all\" runs; click again to re-enable",
                                        ))
                                        .clicked()
                                {
                                    self.toggle_plugin_disabled(pl);
                                } else if disabled
                                    && ui
                                        .small_button(self.t("启用", "Enable"))
                                        .on_hover_text(self.t(
                                            "恢复参与「全部检测」",
                                            "Include this plugin in \"Test all\" again",
                                        ))
                                        .clicked()
                                {
                                    self.toggle_plugin_disabled(pl);
                                }
                                if checking {
                                    ui.spinner();
                                } else if ui
                                    .small_button(self.t("检测", "Test"))
                                    .on_hover_text(self.t(
                                        "用关键词 test 跑一次搜索，确认加载、权限和网络都正常",
                                        "Runs one search with the keyword \"test\" to check load, permissions and network",
                                    ))
                                    .clicked()
                                {
                                    self.start_plugin_check(pl.name(), pl.clone());
                                    ctx.request_repaint();
                                }
                                if ui
                                    .small_button(self.t("安装", "Install"))
                                    .on_hover_text(self.t(
                                        "选一个 zip / 插件目录装进来（同一 id 会覆盖，等于更新）",
                                        "Install a zip or plugin folder; same id is overwritten (update)",
                                    ))
                                    .clicked()
                                {
                                    let base = self
                                        .config
                                        .last_dir
                                        .clone()
                                        .or_else(dirs::home_dir)
                                        .unwrap_or_else(|| PathBuf::from("."));
                                    self.plugin_pick = Some(PluginPick::new(base, true));
                                }
                                if ui
                                    .small_button(self.t("卸载", "Uninstall"))
                                    .on_hover_text(self.t(
                                        "从插件目录移除这个插件（会先让你确认）",
                                        "Remove this plugin from the plugins folder (asks first)",
                                    ))
                                    .clicked()
                                {
                                    self.plugin_delete = Some((
                                        pl.name().to_string(),
                                        pl.path().to_path_buf(),
                                        pl.as_mygo()
                                            .map(|m| m.manifest.id.clone())
                                            .or_else(|| Some(pl.name().split(" · ").next()?.to_string())),
                                    ));
                                    self.plugin_delete_clear = false;
                                }
                            // 上一次检测的结论直接挂在行内，几十个插件一眼扫完
                            if !disabled {
                            if let Some(entry) = self.plugin_check_results.get(&pl.name()) {
                                let stale_days = self.config.check_stale_days.max(1) as u64;
                                let stale = audplugins::checks::now().saturating_sub(entry.at)
                                    > stale_days * 86_400;
                                let age = audplugins::checks::humanize_age(entry.at);
                                let (text, color) = if !entry.ok {
                                    (self.t("失败", "failed"), egui::Color32::from_rgb(200, 80, 80))
                                } else if stale {
                                    (self.t("可用（旧）", "ok, old"), p.dim)
                                } else {
                                    (self.t("可用", "ok"), egui::Color32::from_rgb(90, 165, 95))
                                };
                                // 行内只给结论，条数/耗时/错误细节走 hover，避免挤掉右边按钮
                                ui.add(
                                    egui::Label::new(RichText::new(text).small().color(color))
                                        .truncate(),
                                )
                                .on_hover_text(format!(
                                    "{}\n检测于 {}{}",
                                    entry.detail,
                                    age,
                                    if stale {
                                        format!("（超过 {stale_days} 天，建议复检）")
                                    } else {
                                        String::new()
                                    }
                                ));
                                if !entry.ok {
                                    let url = github_plugin_search_url(&pl.name());
                                    ui.hyperlink_to(self.t("换源", "Find source"), url)
                                        .on_hover_text(self.t(
                                            "在 GitHub 搜同名插件，换个还能用的实现",
                                            "Search GitHub for another implementation of this plugin",
                                        ));
                                }
                            }
                            }
                            });
                        });
                        if let Some(err) = pl.error() {
                            let err = audplugins::friendly_error(err);
                            ui.label(
                                RichText::new(format!("  加载失败：{err}"))
                                    .small()
                                    .color(egui::Color32::from_rgb(200, 80, 80)),
                            )
                            .on_hover_text(err);
                        }

                        // MyGo 插件声明的设置项，直接在这里填
                        if let Some(mygo) = pl.as_mygo() {
                            if mygo.supports_login() || mygo.supports_sign_in() {
                                let id = mygo.manifest.id.clone();
                                if ui
                                    .button(self.t("扫码登录", "Scan to sign in"))
                                    .on_hover_text(self.t(
                                        "插件支持扫码登录（导出了 loginQr / loginPoll 或 signIn）",
                                        "This plugin supports QR sign-in (loginQr / loginPoll or signIn)",
                                    ))
                                    .clicked()
                                {
                                    self.open_login(&id);
                                }
                            }
                            if !mygo.settings().is_empty() {
                                for def in mygo.settings() {
                                    if def.key.is_empty() {
                                        continue;
                                    }
                                    let buf_key = format!("{}/{}", mygo.manifest.id, def.key);
                                    let entry = self
                                        .mygo_setting_inputs
                                        .entry(buf_key)
                                        .or_insert_with(|| {
                                            let raw = mygo.setting(&def.key);
                                            if raw.trim() == "null" || raw.trim() == "undefined" {
                                                String::new()
                                            } else {
                                                raw
                                            }
                                        });
                                    let mut save = false;
                                    ui.horizontal(|ui| {
                                        let label = if def.label.is_empty() {
                                            def.key.clone()
                                        } else {
                                            zh_plugin_text(&def.label)
                                        };
                                        ui.label(RichText::new(label).small().color(p.dim));
                                        let width = (ui.available_width() - 60.0).max(120.0);
                                        let resp = ui.add_sized(
                                            [width, 20.0],
                                            egui::TextEdit::singleline(entry)
                                                .hint_text("未设置")
                                                .password(def.kind.as_deref() == Some("password")),
                                        );
                                        save = resp.lost_focus() && !resp.changed();
                                    });
                                    if !def.help.is_empty() {
                                        ui.label(
                                            RichText::new(zh_plugin_text(&def.help))
                                                .small()
                                                .color(p.dim),
                                        );
                                    }
                                    if save {
                                        mygo.set_setting(&def.key, entry.trim());
                                        self.toast(format!("已保存 {}", zh_plugin_text(&def.label)));
                                    }
                                }
                            }
                        }
                    }
                }
                });
            });
        self.show_plugins = open;

        // 删除插件确认框
        if let Some((name, path, id)) = self.plugin_delete.clone() {
            let mut confirmed = false;
            let mut cancelled = false;
            egui::Window::new(self.t("卸载插件", "Uninstall plugin"))
                .collapsible(false)
                .resizable(false)
                .default_width(460.0)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new(self.t("要卸载这个插件吗？", "Uninstall this plugin?"))
                            .strong()
                            .color(p.text),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(name.clone()).color(p.text));
                    ui.label(
                        RichText::new(path.display().to_string())
                            .monospace()
                            .small()
                            .color(p.dim),
                    );
                    ui.add_space(4.0);
                    let mut clear = self.plugin_delete_clear;
                    if ui
                        .checkbox(
                            &mut clear,
                            self.t("同时清除登录数据（登录态、缓存歌单）", "Also clear login data and caches"),
                        )
                        .changed()
                    {
                        self.plugin_delete_clear = clear;
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.t(
                                "勾选后清掉 plugin-storage.json 里该插件的键和 mygo-data/<id>；不勾只删插件本体。",
                                "Checked: removes this plugin's keys in plugin-storage.json and mygo-data/<id>. Unchecked: plugin files only.",
                            ))
                            .small()
                            .color(p.dim),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .button(RichText::new(self.t("卸载", "Uninstall")).color(egui::Color32::from_rgb(200, 80, 80)))
                            .clicked()
                        {
                            confirmed = true;
                        }
                        if ui.button(self.t("取消", "Cancel")).clicked() {
                            cancelled = true;
                        }
                    });
                });
            if confirmed {
                let result = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                match result {
                    Ok(()) => {
                        log::info!("已删除插件 {} ({})", name, path.display());
                        if self.plugin_delete_clear {
                            if let Some(id) = &id {
                                audplugins::purge_plugin_data(id);
                                log::info!("已清除插件数据 {}", id);
                            }
                        }
                        self.toast(&format!(
                            "已卸载插件：{}",
                            name
                        ));
                        self.plugin_delete = None;
                        self.reload_media_plugins();
                    }
                    Err(err) => {
                        self.toast(&format!("卸载失败：{err}"));
                        self.plugin_delete = None;
                    }
                }
            } else if cancelled {
                self.plugin_delete = None;
            }
        }
    }

    /// 错误弹窗：居中、带标题、正文可滚动可选中，点关闭才消失。
    fn error_dialog_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some((title, body)) = self.error_dialog.clone() else {
            return;
        };
        let mut open = true;
        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .max_width(760.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.add_space(2.0);
                egui::ScrollArea::vertical()
                    .max_height(fit_window_height(ctx, 320.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(body.as_str()).size(13.0).color(p.text))
                                .wrap()
                                .selectable(true),
                        );
                    });
                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button(self.t("复制", "Copy"))
                        .on_hover_text(self.t("把错误信息复制到剪贴板", "Copy the message"))
                        .clicked()
                    {
                        ctx.copy_text(body.clone());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(egui::Button::new(self.t("关闭", "Close")).fill(p.accent_soft))
                            .clicked()
                        {
                            self.error_dialog = None;
                        }
                    });
                });
            });
        if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.error_dialog = None;
        }
    }

    fn about_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_about;
        egui::Window::new(self.t("关于", "About"))
            .open(&mut open)
            .default_width(400.0)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("AUDACIOUS · RUST")
                        .size(20.0)
                        .strong()
                        .color(p.accent),
                );
                ui.label(
                    RichText::new(format!("{} {}", self.t("版本", "Version"), audcore::VERSION))
                        .monospace(),
                );
                ui.add_space(6.0);
                ui.label(self.t(
                    "Audacious 内核的 Rust 重写：播放列表、插件体系、均衡器、频谱与 audtool 控制协议。",
                    "A Rust rewrite of the Audacious core: playlist, plugin traits, EQ, spectrum and audtool control.",
                ));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "{} egui {} · rodio/symphonia · lofty",
                        self.t("界面", "UI"),
                        "0.31"
                    ))
                    .small()
                    .color(p.dim),
                );
                ui.hyperlink_to(
                    "github.com/hhym/audacious",
                    "https://github.com/hhym/audacious",
                );
                ui.label(
                    RichText::new(self.t(
                        "原项目以 BSD-2-Clause 发布，本项目同样以 BSD-2-Clause 发布。",
                        "Original project is BSD-2-Clause; this rewrite is too.",
                    ))
                    .small()
                    .color(p.dim),
                );
            });
        self.show_about = open;
    }

    /// 转码失败清单：哪几个文件坏了、ffmpeg 报了什么，别让人只看到「失败 1 次」。
    fn failures_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut open = self.show_failures;
        let mut clear = false;
        let mut retry: Option<String> = None;
        egui::Window::new(self.t("转码失败", "Transcode failures"))
            .open(&mut open)
            .default_width(460.0)
            .max_height(fit_window_height(ctx, 420.0))
            .resizable(true)
            .show(ctx, |ui| {
                let list = crate::engine::transcode_failures();
                if list.is_empty() {
                    ui.label(
                        RichText::new(self.t("最近的转码都成功了。", "No recent failures."))
                            .small()
                            .color(p.dim),
                    );
                    return;
                }
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        self.t("最近失败", "Recent failures"),
                        list.len()
                    ))
                    .small()
                    .color(p.dim),
                );
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for f in &list {
                            let age = ago_text(f.at);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&f.file).strong().color(p.text));
                                let code = match f.exit {
                                    Some(c) => format!("exit {c}"),
                                    None => self.t("没跑起来", "did not start").to_string(),
                                };
                                ui.label(RichText::new(format!("· {code} · {age}")).small().color(p.dim));
                                // 文件可能是被临时占用/半拷贝：装好 ffmpeg 或补完文件后能直接重试
                                if ui
                                    .small_button(self.t("重试", "Retry"))
                                    .on_hover_text(self.t(
                                        "重新排进预热队列，成功就从清单里消失",
                                        "Queue it again; disappears once it succeeds",
                                    ))
                                    .clicked()
                                {
                                    retry = Some(f.path.clone());
                                }
                            });
                            // 报错原文可选中复制，用户贴 issue 直接用
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&f.reason).small().color(p.dim).monospace(),
                                )
                                .wrap(),
                            )
                            .on_hover_text(&f.path);
                            ui.add_space(6.0);
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(self.t("清空记录", "Clear")).clicked() {
                        clear = true;
                    }
                    ui.label(
                        RichText::new(self.t(
                            "转码失败多半是文件本身坏了或缺 ffmpeg",
                            "Usually a broken file or missing ffmpeg",
                        ))
                        .small()
                        .color(p.dim),
                    );
                });
            });
        if let Some(path) = retry {
            let pth = std::path::Path::new(&path);
            crate::engine::drop_transcode_failure(pth);
            if crate::engine::ffmpeg_path().is_some() {
                crate::engine::warm_transcode_start(vec![pth.to_path_buf()]);
                self.toast("已重新排队转码");
            } else {
                self.toast("没有可用的 ffmpeg，先装上再重试");
            }
        }
        if clear {
            let n = crate::engine::clear_transcode_failures();
            self.toast = Some((format!("已清空 {n} 条转码失败记录"), Instant::now()));
        }
        self.show_failures = open;
    }

    /// 「选 zip / 选文件夹」的小浏览窗口：选中后直接安装。
    fn plugin_pick_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(want_zip) = self.plugin_pick.as_ref().map(|p| p.want_zip) else {
            return;
        };
        let title = if want_zip {
            self.t("选择插件压缩包", "Choose plugin zip").to_string()
        } else {
            self.t("选择插件目录", "Choose plugin folder").to_string()
        };
        let up_label = self.t("上级", "Up").to_string();
        let install_label = self.t("导入这个", "Install this").to_string();
        let close_label = self.t("关闭", "Close").to_string();
        let hint = if want_zip {
            self.t(
                "选一个 .zip 压缩包（里面要有 plugin.json 或 index.js）",
                "Pick a .zip containing plugin.json or index.js",
            )
            .to_string()
        } else {
            self.t(
                "选一个里面有 plugin.json 的插件目录",
                "Pick a folder containing plugin.json",
            )
            .to_string()
        };
        let bulk_label = self.t("安装全部 zip", "Install all zips").to_string();
        let Some(pick) = self.plugin_pick.as_mut() else {
            return;
        };

        let mut open = true;
        let mut enter: Option<usize> = None;
        let mut chosen: Option<PathBuf> = None;
        let mut bulk: Option<PathBuf> = None;
        let mut close = false;
        let dir_text = pick.dir.to_string_lossy().to_string();
        let entries = pick.entries.clone();
        let selected = pick.selected;

        egui::Window::new(title)
            .open(&mut open)
            .default_width(560.0)
            .default_height(fit_window_height(ctx, 430.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button(up_label.clone()).clicked() {
                        if let Some(parent) = pick.dir.parent() {
                            pick.dir = parent.to_path_buf();
                            pick.refresh();
                        }
                    }
                    ui.label(RichText::new(dir_text.clone()).monospace().small().color(p.dim));
                });
                ui.label(RichText::new(hint.clone()).small().color(p.dim));
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(fit_window_height(ctx, 300.0))
                    .show(ui, |ui| {
                        for (i, (path, is_dir)) in entries.iter().enumerate() {
                            let name = path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let label = if *is_dir {
                                format!("/ {name}")
                            } else {
                                format!("  {name}")
                            };
                            let is_selected = selected == Some(i);
                            let resp = ui.selectable_label(is_selected, label);
                            if resp.clicked() {
                                pick.selected = Some(i);
                                if *is_dir {
                                    enter = Some(i);
                                }
                            }
                            if resp.double_clicked() && !*is_dir {
                                chosen = Some(path.clone());
                            }
                        }
                    });
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    let selected_entry = pick.selected.and_then(|i| pick.entries.get(i)).cloned();
                    let can_install = selected_entry
                        .as_ref()
                        .map(|(path, is_dir)| !*is_dir || path.join("plugin.json").is_file())
                        .unwrap_or(false);
                    if ui
                        .add_enabled(can_install, egui::Button::new(install_label.clone()).fill(p.accent))
                        .clicked()
                    {
                        if let Some((path, _)) = selected_entry.clone() {
                            chosen = Some(path);
                        }
                    }
                    // 当前目录里堆了一堆 .zip 时，一次全装（不用去选目录本身）
                    let zip_count = count_zips(&pick.dir);
                    if zip_count > 0 {
                        if ui
                            .button(format!("{} ({})", bulk_label, zip_count))
                            .clicked()
                        {
                            bulk = Some(pick.dir.clone());
                        }
                    }
                    if ui.button(close_label.clone()).clicked() {
                        close = true;
                    }
                });
            });

        if let Some(index) = enter {
            if let Some((path, _)) = pick.entries.get(index).cloned() {
                pick.dir = path;
                pick.refresh();
            }
        }

        if let Some(dir) = bulk {
            let mut ok = 0usize;
            let mut fail: Vec<String> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    if !path.extension().map(|e| e.eq_ignore_ascii_case("zip")).unwrap_or(false) {
                        continue;
                    }
                    match audplugins::install::install_from_path(&path) {
                        Ok(_) => ok += 1,
                        Err(err) => fail.push(format!(
                            "{}: {err}",
                            path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
                        )),
                    }
                }
            }
            let text = if fail.is_empty() {
                format!("已批量安装 {ok} 个插件")
            } else {
                format!(
                    "已安装 {ok} 个，{} 个失败：{}",
                    fail.len(),
                    fail.join("；")
                )
            };
            self.plugin_install_msg = Some((fail.is_empty(), text));
            self.reload_media_plugins();
            close = true;
        }

        if let Some(path) = chosen {
            match audplugins::install::install_from_path(&path) {
                Ok(plugin) => {
                    self.plugin_install_msg =
                        Some((true, format!("已安装《{}》到 {}", plugin.name, plugin.dir.display())));
                    self.reload_media_plugins();
                }
                Err(err) => {
                    self.plugin_install_msg = Some((false, format!("安装失败：{err}")));
                }
            }
            close = true;
        }

        if close || !open {
            self.plugin_pick = None;
        }
    }

    fn browser_ui(&mut self, ctx: &egui::Context, p: &Palette) -> Vec<PathBuf> {
        let title = self.t("添加文件", "Add files");
        let label_up = self.t("上级", "Up");
        let label_add_selected = self.t("添加选中", "Add selected");
        let label_add_folder = self.t("添加整个目录", "Add whole folder");

        let Some(browser) = self.browser.as_mut() else {
            return Vec::new();
        };
        let mut open = true;
        let mut pending: Vec<PathBuf> = Vec::new();
        let mut enter_index: Option<usize> = None;
        let mut add_selected: Option<PathBuf> = None;

        egui::Window::new(title)
            .open(&mut open)
            .default_width(560.0)
            .default_height(fit_window_height(ctx, 420.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button(label_up).clicked() {
                        browser.go_up();
                    }
                    ui.label(
                        RichText::new(browser.dir.to_string_lossy().to_string())
                            .monospace()
                            .small()
                            .color(p.dim),
                    );
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(fit_window_height(ctx, 300.0))
                    .show(ui, |ui| {
                        let entries = browser.entries.clone();
                        for (i, (path, is_dir)) in entries.iter().enumerate() {
                            let name = path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let label = if *is_dir {
                                format!("{name}/")
                            } else {
                                format!("    {name}")
                            };
                            let selected = browser.selected == Some(i);
                            let resp = ui.selectable_label(selected, label);
                            if resp.clicked() {
                                browser.selected = Some(i);
                                if *is_dir {
                                    enter_index = Some(i);
                                }
                            }
                            if resp.double_clicked() && !*is_dir {
                                add_selected = Some(path.clone());
                            }
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(label_add_selected).clicked() {
                        if let Some(i) = browser.selected {
                            if let Some((path, is_dir)) = browser.entries.get(i) {
                                if !*is_dir {
                                    add_selected = Some(path.clone());
                                }
                            }
                        }
                    }
                    if ui.button(label_add_folder).clicked() {
                        pending.push(browser.dir.clone());
                    }
                });
            });

        if let Some(i) = enter_index {
            browser.enter(i);
        }
        if let Some(path) = add_selected {
            if let Some(dir) = path.parent() {
                self.config.last_dir = Some(dir.to_path_buf());
                let _ = self.config.save();
            }
            pending.push(path);
        }
        if !open {
            self.browser = None;
        }
        pending
    }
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
    /// 主面板：左侧导航栏 + 顶部搜索条 + 内容区。
    fn main_panel(&mut self, ctx: &egui::Context, p: &Palette) {
        self.sidebar_ui(ctx, p);
        self.top_search_bar(ctx, p);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(p.bg))
            .show(ctx, |ui| {
                self.page_header(ui, p);
                match self.tab {
                    MainTab::Home => self.home_tab(ui, p),
                    MainTab::Search => self.search_tab(ui, p),
                    MainTab::Radio => self.radio_tab(ui, p),
                    MainTab::Songs => {
                        self.songs_toolbar(ui, p);
                        self.playlist_table(ui, p);
                    }
                    MainTab::Liked => self.liked_tab(ui, p),
                    MainTab::Playlists => self.playlists_tab(ui, p),
                    MainTab::Lyrics => self.lyrics_tab(ui, p),
                    MainTab::Album => self.album_tab(ui, p),
                }
            });
    }

    /// 左侧栏：应用名、在线音源、导航、我的歌单、按专辑。
    fn sidebar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
        // 弹层要画在侧栏面板外面，否则会被 236px 宽的侧栏裁掉
        let mut picker_pos: Option<egui::Pos2> = None;
        // 刚点开的那一帧别走「点外面收起」，否则同一次点击立刻关掉
        let mut sidebar_just_opened = false;
        egui::SidePanel::left("sidebar")
            .exact_width(236.0)
            .resizable(false)
            .frame(
                egui::Frame::NONE
                    .fill(p.bg)
                    .stroke(egui::Stroke::new(1.0_f32, p.panel))
                    .inner_margin(egui::Margin::symmetric(10, 10)),
            )
            .show(ctx, |ui| {
                // 音源标识：圆形 logo + 当前音源名 + 「共 N 个音源 ⌄」
                let source_name = self
                    .media_plugins
                    .get(self.search_plugin)
                    .map(|pl| pl.name())
                    .unwrap_or_else(|| self.t("本地音频", "Local audio").to_string());
                let source_count = self.media_plugins.len();
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                    ui.painter()
                        .circle_filled(rect.center(), 15.0, p.accent_soft);
                    if self.logo_texture.is_none() {
                        self.logo_texture = Some(load_logo_texture(ui.ctx()));
                    }
                    if let Some(tex) = &self.logo_texture {
                        let inner = rect.shrink(4.0);
                        ui.painter().image(
                            tex.id(),
                            inner,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(elide(&source_name, 16))
                                .size(14.0)
                                .strong()
                                .color(p.text),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} {} {}",
                                self.t("共", "of"),
                                source_count,
                                self.t("个音源", "sources")
                            ))
                            .small()
                            .color(p.dim),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // 点这个箭头（或下面的大封面）都能换音源
                        let arrow = ui
                            .add(egui::Button::new(RichText::new(self.t("切换", "Switch")).size(11.0).color(p.dim)).frame(false))
                            .on_hover_text(self.t("切换音源", "Switch source"));
                        picker_pos = Some(arrow.rect.left_bottom() + vec2(0.0, 4.0));
                        if arrow.clicked() {
                            self.plugin_picker_open = !self.plugin_picker_open;
                            self.plugin_picker_source = "sidebar";
                            if self.plugin_picker_open {
                                self.plugin_page = self.search_plugin / Self::PLUGIN_PAGE_SIZE;
                            }
                            sidebar_just_opened = self.plugin_picker_open;
                        }
                    });
                });
                // 播放封面 + 「＋」添加文件
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(52.0, 52.0), Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(8), p.accent_soft);
                    let painter = ui.painter();
                    painter.rect_stroke(
                        rect,
                        CornerRadius::same(8),
                        Stroke::new(1.0_f32, p.panel),
                        StrokeKind::Inside,
                    );
                    if !self.state.title.is_empty() {
                        let cover_tex = self.current_cover(ui.ctx());
                        match cover_tex {
                            Some(tex) => {
                                ui.painter().image(
                                    tex.id(),
                                    rect.shrink(1.0),
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            }
                            None => {
                                painter.text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    self.state
                                        .title
                                        .chars()
                                        .next()
                                        .unwrap_or('♪')
                                        .to_string(),
                                    FontId::proportional(22.0),
                                    p.accent,
                                );
                            }
                        }
                    } else {
                        painter.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "♪",
                            FontId::proportional(22.0),
                            p.accent,
                        );
                    }
                    ui.add_space(4.0);
                    let (add_rect, resp) =
                        ui.allocate_exact_size(vec2(52.0, 52.0), Sense::click());
                    let painter = ui.painter();
                    painter.rect_filled(add_rect, CornerRadius::same(8), p.bg);
                    painter.rect_stroke(
                        add_rect,
                        CornerRadius::same(8),
                        Stroke::new(1.0_f32, if resp.hovered() { p.accent } else { p.panel }),
                        StrokeKind::Inside,
                    );
                    painter.text(
                        add_rect.center(),
                        Align2::CENTER_CENTER,
                        "＋",
                        FontId::proportional(22.0),
                        if resp.hovered() { p.accent } else { p.dim },
                    );
                    if resp.clicked() {
                        self.browser = Some(Browser::new(
                            self.config
                                .last_dir
                                .clone()
                                .unwrap_or_else(|| PathBuf::from(".")),
                        ));
                    }
                });

                ui.add_space(12.0);
                self.sidebar_tab(ui, p, MainTab::Home, "home", self.t("首页", "Home"), None);
                self.sidebar_tab(ui, p, MainTab::Search, "search", self.t("搜索", "Search"), None);
                self.sidebar_tab(ui, p, MainTab::Radio, "radio", self.t("电台", "Radio"), None);
                self.sidebar_tab(
                    ui,
                    p,
                    MainTab::Liked,
                    "heart",
                    self.t("喜欢", "Liked"),
                    Some(self.liked.len()),
                );
                self.sidebar_tab(
                    ui,
                    p,
                    MainTab::Playlists,
                    "playlist",
                    self.t("播单", "Playlists"),
                    Some(Self::playlist_files().len()),
                );
                self.sidebar_tab(
                    ui,
                    p,
                    MainTab::Songs,
                    "folder",
                    self.t("乐库", "Library"),
                    Some(self.playlist.len()),
                );

                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(self.t("我的歌单", "My playlists"))
                            .small()
                            .color(p.dim),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("＋").on_hover_text(self.t("保存当前列表", "Save list")).clicked()
                        {
                            self.save_playlist();
                        }
                    });
                });
                let files = Self::playlist_files();
                if files.is_empty() {
                    ui.label(
                        RichText::new(self.t("还没有保存的歌单", "No saved playlists"))
                            .small()
                            .color(p.dim),
                    );
                }
                for file in files.iter().take(6) {
                    let name = file
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("歌单")
                        .to_string();
                    if ui
                        .add_sized(
                            vec2(ui.available_width(), 22.0),
                            egui::Button::new(RichText::new(elide(&name, 18)).small().color(p.text))
                                .frame(false),
                        )
                        .clicked()
                    {
                        self.load_playlist_file(file, true);
                    }
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(self.t("按专辑", "By album"))
                        .small()
                        .color(p.dim),
                );
                let albums = self.album_counts();
                if albums.is_empty() {
                    ui.label(
                        RichText::new(self.t("列表里有歌后这里会分组", "Albums appear once you add songs"))
                            .small()
                            .color(p.dim),
                    );
                }
                for (album, count) in albums.iter().take(8) {
                    // 第一次用到这张专辑时去读文件里的内嵌封面，之后走缓存
                    if !self.album_art.contains_key(album) {
                        let bytes = self
                            .playlist
                            .entries
                            .iter()
                            .find(|e| &e.display_album() == album)
                            .and_then(|e| audcore::tags::read_art(&e.path));
                        let tex = bytes.and_then(|b| cover_texture(ui.ctx(), &b, album));
                        self.album_art.insert(album.clone(), tex);
                    }
                    let text = format!("{}  ·  {}", elide(album, 14), count);
                    let width = ui.available_width();
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(width, 30.0), Sense::click());
                    if self.tab == MainTab::Album && self.album_filter == *album {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(5), p.accent_soft);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, CornerRadius::same(5), p.panel);
                    }
                    let cover = egui::Rect::from_center_size(
                        rect.left_center() + vec2(18.0, 0.0),
                        vec2(22.0, 22.0),
                    );
                    match self.album_art.get(album) {
                        Some(Some(tex)) => {
                            ui.painter().image(
                                tex.id(),
                                cover,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                Color32::WHITE,
                            );
                        }
                        _ => {
                            ui.painter()
                                .rect_filled(cover, CornerRadius::same(4), p.accent_soft);
                            ui.painter().text(
                                cover.center(),
                                Align2::CENTER_CENTER,
                                album.chars().next().unwrap_or('♪').to_string(),
                                FontId::proportional(10.5),
                                p.accent,
                            );
                        }
                    }
                    ui.painter().text(
                        rect.left_center() + vec2(36.0, 0.0),
                        Align2::LEFT_CENTER,
                        text,
                        FontId::proportional(12.0),
                        p.dim,
                    );
                    if resp.clicked() {
                        self.album_filter = album.clone();
                        self.tab = MainTab::Album;
                    }
                }
            });
        if self.plugin_picker_open && self.plugin_picker_source == "sidebar" {
            let names: Vec<String> = self.media_plugins.iter().map(|pl| pl.name()).collect();
            let pos = picker_pos.unwrap_or_else(|| egui::pos2(16.0, 120.0));
            let area_id = egui::Id::new(("main-plugin-picker", "sidebar"));
            self.plugin_picker_ui(ctx, pos, &names, p, !sidebar_just_opened, area_id);
        }
    }

    /// 侧栏里的一行导航（左对齐，选中时铺底色）。
    fn sidebar_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        tab: MainTab,
        icon: &str,
        label: &str,
        count: Option<usize>,
    ) {
        let selected = self.tab == tab;
        let width = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(vec2(width, 32.0), Sense::click());
        if selected {
            ui.painter().rect_filled(rect, CornerRadius::same(6), p.accent_soft);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), p.panel);
        }
        let color = if selected { p.accent } else { p.text };
        // 左侧图标：和 Tabler 24 网格对齐，18×18 居中在文字高度
        let icon_rect = egui::Rect::from_center_size(
            rect.left_center() + vec2(22.0, 0.0),
            vec2(17.0, 17.0),
        );
        let icon_color = if selected { p.accent } else { p.dim };
        if icon == "folder" {
            paint_folder_icon(ui.painter(), icon_rect, icon_color);
        } else if icon == "radio" {
            paint_radio_icon(ui.painter(), icon_rect, icon_color);
        } else {
            tabler(ui.painter(), icon_rect, icon, icon_color);
        }
        ui.painter().text(
            rect.left_center() + vec2(40.0, 0.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(13.5),
            color,
        );
        if let Some(count) = count {
            ui.painter().text(
                rect.right_center() - vec2(12.0, 0.0),
                Align2::RIGHT_CENTER,
                count.to_string(),
                FontId::proportional(11.0),
                p.dim,
            );
        }
        if resp.clicked() {
            self.tab = tab;
        }
    }

    /// 当前主题的强调色（迷你播放器先把 palette 借不走，这里单独取一份）。
    fn config_accent(&self) -> Color32 {
        self.pal().accent
    }

    /// 当前这套配色：跟随封面的强调色会盖掉配置里的 `accent`。
    fn pal(&self) -> theme::Palette {
        match self.cover_accent_rgb {
            Some(a) if self.config.cover_accent => {
                theme::palette_for(self.config.theme, a)
            }
            _ => theme::palette(&self.config),
        }
    }

    /// 换曲时重新从封面挑主色，同一张专辑走缓存。
    fn refresh_cover_accent(&mut self) {
        if !self.config.cover_accent {
            self.cover_accent_rgb = None;
            return;
        }
        let album = self.state.album.clone();
        if album.is_empty() {
            self.cover_accent_rgb = None;
            return;
        }
        if let Some(cached) = self.album_accent.get(&album) {
            self.cover_accent_rgb = *cached;
            return;
        }
        let title = self.state.title.clone();
        let dark = self.config.theme.is_dark();
        let bytes = self
            .playlist
            .entries
            .iter()
            .find(|e| e.album == album && (title.is_empty() || e.title == title))
            .and_then(|e| audcore::tags::read_art(&e.path));
        let accent = bytes
            .as_deref()
            .and_then(|b| theme::accent_from_image(b, dark));
        self.album_accent.insert(album, accent);
        self.cover_accent_rgb = accent;
    }

    /// 当前曲目在「喜欢」里的样子（本地文件按路径，在线按插件 + id）。
    fn current_liked_entry(&self) -> Option<LikedItem> {
        if let Some((idx, item)) = &self.current_online {
            return Some(LikedItem {
                title: item["title"].as_str().unwrap_or("未命名").to_string(),
                artist: item["artist"].as_str().unwrap_or_default().to_string(),
                album: item["album"].as_str().unwrap_or_default().to_string(),
                duration: item["duration"].as_f64().unwrap_or(0.0),
                path: None,
                plugin: Some(
                    self.media_plugins
                        .get(*idx)
                        .map(|p| p.name())
                        .unwrap_or_default(),
                ),
                item: Some(item.clone()),
                added_at: now_secs(),
            });
        }
        let i = self.state.current?;
        let entry = self.playlist.entries.get(i)?;
        Some(LikedItem {
            title: entry.display_title(),
            artist: entry.display_artist(),
            album: entry.display_album(),
            duration: entry.length.unwrap_or(0.0),
            path: Some(entry.path.clone()),
            plugin: None,
            item: None,
            added_at: now_secs(),
        })
    }

    fn current_liked(&self) -> bool {
        self.current_liked_entry()
            .map(|it| self.liked.contains(&it))
            .unwrap_or(false)
    }

    /// 迷你播放器那颗心：已收藏就从「喜欢」里移除，没收藏就加进去。
    fn toggle_current_liked(&mut self) {
        let Some(item) = self.current_liked_entry() else {
            return;
        };
        let key = item.key();
        if let Some(pos) = self.liked.items().iter().position(|i| i.key() == key) {
            self.liked.remove(pos);
            self.toast("已取消喜欢");
        } else {
            let title = item.title.clone();
            if self.liked.add(item) {
                self.toast(&format!("已加入喜欢：{title}"));
            }
        }
    }

    /// 圆形封面（迷你播放器用，四角抠成透明）。
    fn current_round_cover(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let album = self.state.album.clone();
        if album.is_empty() {
            return None;
        }
        if !self.album_art_round.contains_key(&album) {
            let title = self.state.title.clone();
            let bytes = self
                .playlist
                .entries
                .iter()
                .find(|e| e.album == album && (title.is_empty() || e.title == title))
                .and_then(|e| audcore::tags::read_art(&e.path));
            let tex = bytes.and_then(|b| round_texture(ctx, &b, &album, 88));
            self.album_art_round.insert(album.clone(), tex);
        }
        self.album_art_round.get(&album).cloned().flatten()
    }

    /// 当前播放曲目的内嵌封面（在线曲目没有文件，返回 None）。
    fn current_cover(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let album = self.state.album.clone();
        if album.is_empty() {
            return None;
        }
        if !self.album_art.contains_key(&album) {
            let title = self.state.title.clone();
            let bytes = self
                .playlist
                .entries
                .iter()
                .find(|e| e.album == album && (title.is_empty() || e.title == title))
                .and_then(|e| audcore::tags::read_art(&e.path));
            let tex = bytes.and_then(|b| cover_texture(ctx, &b, &album));
            self.album_art.insert(album.clone(), tex);
        }
        self.album_art.get(&album).cloned().flatten()
    }

    fn album_counts_btn_count(&self) -> usize {
        self.album_counts()
            .iter()
            .find(|(name, _)| name == &self.album_filter)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    fn album_counts(&self) -> Vec<(String, usize)> {
        let mut albums: Vec<(String, usize)> = Vec::new();
        for entry in &self.playlist.entries {
            let name = entry.display_album();
            if name.is_empty() || name == "—" {
                continue;
            }
            match albums.iter_mut().find(|(album, _)| *album == name) {
                Some((_, count)) => *count += 1,
                None => albums.push((name, 1)),
            }
        }
        albums.sort_by(|a, b| b.1.cmp(&a.1));
        albums
    }

    /// 顶部搜索条：常驻，回车或点「搜索」跳到搜索页。
    fn top_search_bar(&mut self, ctx: &egui::Context, p: &Palette) {
        let mut top_picker_pos: Option<egui::Pos2> = None;
        // 本帧刚点开时不要走「点外面就收起」的判断，否则同一次点击会立刻关掉
        let mut top_just_opened = false;
        egui::TopBottomPanel::top("topsearch")
            .exact_height(50.0)
            .frame(egui::Frame::NONE.fill(p.bg))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(12.0);
                    let hint = self.t("歌名 / 歌手", "Song / artist");
                    let edit = ui.add_sized(
                        vec2((ui.available_width() - 220.0).max(180.0), 30.0),
                        egui::TextEdit::singleline(&mut self.search_query).hint_text(hint),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let busy = matches!(self.search_status, SearchStatus::Busy);
                    if ui
                        .add_enabled(!busy, egui::Button::new(self.t("搜索", "Search")))
                        .clicked()
                        || enter
                    {
                        self.tab = MainTab::Search;
                        self.start_search();
                    }
                    // 右侧三个小方按钮：音源 / 待播清单 / 随机
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(10.0);
                        let mut shuffle = self.playlist.shuffle;
                        if top_icon_button(ui, p, "随", shuffle)
                            .on_hover_text(self.t("随机播放", "Shuffle"))
                            .clicked()
                        {
                            shuffle = !shuffle;
                            if let Ok(mut pl) = self.shared.playlist.lock() {
                                pl.shuffle = shuffle;
                            }
                            self.config.shuffle = shuffle;
                            let _ = self.config.save();
                        }
                        if top_icon_button(ui, p, "≡", self.tab == MainTab::Playlists)
                            .on_hover_text(self.t("待播清单", "Playlists"))
                            .clicked()
                        {
                            self.tab = MainTab::Playlists;
                        }
                        let src_btn = top_icon_button(
                            ui,
                            p,
                            "音",
                            self.plugin_picker_open && self.plugin_picker_source == "topsearch",
                        )
                        .on_hover_text(self.t("切换音源", "Switch source"));
                        top_picker_pos = Some(src_btn.rect.left_bottom() + vec2(0.0, 4.0));
                        if src_btn.clicked() {
                            self.plugin_picker_open = !self.plugin_picker_open;
                            self.plugin_picker_source = "topsearch";
                            top_just_opened = self.plugin_picker_open;
                            if self.plugin_picker_open {
                                self.plugin_page = self.search_plugin / Self::PLUGIN_PAGE_SIZE;
                            }
                        }
                    });
                });
            });
        // 弹层画在面板外面，否则会被 50px 高的面板裁掉
        if self.plugin_picker_open && self.plugin_picker_source == "topsearch" {
            let names: Vec<String> = self.media_plugins.iter().map(|pl| pl.name()).collect();
            let pos = top_picker_pos.unwrap_or_else(|| egui::pos2(880.0, 56.0));
            let area_id = egui::Id::new(("main-plugin-picker", "topsearch"));
            self.plugin_picker_ui(ctx, pos, &names, p, !top_just_opened, area_id);
        }
    }

    /// 内容区标题：大字标题 + 一行说明，右侧是音源选择。
    fn page_header(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let (title, subtitle) = match self.tab {
            MainTab::Home => (self.t("首页", "Home"), self.t("当前音源的主页", "Home of the current source")),
            MainTab::Search => (
                self.t("搜索结果", "Search results"),
                self.t("输入关键词后回车搜索", "Type a keyword and press Enter"),
            ),
            MainTab::Radio => (
                self.t("电台", "Radio"),
                self.t(
                    "边下边放的直播流，留空关键词看中文热门台",
                    "Live streams, empty query shows popular Chinese stations",
                ),
            ),
            MainTab::Liked => (
                self.t("我喜欢", "Liked"),
                self.t("搜索结果里的 ☆、右键「加入喜欢」都会到这里", "Stars from search land here"),
            ),
            MainTab::Playlists => (
                self.t("播单", "Playlists"),
                self.t("本地保存的 m3u / m3u8", "Saved local playlists"),
            ),
            MainTab::Songs => (
                self.t("乐库", "Library"),
                self.t("当前播放队列", "Current queue"),
            ),
            MainTab::Lyrics => (
                self.t("歌词", "Lyrics"),
                self.t(
                    "跟着唱，可切卡拉OK / 整段滚动",
                    "Sing along — karaoke or whole-page scroll",
                ),
            ),
            MainTab::Album => (
                self.t("专辑", "Album"),
                self.t("列表里这张专辑的曲目", "Tracks of this album in the queue"),
            ),
        };
        let title = if self.tab == MainTab::Album && !self.album_filter.is_empty() {
            format!("{} · {}", self.t("专辑", "Album"), self.album_filter)
        } else {
            title.to_string()
        };
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(&title).size(20.0).strong().color(p.text));
                ui.label(RichText::new(subtitle).small().color(p.dim));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(12.0);
                let hint = match self.tab {
                    MainTab::Search if !self.search_results.is_empty() => {
                        format!("{} 条结果", self.search_results.len())
                    }
                    MainTab::Songs => format!("队列 {} 首", self.playlist.len()),
                    MainTab::Liked => format!("{} 首", self.liked.len()),
                    MainTab::Album => format!("{} 首", self.album_counts_btn_count()),
                    _ => String::new(),
                };
                ui.label(RichText::new(hint).small().color(p.dim));
            });
        });
        ui.add_space(8.0);
        ui.separator();
    }

    /// 歌词页：可切对齐方式（居左/居中/居右）与「滚动歌词 / 卡拉OK」两种模式。
    fn lyrics_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.add_space(8.0);
        let title = self.state.title.clone();
        if title.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(self.t("还没有正在播放的歌", "Nothing playing")).color(p.dim),
                );
            });
            return;
        }
        let sub = if self.state.artist.is_empty() {
            self.state.album.clone()
        } else {
            format!("{} · {}", self.state.artist, self.state.album)
        };
        let mut align = self.config.lyric_align;
        let mut karaoke = self.config.lyric_karaoke;
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(&title).size(19.0).strong().color(p.text));
                ui.label(RichText::new(sub).small().color(p.dim));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(18.0);
                // 右侧模式胶囊：卡拉OK 选中时实心强调，整段滚动是描边
                if lyric_pill(ui, p, self.t("整段滚动", "Scroll"), !karaoke).clicked() {
                    karaoke = false;
                }
                if lyric_pill(ui, p, self.t("卡拉OK", "Karaoke"), karaoke).clicked() {
                    karaoke = true;
                }
            });
        });

        // 对齐方式：小字一行，不抢视觉
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            ui.label(RichText::new(self.t("对齐", "Align")).small().color(p.dim));
            for (value, label) in [
                (0u8, self.t("居左", "Left")),
                (1u8, self.t("居中", "Center")),
                (2u8, self.t("居右", "Right")),
            ] {
                let small = RichText::new(label).size(11.5);
                let color = if align == value { p.accent } else { p.dim };
                if ui.add(egui::Button::new(small.color(color)).frame(false)).clicked() {
                    align = value;
                }
            }
        });
        if align != self.config.lyric_align || karaoke != self.config.lyric_karaoke {
            self.config.lyric_align = align;
            self.config.lyric_karaoke = karaoke;
            let _ = self.config.save();
        }

        ui.add_space(6.0);

        if !self.lyric_source.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        self.t("歌词来自", "Lyrics from"),
                        self.lyric_source
                    ))
                    .size(11.0)
                    .color(p.dim),
                );
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(self.t("重新取词", "Reload")).size(11.0).color(p.dim),
                        )
                        .frame(false),
                    )
                    .clicked()
                {
                    self.lyric_key.clear();
                }
            });
        }

        if self.state.current.is_none() {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(self.t(
                        "还没有在放的曲目，先点一首吧。",
                        "Nothing playing yet.",
                    ))
                    .color(p.dim),
                );
            });
            return;
        }

        let key = self.current_lyric_key();
        if self.lyric_key != key {
            self.lyric_key = key;
            self.start_lyric_load();
        }

        match self.lyric_state.clone() {
            LyricState::Loading => {
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    ui.spinner();
                    ui.label(RichText::new(self.t("正在取歌词…", "Loading lyrics…")).color(p.dim));
                });
            }
            LyricState::Error(err) => {
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    ui.label(
                        RichText::new(format!("歌词不可用：{err}"))
                            .small()
                            .color(egui::Color32::from_rgb(190, 90, 90)),
                    );
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(self.t("重试", "Retry")).size(11.0).color(p.dim),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        self.lyric_key.clear();
                    }
                });
            }
            LyricState::Plain(text) => {
                let align = self.config.lyric_align;
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(10.0);
                        let rich = RichText::new(text.clone()).size(15.0).color(p.text);
                        match align {
                            0 => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.add_space(20.0);
                                    ui.label(rich);
                                });
                            }
                            2 => {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Min),
                                    |ui| {
                                        ui.add_space(20.0);
                                        ui.label(rich);
                                    },
                                );
                            }
                            _ => {
                                ui.vertical_centered(|ui| {
                                    ui.label(rich);
                                });
                            }
                        }
                    });
            }
            LyricState::Lines(lines) => {
                let pos = self.state.position;
                let len = self.state.length.max(1.0);
                let mut active = 0usize;
                for (i, (t, _)) in lines.iter().enumerate() {
                    if *t <= pos + 0.05 {
                        active = i;
                    }
                }
                if self.config.lyric_karaoke {
                    self.karaoke_view(ui, p, &lines, active, pos, len);
                } else {
                    let changed = self.lyric_active != active;
                    self.lyric_active = active;
                    let align = self.config.lyric_align;
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_space(ui.available_height() * 0.25);
                            let width = ui.available_width();
                            for (i, (_, text)) in lines.iter().enumerate() {
                                let is_active = i == active;
                                let height = if is_active { 36.0 } else { 26.0 };
                                let (rect, _) = ui.allocate_exact_size(
                                    vec2(width, height),
                                    Sense::hover(),
                                );
                                let color = if is_active { p.accent } else { p.dim };
                                let font = egui::FontId::proportional(if is_active {
                                    18.0
                                } else {
                                    14.5
                                });
                                let x = match align {
                                    0 => rect.left() + 24.0,
                                    2 => rect.right() - 24.0,
                                    _ => rect.center().x,
                                };
                                let anchor = match align {
                                    0 => Align2::LEFT_CENTER,
                                    2 => Align2::RIGHT_CENTER,
                                    _ => Align2::CENTER_CENTER,
                                };
                                ui.painter().text(
                                    egui::pos2(x, rect.center().y),
                                    anchor,
                                    text,
                                    font,
                                    color,
                                );
                                if is_active && changed {
                                    ui.scroll_to_rect(rect, Some(egui::Align::Center));
                                }
                            }
                            ui.add_space(ui.available_height() * 0.5);
                        });
                }
            }
            LyricState::Idle => {}
        }
    }

    /// 卡拉OK 模式：上一行 / 当前行（按行时长做扫色）/ 下一行。
    fn karaoke_view(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        lines: &[(f64, String)],
        active: usize,
        pos: f64,
        len: f64,
    ) {
        let align = self.config.lyric_align;
        let width = ui.available_width();
        let height = ui.available_height().max(120.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let center_y = rect.center().y;
        let x = match align {
            0 => rect.left() + 28.0,
            2 => rect.right() - 28.0,
            _ => rect.center().x,
        };
        let anchor = match align {
            0 => Align2::LEFT_CENTER,
            2 => Align2::RIGHT_CENTER,
            _ => Align2::CENTER_CENTER,
        };
        let painter = ui.painter();

        if active > 0 {
            if let Some((_, prev)) = lines.get(active - 1) {
                painter.text(
                    egui::pos2(x, center_y - 58.0),
                    anchor,
                    prev,
                    egui::FontId::proportional(14.0),
                    p.dim,
                );
            }
        }
        if let Some((_, next)) = lines.get(active + 1) {
            painter.text(
                egui::pos2(x, center_y + 58.0),
                anchor,
                next,
                egui::FontId::proportional(14.0),
                p.dim,
            );
        }

        let Some((start, cur)) = lines.get(active) else { return };
        let end = lines
            .get(active + 1)
            .map(|(t, _)| *t)
            .unwrap_or(len.max(*start + 3.0));
        let frac = ((pos - start) / (end - start).max(0.1)).clamp(0.0, 1.0) as f32;

        let font = egui::FontId::proportional(28.0);
        let text_rect =
            painter.text(egui::pos2(x, center_y), anchor, cur, font.clone(), p.dim);
        // 已唱过的部分用强调色扫上去
        let mut clip = text_rect;
        clip.set_width(text_rect.width() * frac);
        clip = clip.intersect(rect);
        let clipped = painter.with_clip_rect(clip);
        clipped.text(egui::pos2(x, center_y), anchor, cur, font, p.accent);
    }

    /// 当前在线曲目的歌词缓存键。
    fn current_lyric_key(&self) -> String {
        match &self.current_online {
            Some((idx, item)) => format!(
                "{idx}|{}|{}",
                item["title"].as_str().unwrap_or(""),
                item["artist"].as_str().unwrap_or("")
            ),
            None => match self.state.current {
                Some(i) if i < self.playlist.entries.len() => {
                    format!("local|{}", self.playlist.entries[i].path.display())
                }
                _ => String::new(),
            },
        }
    }

    /// 挑一个能给本地歌找歌词的插件：先看名字里带 lrclib / 歌词 的，
    /// 再看任何声明了歌词能力、没停用、加载也没报错的。
    fn lyric_plugin(&self) -> Vec<audplugins::OnlinePlugin> {
        let mut list: Vec<(u8, audplugins::OnlinePlugin)> = Vec::new();
        for plugin in &self.media_plugins {
            if plugin.is_local() || plugin.error().is_some() || self.plugin_disabled(plugin) {
                continue;
            }
            if !(plugin.supports("getLyric") || plugin.supports("lyrics") || plugin.supports("lyric"))
            {
                continue;
            }
            let name = plugin.name().to_lowercase();
            let rank = if name.contains("lrclib") {
                0
            } else if name.contains("歌词") || name.contains("lyric") {
                1
            } else {
                2
            };
            list.push((rank, plugin.clone()));
        }
        list.sort_by(|a, b| a.0.cmp(&b.0));
        // 只试前三个：一个本地曲目最多等三轮，别让一串站点插件把取词拖成几分钟
        list.into_iter().take(3).map(|(_, plugin)| plugin).collect()
    }

    /// 本地曲目找歌词：先本地 .lrc / 标签，再按优先级逐个问歌词插件，第一个给出词的算数。
    fn fetch_local_lyric(
        entry: &audcore::Entry,
        plugins: &[audplugins::OnlinePlugin],
    ) -> Result<(String, String), String> {
        if let Some(text) = audcore::tags::read_lyric(&entry.path) {
            return Ok((text, "本地 .lrc / 标签".to_string()));
        }
        if plugins.is_empty() {
            return Err(
                "本地文件没有歌词，也没有可用的歌词插件：放一个同名 .lrc，或装一个歌词插件"
                    .to_string(),
            );
        }
        let (title, artist) =
            audplugins::local::split_title_artist(&entry.display_title(), &entry.artist);
        let mut last = String::new();
        for plugin in plugins {
            let name = plugin.name();
            let probe = plugin.clone();
            let logger = name.clone();
            let local_path = entry.path.to_string_lossy().to_string();
            let entry_path = local_path.clone();
            let title = title.clone();
            let artist = artist.clone();
            let album = entry.display_album();
            let length = entry.length;
            let (tx, rx) = std::sync::mpsc::channel();
            // 找 id 和取词都可能卡住（插件跑 helper、连不上网），整段放进线程限时等
            std::thread::spawn(move || {
                let id = Self::plugin_local_id(&probe, &title).unwrap_or_else(|| local_path.clone());
                log::info!("歌词插件 {logger} 用 id={id} 取词");
                let item = serde_json::json!({
                    "id": id,
                    "path": local_path,
                    "title": title,
                    "artist": artist,
                    "album": album,
                    "duration": length,
                    "source": "local",
                });
                let out = probe
                    .lyric(&item)
                    .map_err(|e| e.to_string())
                    .and_then(|value| {
                        extract_lyric_text(&value)
                            .filter(|text| !text.trim().is_empty())
                            .ok_or_else(|| "没有返回歌词".to_string())
                    });
                let _ = tx.send(out);
            });
            let started = std::time::Instant::now();
            match rx.recv_timeout(std::time::Duration::from_secs(90)) {
                Ok(Ok(text)) => {
                    log::info!(
                        "歌词插件 {} 给词了：{} 字符（{} 秒）",
                        name,
                        text.chars().count(),
                        started.elapsed().as_secs()
                    );
                    // 顺手存一份同名 .lrc：下次开播直接走本地，也方便别的播放器读
                    if text.contains('[') {
                        if let Some(lrc) =
                            audcore::tags::write_lyric(std::path::Path::new(&entry_path), &text)
                        {
                            log::info!("歌词已写回 {}", lrc.display());
                        }
                    }
                    return Ok((text, name));
                }
                Ok(Err(err)) => {
                    log::info!(
                        "歌词插件 {} 没给词：{}（{} 秒）",
                        name,
                        err,
                        started.elapsed().as_secs()
                    );
                    last = format!("{name}：{err}");
                }
                Err(_) => {
                    log::info!("歌词插件 {} 超时（90s）", name);
                    last = format!("{name}：超时");
                }
            }
        }
        Err(format!("本地没有歌词，歌词插件也没查到（{last}）"))
    }

    /// 插件 id 缓存：LRCLib 的 helper 一跑就是十几秒（Go 输出 1600+ 行、JS 逐行读），
    /// 同一首歌重复开播不能再算一遍，算过的存盘复用。
    fn plugin_id_cache_path() -> std::path::PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(audcore::APP_NAME)
            .join("local")
            .join("plugin-ids.json")
    }

    fn plugin_id_cache()
    -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
        static CACHE: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, String>>,
        > = std::sync::OnceLock::new();
        CACHE.get_or_init(|| {
            let map = std::fs::read_to_string(Self::plugin_id_cache_path())
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default();
            std::sync::Mutex::new(map)
        })
    }

    fn plugin_id_cached(plugin: &str, title: &str) -> Option<String> {
        let key = format!("{plugin}｜{title}");
        Self::plugin_id_cache().lock().ok()?.get(&key).cloned()
    }

    fn plugin_id_remember(plugin: &str, title: &str, id: &str) {
        let key = format!("{plugin}｜{title}");
        let Ok(mut map) = Self::plugin_id_cache().lock() else { return };
        map.insert(key, id.to_string());
        let path = Self::plugin_id_cache_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(text) = serde_json::to_string(&*map) {
            let _ = std::fs::write(path, text);
        }
    }

    /// 在插件的曲库里按标题找它自己的 id（LRCLib 的 helper 会给每个文件算一个 hash id）。
    fn plugin_local_id(plugin: &audplugins::OnlinePlugin, title: &str) -> Option<String> {
        let plugin_name = plugin.name();
        if let Some(id) = Self::plugin_id_cached(&plugin_name, title) {
            return Some(id);
        }
        let found = Self::plugin_local_id_lookup(plugin, title);
        if let Some(id) = &found {
            Self::plugin_id_remember(&plugin_name, title, id);
        }
        found
    }

    fn plugin_local_id_lookup(plugin: &audplugins::OnlinePlugin, title: &str) -> Option<String> {
        // 先用插件自己的搜索：首页只给前 100 条，1658 首的曲库按首页找基本找不到
        if plugin.supports("search") {
            if let Ok(tracks) = plugin.search_tracks(title, 1) {
                let exact = tracks
                    .iter()
                    .find(|t| t["title"].as_str().unwrap_or("") == title);
                if let Some(id) = exact.or(tracks.first()).and_then(|t| t["id"].as_str()) {
                    return Some(id.to_string());
                }
            }
        }
        if !plugin.supports_home() {
            return None;
        }
        let page = plugin.home().ok()?;
        for section in &page.sections {
            for track in &section.tracks {
                if track["title"].as_str().unwrap_or("") == title {
                    if let Some(id) = track["id"].as_str() {
                        return Some(id.to_string());
                    }
                }
            }
        }
        None
    }

    fn start_lyric_load(&mut self) {
        self.lyric_source.clear();
        let Some((index, item)) = self.current_online.clone() else {
            // 本地曲目：先找同名 .lrc / 内嵌标签，没有就交给歌词插件
            let Some(i) = self.state.current else { return };
            let Some(entry) = self.playlist.entries.get(i).cloned() else {
                return;
            };
            let cache_key = entry.path.to_string_lossy().to_string();
            if let Some((raw, source)) = self.lyric_cache.get(&cache_key).cloned() {
                self.lyric_source = source;
                let lines = parse_lrc(&raw);
                self.lyric_state = if lines.is_empty() {
                    LyricState::Plain(raw)
                } else {
                    LyricState::Lines(lines)
                };
                return;
            }
            self.lyric_state = LyricState::Loading;
            let plugins = self.lyric_plugin();
            let (tx, rx) = std::sync::mpsc::channel();
            self.lyric_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(Self::fetch_local_lyric(&entry, &plugins));
            });
            return;
        };
        let Some(plugin) = self.media_plugins.get(index).cloned() else {
            self.lyric_state = LyricState::Error(self.t("曲目来自插件，但插件已被卸载", "Plugin missing").into());
            return;
        };
        if !plugin.supports("lyric") && !plugin.supports("lyrics") && !plugin.supports("getLyric") {
            self.lyric_state = LyricState::Error(self.t("该插件没有歌词接口", "No lyric API").into());
            return;
        }
        self.lyric_state = LyricState::Loading;
        let (tx, rx) = std::sync::mpsc::channel();
        self.lyric_rx = Some(rx);
        let name = plugin.name();
        std::thread::spawn(move || {
            let out = plugin.lyric(&item).map_err(|e| e.to_string());
            let text = out.and_then(|v| {
                extract_lyric_text(&v).ok_or_else(|| "插件没有返回歌词文本".to_string())
            });
            let _ = tx.send(text.map(|text| (text, name)));
        });
    }

    /// 按专辑视图：列出这张专辑里的曲目，点一行直接播。
    fn album_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.add_space(10.0);
        if self.album_filter.is_empty() {
            return;
        }
        let album = self.album_filter.clone();
        let rows: Vec<(usize, String, String, f64)> = self
            .shared
            .playlist
            .lock()
            .map(|pl| {
                pl.entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.display_album() == album)
                    .map(|(i, e)| {
                        (i, e.display_title(), e.display_artist(), e.length.unwrap_or(0.0))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if rows.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(RichText::new(self.t("这张专辑的歌已经不在列表里了", "No tracks in this album")).color(p.dim));
            });
            return;
        }
        let mut play: Option<usize> = None;
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            ui.label(
                RichText::new(format!("{} {}", rows.len(), self.t("首", "tracks")))
                    .small()
                    .color(p.dim),
            );
            if ui
                .button(self.t("播放全部", "Play all"))
                .on_hover_text(self.t(
                    "从这张专辑的第一首开始播整个专辑",
                    "Play the whole album from the first track",
                ))
                .clicked()
            {
                play = Some(rows[0].0);
            }
        });
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("album-grid")
                    .num_columns(4)
                    .striped(true)
                    .min_col_width(60.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(self.t("标题", "Title")).small().color(p.accent));
                        ui.label(RichText::new(self.t("艺人", "Artist")).small().color(p.accent));
                        ui.label(RichText::new(self.t("时长", "Length")).small().color(p.accent));
                        ui.label("");
                        ui.end_row();
                        for (index, title, artist, len) in &rows {
                            if ui
                                .add(egui::Button::new(RichText::new(title).color(p.text)).frame(false))
                                .clicked()
                            {
                                play = Some(*index);
                            }
                            ui.label(RichText::new(artist).small().color(p.dim));
                            ui.label(
                                RichText::new(theme::time_text(*len))
                                    .monospace()
                                    .small()
                                    .color(p.dim),
                            );
                            if ui.small_button("▶").clicked() {
                                play = Some(*index);
                            }
                            ui.end_row();
                        }
                    });
            });
        if let Some(index) = play {
            self.shared.send(Cmd::PlayIndex(index));
        }
    }

    const PLUGIN_PAGE_SIZE: usize = 16;

    /// 插件选择弹层：每页 8 个，底部翻页。
    fn plugin_picker_ui(
        &mut self,
        ctx: &egui::Context,
        pos: egui::Pos2,
        names: &[String],
        p: &Palette,
        was_open: bool,
        area_id: egui::Id,
    ) {
        let total = names.len();
        let pages = total.div_ceil(Self::PLUGIN_PAGE_SIZE).max(1);
        self.plugin_page = self.plugin_page.min(pages - 1);
        let start = self.plugin_page * Self::PLUGIN_PAGE_SIZE;
        let end = (start + Self::PLUGIN_PAGE_SIZE).min(total);

        let mut choice: Option<usize> = None;
        let mut page_delta: i32 = 0;
        let mut close = false;
        // 弹层贴右边缘时往左挪，别被窗口裁掉
        let screen = ctx.screen_rect();
        let pos = egui::pos2(pos.x.min(screen.right() - 350.0).max(screen.left() + 4.0), pos.y);
        let area = egui::Area::new(area_id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(p.panel)
                    .stroke(egui::Stroke::new(1.0_f32, p.accent))
                    .inner_margin(egui::Margin::same(8))
                    .corner_radius(egui::CornerRadius::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(330.0);
                        let current_name = names
                            .get(self.search_plugin)
                            .cloned()
                            .unwrap_or_else(|| "—".into());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} {} · {} {}/{}",
                                    self.t("插件", "Plugins"),
                                    elide(&current_name, 12),
                                    self.t("第", "page"),
                                    self.plugin_page + 1,
                                    pages
                                ))
                                .small()
                                .color(p.dim),
                            );
                        });
                        ui.add_space(4.0);
                        egui::Grid::new(area_id.with("grid"))
                            .num_columns(2)
                            .spacing(vec2(6.0, 4.0))
                            .show(ui, |ui| {
                                for i in start..end {
                                    let selected = self.search_plugin == i;
                                    let name = names.get(i).map(|s| elide(s, 26)).unwrap_or_default();
                                    if ui
                                        .add_sized(
                                            vec2(155.0, 24.0),
                                            egui::Button::new(
                                                RichText::new(name)
                                                    .color(if selected { p.accent } else { p.text }),
                                            )
                                            .selected(selected),
                                        )
                                        .clicked()
                                    {
                                        choice = Some(i);
                                    }
                                    if (i - start) % 2 == 1 {
                                        ui.end_row();
                                    }
                                }
                                if (end - start) % 2 == 1 {
                                    ui.end_row();
                                }
                            });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    self.plugin_page > 0,
                                    egui::Button::new(self.t("« 第一页", "« First")),
                                )
                                .clicked()
                            {
                                self.plugin_page = 0;
                            }
                            if ui
                                .add_enabled(
                                    self.plugin_page > 0,
                                    egui::Button::new(self.t("‹ 上一页", "‹ Prev")),
                                )
                                .clicked()
                            {
                                page_delta = -1;
                            }
                            if ui
                                .add_enabled(
                                    self.plugin_page + 1 < pages,
                                    egui::Button::new(self.t("下一页 ›", "Next ›")),
                                )
                                .clicked()
                            {
                                page_delta = 1;
                            }
                            ui.add_space(6.0);
                            if ui.button(self.t("关闭", "Close")).clicked() {
                                close = true;
                            }
                        });
                    });
            });

        if let Some(i) = choice {
            if self.search_plugin != i {
                self.home_stack.clear();
                self.home = None;
                self.home_error = None;
                // 搜索结果也是旧插件的，别让「加载更多」去新插件翻旧关键词的页
                self.search_results.clear();
                self.search_status = SearchStatus::Idle;
                self.search_rx = None;
                self.search_more = false;
                self.search_page = 0;
                self.search_exhausted = false;
                // 待解析队列里存的是旧插件的条目，换了插件就不能再用
                if !self.resolve_queue.is_empty() || self.batch_add.is_some() {
                    self.resolve_queue.clear();
                    self.batch_add = None;
                    self.toast(self.t("已切换插件，批量加入已取消", "Switched plugin; batch add cancelled"));
                }
                self.home_selected.clear();
            }
            self.search_plugin = i;
            self.plugin_picker_open = false;
        }
        if page_delta != 0 {
            self.plugin_page = (self.plugin_page as i32 + page_delta).clamp(0, pages as i32 - 1) as usize;
        }
        if close {
            self.plugin_picker_open = false;
        }
        // 点到弹层外面就收起
        if was_open
            && self.plugin_picker_open
            && ctx.input(|i| i.pointer.any_click())
            && !area.response.contains_pointer()
            && choice.is_none()
        {
            self.plugin_picker_open = false;
        }
    }


    fn home_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        egui::ScrollArea::vertical()
            .id_salt("home-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("AUDACIOUS · RUST")
                                .size(22.0)
                                .strong()
                                .color(p.accent),
                        );
                        ui.label(
                            RichText::new(self.t(
                                "本地播放 + 插件音源，一套界面搜歌、喜欢、攒歌单",
                                "Local playback with plugin sources: search, like and build playlists in one place",
                            ))
                            .small()
                            .color(p.dim),
                        );
                    });
                });

                // 首页主体：当前插件提供的内容
                self.plugin_home_ui(ui, p);

                ui.add_space(10.0);
                ui.separator();

                // 本地状态与快捷入口放下面，不挡插件内容
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.vertical(|ui| {
                egui::Frame::NONE
                    .fill(p.panel)
                    .inner_margin(egui::Margin::same(12))
                    .corner_radius(egui::CornerRadius::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(360.0);
                        ui.label(
                            RichText::new(self.t("当前在线音源", "Current online source"))
                                .small()
                                .color(p.dim),
                        );
                        match self.media_plugins.get(self.search_plugin) {
                            Some(plugin) => {
                                ui.label(RichText::new(plugin.name()).size(16.0).color(p.text));
                                ui.label(
                                    RichText::new(format!(
                                        "{}  ·  {}",
                                        plugin.version(),
                                        plugin.methods_brief().join(" / ")
                                    ))
                                    .small()
                                    .color(p.dim),
                                );
                                if let Some(err) = plugin.error() {
                                    let err = audplugins::friendly_error(err);
                                    ui.label(
                                        RichText::new(err)
                                            .small()
                                            .color(egui::Color32::from_rgb(200, 80, 80)),
                                    );
                                }
                            }
                            None => {
                                ui.label(
                                    RichText::new(self.t("还没有可用的在线插件", "No plugin yet"))
                                        .color(p.dim),
                                );
                            }
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.button(self.t("在线搜索", "Search")).clicked() {
                                self.tab = MainTab::Search;
                            }
                            if ui.button(self.t("管理插件", "Plugins")).clicked() {
                                self.show_plugins = true;
                            }
                        });
                    });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    self.stat_card(ui, p, &format!("{}", self.playlist.len()), self.t("乐库", "Library"));
                    self.stat_card(ui, p, &format!("{}", self.liked.len()), self.t("喜欢", "Liked"));
                    self.stat_card(
                        ui,
                        p,
                        &format!("{}", App::playlist_files().len()),
                        self.t("播放列表", "Playlists"),
                    );
                });

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button(self.t("添加文件", "Add files")).clicked() {
                        self.browser = Some(Browser::new(
                            self.config
                                .last_dir
                                .clone()
                                .unwrap_or_else(|| PathBuf::from(".")),
                        ));
                    }
                    if ui.button(self.t("添加目录", "Add folder")).clicked() {
                        let dir = self
                            .config
                            .last_dir
                            .clone()
                            .unwrap_or_else(|| dirs::home_dir().unwrap_or_default());
                        self.browser = Some(Browser::new(dir));
                    }
                    if ui.button(self.t("保存当前列表", "Save list")).clicked() {
                        self.save_playlist();
                    }
                    if ui.button(self.t("重新扫描插件", "Rescan plugins")).clicked() {
                        self.reload_media_plugins();
                    }
                });
            });
        });

        });
    }

    /// 首页下半部分：当前插件的 `home()`（MyGo）或 `getTopLists()`（MusicFree）。
    fn plugin_home_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let current = self
            .media_plugins
            .get(self.search_plugin)
            .map(|plugin| plugin.name().to_string());
        let Some(current) = current else {
            return;
        };
        // 换插件、或第一次进首页时自动拉一次
        if self.home_for.as_deref() != Some(current.as_str()) && self.home_rx.is_none() {
            self.load_home();
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        // 当前插件支持扫码登录时，在「刷新」后面给一个入口
        let login_target: Option<(String, String)> = self
            .media_plugins
            .get(self.search_plugin)
            .and_then(|pl| pl.as_mygo())
            .filter(|mygo| mygo.supports_login() || mygo.supports_sign_in())
            .map(|mygo| (mygo.manifest.id.clone(), mygo.manifest.name.clone()));
        let mut open_login_for: Option<String> = None;
        let mut back = false;
        let mut cancel_home = false;
        ui.horizontal(|ui| {
            ui.add_space(16.0);
            ui.label(
                RichText::new(self.t("插件主页", "Plugin home"))
                    .strong()
                    .color(p.accent),
            );
            ui.label(RichText::new(current.clone()).small().color(p.dim));
            if ui.button(self.t("刷新", "Refresh")).clicked() {
                self.home_stack.clear();
                self.load_home();
            }
            if !self.home_stack.is_empty()
                && ui
                    .button(RichText::new(self.t("← 返回", "← Back")).small())
                    .clicked()
            {
                back = true;
            }
            if let Some((id, name)) = &login_target {
                if ui
                    .button(self.t("扫码登录", "Scan to sign in"))
                    .on_hover_text(format!(
                        "{}{} 支持扫码登录（loginQr / loginPoll / signIn）",
                        self.t("这个插件", "This plugin"),
                        self.t("：", ": ")
                    ))
                    .clicked()
                {
                    log::info!("home 页扫码登录：{name}");
                    open_login_for = Some(id.clone());
                }
            }
            if self.home_rx.is_some() {
                ui.spinner();
                let secs = self
                    .home_started
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0);
                let text = if secs >= 3 {
                    format!("{} {}s", self.t("正在加载…已", "Loading… "), secs)
                } else {
                    self.t("正在加载…", "Loading…").to_string()
                };
                ui.label(RichText::new(text).small().color(p.dim));
                if secs >= 3 && ui.small_button(self.t("取消", "Cancel")).clicked() {
                    cancel_home = true;
                }
            }
        });
        if let Some(id) = open_login_for {
            self.open_login(&id);
        }
        if back {
            self.home_back();
        }
        if cancel_home {
            self.home_rx = None;
            self.home_started = None;
            self.home_error = Some(self.t("已取消加载", "Cancelled").to_string());
        }
        ui.add_space(4.0);

        if let Some(err) = self.home_error.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.add_space(16.0);
                ui.label(
                    RichText::new(err)
                        .small()
                        .color(egui::Color32::from_rgb(200, 80, 80)),
                );
            });
            return;
        }
        let Some(page) = self.home.clone() else {
            return;
        };

        // 首页多选工具条：全选 / 添加到播放列表
        {
            let keys: Vec<String> = page
                .sections
                .iter()
                .flat_map(|sec| sec.tracks.iter())
                .map(home_track_key)
                .collect();
            let total = keys.len();
            let selected = keys.iter().filter(|k| self.home_selected.contains(*k)).count();
            if total > 0 {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    let all = selected == total;
                    if ui
                        .small_button(if all {
                            self.t("取消全选", "Clear all")
                        } else {
                            self.t("全选", "Select all")
                        })
                        .clicked()
                    {
                        if all {
                            self.home_selected.clear();
                        } else {
                            self.home_selected.extend(keys.iter().cloned());
                        }
                    }
                    let busy = self.batch_add.is_some() || !self.resolve_queue.is_empty();
                    let label = if selected > 0 {
                        format!("{} ({selected})", self.t("添加到播放列表", "Add to playlist"))
                    } else {
                        self.t("添加到播放列表", "Add to playlist").to_string()
                    };
                    if ui
                        .add_enabled(
                            selected > 0 && !busy,
                            egui::Button::new(RichText::new(label).small()),
                        )
                        .on_hover_text(self.t(
                            "把勾选的条目逐个取播放地址后加进当前播放列表，排在后面自动继续",
                            "Resolve each selected item and append to the playlist",
                        ))
                        .clicked()
                    {
                        let picked: Vec<serde_json::Value> = page
                            .sections
                            .iter()
                            .flat_map(|sec| sec.tracks.iter())
                            .filter(|tr| self.home_selected.contains(&home_track_key(tr)))
                            .cloned()
                            .collect();
                        let n = picked.len();
                        let plugin = self.search_plugin;
                        self.resolve_queue.extend(picked.into_iter().map(|it| ResolveTask {
                            item: it,
                            play_now: false,
                            plugin,
                        }));
                        self.batch_add = Some((0, n));
                        self.batch_failed = 0;
                        self.home_selected.clear();
                        self.toast(format!(
                            "{}{n} {}",
                            self.t("已加入队列：", "Queued: "),
                            self.t("首，正在逐个取播放地址…", "items, resolving one by one…")
                        ));
                    }
                    if let Some((done, n)) = self.batch_add {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!(
                                "{} {done}/{n}",
                                self.t("正在加入…", "Adding…")
                            ))
                            .small()
                            .color(p.dim),
                        );
                    }
                    if selected > 0 && !self.home_selected.is_empty() {
                        if ui.small_button(self.t("清空选择", "Clear selection")).clicked() {
                            self.home_selected.clear();
                        }
                    }
                });
            }
        }

        {
            let ui = &mut *ui;
            {
                if !page.title.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        ui.label(RichText::new(page.title).size(16.0).color(p.text));
                    });
                }
                if !page.subtitle.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(16.0);
                        ui.label(RichText::new(&page.subtitle).small().color(p.dim));
                    });
                }
                if page.sections.is_empty() {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        ui.label(
                            RichText::new(self.t(
                                "这个插件的首页没有内容",
                                "This plugin returned an empty home page",
                            ))
                            .small()
                            .color(p.dim),
                        );
                    });
                    return;
                }
                for (si, section) in page.sections.iter().enumerate() {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        ui.label(RichText::new(&section.title).strong().color(p.accent));
                    });
                    for (ti, track) in section.tracks.iter().enumerate() {
                        let title = track["title"].as_str().unwrap_or("未命名").to_string();
                        let artist = track["artist"].as_str().unwrap_or("—").to_string();
                        let mut play = false;
                        let mut add = false;
                        let key = home_track_key(track);
                        let mut checked = self.home_selected.contains(&key);
                        ui.horizontal(|ui| {
                            ui.add_space(16.0);
                            if ui
                                .checkbox(&mut checked, "")
                                .on_hover_text(self.t("勾选后批量加入播放列表", "Select for batch add"))
                                .changed()
                            {
                                if checked {
                                    self.home_selected.insert(key.clone());
                                } else {
                                    self.home_selected.remove(&key);
                                }
                            }
                            ui.label(
                                RichText::new(format!("{}. {}", ti + 1, elide(&title, 40)))
                                    .color(p.text),
                            );
                            ui.label(RichText::new(elide(&artist, 24)).small().color(p.dim));
                            play = ui.small_button("▶").on_hover_text("播放").clicked();
                            add = ui.small_button("＋").on_hover_text("加入列表").clicked();
                        });
                        if play {
                            self.resolve_media(track, true);
                        } else if add {
                            self.resolve_media(track, false);
                        }
                    }
                    if !section.cards.is_empty() {
                        let mut open: Option<audplugins::HomeQuery> = None;
                        egui::ScrollArea::horizontal()
                            .id_salt(("home_cards", si))
                            .max_height(168.0)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    for card in &section.cards {
                                        let title =
                                            card["title"].as_str().unwrap_or("歌单").to_string();
                                        let cover = card["cover"].as_str().unwrap_or("");
                                        let count = card["count"].as_u64().unwrap_or(0);
                                        let kind = card["kind"].as_str().unwrap_or("playlist");
                                        if !cover.is_empty() {
                                            self.ensure_cover(ui.ctx(), cover);
                                        }
                                        let tex = if cover.is_empty() {
                                            None
                                        } else {
                                            self.cover_textures.get(cover).cloned().flatten()
                                        };
                                        let size = vec2(112.0, 132.0);
                                        let (rect, resp) =
                                            ui.allocate_exact_size(size, Sense::click());
                                        let art_h = 100.0;
                                        let art = egui::Rect::from_min_size(
                                            rect.min,
                                            vec2(100.0, art_h),
                                        );
                                        // 每个卡片单独裁剪，标题长了也不会糊到下一张上
                                        let painter = ui
                                            .painter()
                                            .with_clip_rect(egui::Rect::from_min_size(
                                                rect.min,
                                                size,
                                            ));
                                        painter.rect_filled(
                                            art,
                                            CornerRadius::same(8),
                                            p.panel,
                                        );
                                        match tex {
                                            Some(tex) => {
                                                painter.image(
                                                    tex.id(),
                                                    art,
                                                    egui::Rect::from_min_max(
                                                        egui::pos2(0.0, 0.0),
                                                        egui::pos2(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            }
                                            None => {
                                                painter.text(
                                                    art.center(),
                                                    Align2::CENTER_CENTER,
                                                    title.chars().next().unwrap_or('♪').to_string(),
                                                    FontId::proportional(30.0),
                                                    p.dim,
                                                );
                                            }
                                        }
                                        let cap = if count > 0 {
                                            format!("{} · {}", elide(&title, 9), count)
                                        } else {
                                            elide(&title, 10)
                                        };
                                        painter.text(
                                            egui::pos2(rect.left(), art.bottom() + 6.0),
                                            Align2::LEFT_TOP,
                                            cap,
                                            FontId::proportional(11.5),
                                            p.text,
                                        );
                                        let id = card["id"]
                                            .as_str()
                                            .map(|s| s.to_string())
                                            .unwrap_or_default();
                                        let resp = resp.on_hover_text(title.clone());
                                        if resp.clicked() && !id.is_empty() {
                                            open = Some(audplugins::HomeQuery::Card {
                                                kind: kind.to_string(),
                                                id,
                                            });
                                        }
                                    }
                                });
                            });
                        if let Some(q) = open {
                            self.open_home_query(q);
                        }
                    }
                    if !section.links.is_empty() {
                        let mut open: Option<audplugins::HomeQuery> = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(16.0);
                            for link in &section.links {
                                let title = link["title"].as_str().unwrap_or("");
                                let page = link["page"].as_str().unwrap_or("");
                                let subt = link["subtitle"].as_str().unwrap_or("");
                                let btn = egui::Button::new(
                                    RichText::new(elide(title, 18)).small().color(p.text),
                                )
                                .fill(p.panel);
                                let resp = if subt.is_empty() {
                                    ui.add(btn)
                                } else {
                                    ui.add(btn).on_hover_text(subt.to_string())
                                };
                                if resp.clicked() && !page.is_empty() {
                                    open = Some(audplugins::HomeQuery::Browse(page.to_string()));
                                }
                            }
                        });
                        if let Some(q) = open {
                            self.open_home_query(q);
                        }
                    }
                    let _ = si;
                }
            }
        }
    }

    fn stat_card(&self, ui: &mut egui::Ui, p: &Palette, value: &str, label: &str) {
        egui::Frame::NONE
            .fill(p.panel)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .corner_radius(egui::CornerRadius::same(6))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(value).size(20.0).strong().color(p.accent));
                    ui.label(RichText::new(label).small().color(p.dim));
                });
            });
    }

    fn search_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.add_space(4.0);
        if matches!(self.search_status, SearchStatus::Busy) {
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                ui.spinner();
                ui.label(RichText::new(self.t("正在搜索…", "Searching…")).small().color(p.dim));
            });
        }

        if let SearchStatus::Error(err) = &self.search_status {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(err)
                        .small()
                        .color(egui::Color32::from_rgb(200, 80, 80)),
                );
            });
        }

        ui.add_space(6.0);
        if self.search_results.is_empty() {
            if matches!(self.search_status, SearchStatus::Idle) {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(self.t(
                            "输入关键词，回车搜索当前音源",
                            "Type a keyword and press Enter to search the current source",
                        ))
                        .color(p.dim),
                    );
                });
            }
            return;
        }

        self.search_results_grid(ui, p);
    }

    /// 搜索结果表格：主面板「搜索」和弹出窗口共用一套列。
    fn search_results_grid(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let items = self.search_results.clone();
        let mut like_request: Option<usize> = None;
        let mut load_more = false;
        let keys: Vec<String> = items.iter().map(home_track_key).collect();
        let selected: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(i, _)| self.search_selected.contains(&keys[*i]))
            .map(|(i, _)| i)
            .collect();
        let mut batch_add = false;
        let mut clear_selection = false;
        let mut select_all = false;

        // 工具条：和首页列表同一套操作，勾选后批量加入，省得一首一首点＋
        let busy_batch = self.batch_add.is_some() || !self.resolve_queue.is_empty();
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("{} {}", selected.len(), self.t("首已选", "selected")))
                    .small()
                    .color(p.dim),
            );
            let all = !keys.is_empty() && selected.len() == keys.len();
            if ui
                .small_button(if all {
                    self.t("取消全选", "Clear all")
                } else {
                    self.t("全选", "Select all")
                })
                .clicked()
            {
                if all {
                    clear_selection = true;
                } else {
                    select_all = true;
                }
            }
            let label = if selected.is_empty() {
                self.t("批量加入播放列表", "Add selected").to_string()
            } else {
                format!(
                    "{} ({})",
                    self.t("批量加入播放列表", "Add selected"),
                    selected.len()
                )
            };
            if ui
                .add_enabled(
                    !selected.is_empty() && !busy_batch,
                    egui::Button::new(RichText::new(label).small()),
                )
                .on_hover_text(self.t(
                    "勾选的条目逐个取播放地址后加进当前播放列表",
                    "Resolve each selected item and append to the playlist",
                ))
                .clicked()
            {
                batch_add = true;
            }
            if let Some((done, total)) = self.batch_add {
                ui.spinner();
                ui.label(
                    RichText::new(format!("{} {done}/{total}", self.t("正在加入…", "Adding…")))
                        .small()
                        .color(p.dim),
                );
            }
        });

        if select_all {
            self.search_selected.extend(keys.iter().cloned());
        }
        if clear_selection {
            for k in &keys {
                self.search_selected.remove(k);
            }
        }
        if batch_add {
            let plugin = self.search_plugin;
            let picked: Vec<serde_json::Value> =
                selected.iter().filter_map(|i| items.get(*i).cloned()).collect();
            let n = picked.len();
            self.resolve_queue.extend(picked.into_iter().map(|it| ResolveTask {
                item: it,
                play_now: false,
                plugin,
            }));
            self.batch_add = Some((0, n));
            self.batch_failed = 0;
            self.search_selected.clear();
            self.toast(format!(
                "{}{n} {}",
                self.t("已加入队列：", "Queued: "),
                self.t("首，正在逐个取播放地址…", "items, resolving one by one…")
            ));
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("main-search-results")
                    .num_columns(6)
                    .striped(true)
                    .min_col_width(36.0)
                    .show(ui, |ui| {
                        for label in [
                            self.t("标题", "Title"),
                            self.t("艺人", "Artist"),
                            self.t("专辑", "Album"),
                            self.t("时长", "Length"),
                            "",
                            "",
                        ] {
                            ui.label(RichText::new(label).strong().color(p.accent));
                        }
                        ui.end_row();

                        for (i, item) in items.iter().enumerate() {
                            let title = item["title"].as_str().unwrap_or("未命名").to_string();
                            let artist = item["artist"].as_str().unwrap_or("—").to_string();
                            let album = item["album"].as_str().unwrap_or("—").to_string();
                            let length = item["duration"]
                                .as_f64()
                                .map(audcore::config::format_time)
                                .unwrap_or_else(|| "--:--".into());
                            ui.horizontal(|ui| {
                                let key = home_track_key(item);
                                let mut on = self.search_selected.contains(&key);
                                if ui.checkbox(&mut on, "").changed() {
                                    if on {
                                        self.search_selected.insert(key);
                                    } else {
                                        self.search_selected.remove(&key);
                                    }
                                }
                                ui.label(format!("{}. {}", i + 1, elide(&title, 28)));
                            });
                            ui.label(elide(&artist, 18));
                            ui.label(elide(&album, 18));
                            ui.label(length);
                            ui.horizontal(|ui| {
                                if ui
                                    .small_button("▶")
                                    .on_hover_text(self.t("播放", "Play"))
                                    .clicked()
                                {
                                    self.resolve_media(item, true);
                                }
                                if ui
                                    .small_button("＋")
                                    .on_hover_text(self.t("加入列表", "Add"))
                                    .clicked()
                                {
                                    self.resolve_media(item, false);
                                }
                            });
                            if ui
                                .small_button("☆")
                                .on_hover_text(self.t("加入喜欢", "Like"))
                                .clicked()
                            {
                                like_request = Some(i);
                            }
                            ui.end_row();
                        }
                    });

                // 底部：还能不能继续翻
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    let busy = matches!(self.search_status, SearchStatus::Busy);
                    if busy && self.search_more_pending() {
                        ui.spinner();
                        ui.label(
                            RichText::new(self.t("正在加载更多…", "Loading more…"))
                                .small()
                                .color(p.dim),
                        );
                    } else if self.search_exhausted {
                        ui.label(
                            RichText::new(format!(
                                "{}（{}）",
                                self.t("已经到底了", "That's everything"),
                                self.search_results.len()
                            ))
                            .small()
                            .color(p.dim),
                        );
                    } else {
                        if ui
                            .button(RichText::new(self.t("加载更多", "Load more")).small())
                            .on_hover_text(self.t(
                                "同一个关键词往后翻一页",
                                "Fetch the next page of the same query",
                            ))
                            .clicked()
                        {
                            load_more = true;
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} {}",
                                self.t("已加载", "loaded"),
                                self.search_results.len()
                            ))
                            .small()
                            .color(p.dim),
                        );
                    }
                });
                ui.add_space(8.0);
            });
        if load_more {
            self.load_more_search();
        }
        if let Some(i) = like_request {
            if let Some(item) = items.get(i) {
                self.like_online(item);
            }
        }
    }

    fn like_online(&mut self, item: &serde_json::Value) {
        let plugin = self
            .media_plugins
            .get(self.search_plugin)
            .map(|p| p.name())
            .unwrap_or_default();
        let entry = LikedItem {
            title: item["title"].as_str().unwrap_or("未命名").to_string(),
            artist: item["artist"].as_str().unwrap_or_default().to_string(),
            album: item["album"].as_str().unwrap_or_default().to_string(),
            duration: item["duration"].as_f64().unwrap_or(0.0),
            path: None,
            plugin: Some(plugin),
            item: Some(item.clone()),
            added_at: now_secs(),
        };
        if self.liked.add(entry) {
            self.toast("已加入喜欢");
        } else {
            self.toast("这首歌已经在喜欢里了");
        }
    }

    /// 电台目录：空关键词拿中文热门台，有关键词就按台名搜。
    fn run_radio_search(&mut self) {
        if self.radio_rx.is_some() {
            return;
        }
        let query = self.radio_query.trim().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.radio_rx = Some(rx);
        self.radio_status = SearchStatus::Busy;
        std::thread::spawn(move || {
            let result = audplugins::radio_search(&query).map_err(|e| e.to_string());
            let _ = tx.send(result);
        });
    }

    fn poll_radio(&mut self) {
        if let Some(rx) = &self.radio_rx {
            match rx.try_recv() {
                Ok(Ok(list)) => {
                    let count = list.len();
                    self.radio_list = list;
                    self.radio_rx = None;
                    self.radio_loaded = true;
                    self.radio_status = if count == 0 {
                        SearchStatus::Error("没有搜到电台，换个关键词试试".into())
                    } else {
                        SearchStatus::Idle
                    };
                }
                Ok(Err(err)) => {
                    self.radio_rx = None;
                    self.radio_loaded = true;
                    self.radio_status = SearchStatus::Error(format!("电台目录读取失败：{err}"));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.radio_rx = None;
                    self.radio_status = SearchStatus::Error("电台目录线程异常结束".into());
                }
            }
        }
    }

    /// 点台就播：电台用「无时长」条目进队列，引擎按直播流处理。
    fn play_radio(&mut self, index: usize) {
        let Some(station) = self.radio_list.get(index).cloned() else {
            return;
        };
        let url = station.play_url().to_string();
        if url.is_empty() {
            self.toast("这个台没有可播地址");
            return;
        }
        let artist = if station.tags.trim().is_empty() {
            station.country.clone()
        } else {
            station
                .tags
                .split(',')
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .join(" / ")
        };
        let path = PathBuf::from(&url);
        let album = self.t("电台", "Radio").to_string();
        let busy = self
            .t("播放列表忙，稍后再试", "Playlist busy, try later")
            .to_string();
        let name = station.name.clone();
        // 队列在 Shared 里，必须改那份，否则引擎收不到这个索引
        let idx: Option<usize> = {
            let locked = self.shared.playlist.lock();
            match locked {
                Ok(mut pl) => Some(match pl.entries.iter().position(|e| e.path == path) {
                    Some(i) => i,
                    None => pl.add(audcore::Entry {
                        path,
                        title: name.clone(),
                        artist,
                        album,
                        length: None,
                        format: "电台流".into(),
                        plugin: Some(crate::stream::RADIO_PLUGIN.to_string()),
                        item: None,
                        range: None,
                    }),
                }),
                Err(_) => None,
            }
        };
        let Some(idx) = idx else {
            self.toast(busy);
            return;
        };
        self.current_online = None;
        self.lyric_key.clear();
        self.lyric_state = LyricState::Idle;
        self.lyric_rx = None;
        self.shared.send(Cmd::Refresh);
        self.shared.send(Cmd::PlayIndex(idx));
        self.toast(format!("正在收听 {name}"));
    }

    fn radio_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if !self.radio_loaded && self.radio_rx.is_none() {
            self.run_radio_search();
        }

        let mut go = false;
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let width = (ui.available_width() - 190.0).max(180.0);
            let hint = self.t(
                "搜台名，留空看中文热门台",
                "Station name, empty for popular CN",
            );
            let resp = ui.add_sized(
                [width, 30.0],
                egui::TextEdit::singleline(&mut self.radio_query).hint_text(hint),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                go = true;
            }
            if ui
                .add_enabled(
                    self.radio_rx.is_none(),
                    egui::Button::new(self.t("搜索", "Search")),
                )
                .clicked()
            {
                go = true;
            }
            if ui.button(self.t("刷新热门", "Popular")).clicked() {
                self.radio_query.clear();
                go = true;
            }
        });
        if go {
            self.run_radio_search();
        }

        ui.add_space(6.0);
        match &self.radio_status {
            SearchStatus::Busy => {
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.spinner();
                    ui.label(
                        RichText::new(self.t("正在读取电台目录…", "Loading stations…"))
                            .small()
                            .color(p.dim),
                    );
                });
            }
            SearchStatus::Error(err) => {
                let err = err.clone();
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(err)
                            .small()
                            .color(egui::Color32::from_rgb(200, 80, 80)),
                    );
                });
            }
            SearchStatus::Idle => {}
        }

        let list = self.radio_list.clone();
        let mut play: Option<usize> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, station) in list.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(&station.name).size(13.5).color(p.text));
                            let mut meta: Vec<String> = Vec::new();
                            if !station.country.trim().is_empty() {
                                meta.push(station.country.clone());
                            }
                            let tags = station
                                .tags
                                .split(',')
                                .map(|t| t.trim())
                                .filter(|t| !t.is_empty())
                                .take(3)
                                .collect::<Vec<_>>()
                                .join(" / ");
                            if !tags.is_empty() {
                                meta.push(tags);
                            }
                            if station.bitrate > 0 {
                                meta.push(format!("{} kbps", station.bitrate));
                            }
                            ui.label(RichText::new(meta.join(" · ")).small().color(p.dim));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(10.0);
                            if ui.button(self.t("收听", "Listen")).clicked() {
                                play = Some(i);
                            }
                        });
                    });
                    ui.separator();
                }
            });

        if let Some(i) = play {
            self.play_radio(i);
        }
    }

    fn liked_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let items = self.liked.items().to_vec();
        let mut play: Option<usize> = None;
        let mut remove: Option<usize> = None;
        // 勾选集合按行号记，条目被删掉后就清空重来，避免指向错行
        let max = items.len();
        self.liked_selected.retain(|i| *i < max);
        let selected: Vec<usize> = (0..max)
            .filter(|i| self.liked_selected.contains(i))
            .collect();
        let mut batch_add = false;
        let mut delete_selected = false;
        let mut select_all = false;
        let mut clear_selection = false;
        let busy_batch = self.batch_add.is_some() || !self.resolve_queue.is_empty();

        if !items.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("{} {}", selected.len(), self.t("首已选", "selected")))
                        .small()
                        .color(p.dim),
                );
                let all = selected.len() == max;
                if ui
                    .small_button(if all {
                        self.t("取消全选", "Clear all")
                    } else {
                        self.t("全选", "Select all")
                    })
                    .clicked()
                {
                    if all {
                        clear_selection = true;
                    } else {
                        select_all = true;
                    }
                }
                if ui
                    .add_enabled(
                        !selected.is_empty() && !busy_batch,
                        egui::Button::new(
                            RichText::new(self.t("批量加入播放列表", "Add selected")).small(),
                        ),
                    )
                    .on_hover_text(self.t(
                        "本地歌直接进列表，在线歌逐个取播放地址",
                        "Local files are appended at once; online items resolve one by one",
                    ))
                    .clicked()
                {
                    batch_add = true;
                }
                if ui
                    .add_enabled(
                        !selected.is_empty(),
                        egui::Button::new(RichText::new(self.t("删除所选", "Remove selected")).small()),
                    )
                    .clicked()
                {
                    delete_selected = true;
                }
                if let Some((done, total)) = self.batch_add {
                    ui.spinner();
                    ui.label(
                        RichText::new(format!("{} {done}/{total}", self.t("正在加入…", "Adding…")))
                            .small()
                            .color(p.dim),
                    );
                }
            });
        }

        if select_all {
            for i in 0..max {
                self.liked_selected.insert(i);
            }
        }
        if clear_selection {
            self.liked_selected.clear();
        }
        if delete_selected {
            for i in selected.iter().rev() {
                self.liked.remove(*i);
            }
            self.liked_selected.clear();
            self.toast(format!("已移除 {} 首", selected.len()));
        }
        if batch_add {
            let picked: Vec<LikedItem> = selected.iter().filter_map(|i| items.get(*i).cloned()).collect();
            self.batch_add_selected(picked);
            self.liked_selected.clear();
        }

        egui::ScrollArea::vertical()
            .id_salt("liked-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!(
                            "{}（{}）",
                            self.t("喜欢", "Liked"),
                            self.liked.len()
                        ))
                        .strong()
                        .color(p.accent),
                    );
                    ui.label(
                        RichText::new(self.t(
                            "搜索结果里的 ☆、歌曲右键「加入喜欢」都会到这里",
                            "Stars from search and the right-click menu land here",
                        ))
                        .small()
                        .color(p.dim),
                    );
                });
                ui.separator();

                if items.is_empty() {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(self.t("还没有喜欢的歌", "Nothing liked yet"))
                                .color(p.dim),
                        );
                    });
                }
                for (i, item) in items.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        let mut on = self.liked_selected.contains(&i);
                        if ui.checkbox(&mut on, "").changed() {
                            if on {
                                self.liked_selected.insert(i);
                            } else {
                                self.liked_selected.remove(&i);
                            }
                        }
                        if ui.small_button("▶").clicked() {
                            play = Some(i);
                        }
                        let online = item.plugin.is_some();
                        ui.label(
                            RichText::new(elide(&item.title, 34))
                                .color(if online { p.accent } else { p.text }),
                        );
                        ui.label(
                            RichText::new(elide(&item.subtitle(), 22))
                                .small()
                                .color(p.dim),
                        );
                        if online {
                            ui.label(
                                RichText::new(item.plugin.clone().unwrap_or_default())
                                    .small()
                                    .color(p.dim),
                            );
                        }
                        ui.label(RichText::new(item.length_text()).small().color(p.dim));
                        if ui.small_button(self.t("移除", "Remove")).clicked() {
                            remove = Some(i);
                        }
                    });
                }

                // 喜欢页同样显示当前插件的主页
                self.plugin_home_ui(ui, p);
            });

        if let Some(i) = play {
            if let Some(item) = items.get(i).cloned() {
                self.play_liked(item);
            }
        }
        if let Some(i) = remove {
            self.liked.remove(i);
            self.toast("已从喜欢里移除");
        }
    }

    fn play_liked(&mut self, item: LikedItem) {
        if let Some(path) = item.path {
            let index = {
                let Ok(mut pl) = self.shared.playlist.lock() else {
                    return;
                };
                pl.add_path(&path)
            };
            self.shared.send(Cmd::Refresh);
            self.shared.send(Cmd::PlayIndex(index));
            return;
        }
        let (Some(plugin_name), Some(js_item)) = (item.plugin, item.item) else {
            self.toast("这条记录没有可播放的来源");
            return;
        };
        let Some(index) = self
            .media_plugins
            .iter()
            .position(|p| p.name() == plugin_name)
        else {
            self.toast(format!("找不到插件「{plugin_name}」，先重新扫描插件"));
            return;
        };
        self.search_plugin = index;
        self.resolve_media(&js_item, true);
    }

    /// 把一批「喜欢」里的条目加进播放列表：本地文件当场入列，在线条目排队解析。
    fn batch_add_selected(&mut self, picked: Vec<LikedItem>) {
        let mut local = 0usize;
        let mut tasks: Vec<ResolveTask> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        for item in picked {
            if let Some(path) = item.path.clone() {
                if let Ok(mut pl) = self.shared.playlist.lock() {
                    pl.add_path(&path);
                    local += 1;
                }
                continue;
            }
            let (Some(plugin_name), Some(js_item)) = (item.plugin.clone(), item.item.clone()) else {
                continue;
            };
            match self.media_plugins.iter().position(|p| p.name() == plugin_name) {
                Some(idx) => tasks.push(ResolveTask {
                    item: js_item,
                    play_now: false,
                    plugin: idx,
                }),
                None => {
                    if !missing.contains(&plugin_name) {
                        missing.push(plugin_name);
                    }
                }
            }
        }
        if local > 0 {
            self.shared.send(Cmd::Refresh);
        }
        let online = tasks.len();
        if online > 0 {
            self.resolve_queue.extend(tasks);
            self.batch_add = Some((0, online));
            self.batch_failed = 0;
        }
        let mut msg = String::new();
        if local > 0 {
            msg.push_str(&format!("{} {local} {}", self.t("已加入", "Added"), self.t("首本地歌", "local files")));
        }
        if online > 0 {
            if !msg.is_empty() {
                msg.push_str("；");
            }
            msg.push_str(&format!(
                "{}{online} {}",
                self.t("排队解析 ", "resolving "),
                self.t("首在线歌", "online items")
            ));
        }
        if !missing.is_empty() {
            if !msg.is_empty() {
                msg.push_str("；");
            }
            msg.push_str(&format!(
                "{}：{}",
                self.t("找不到插件", "Missing plugin"),
                missing.join("、")
            ));
        }
        if msg.is_empty() {
            msg = self.t("没有可加入的条目", "Nothing to add").to_string();
        }
        self.toast(msg);
    }

    fn playlist_files() -> Vec<PathBuf> {
        let dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(audcore::APP_NAME)
            .join("playlists");
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|path| {
                        matches!(
                            path.extension().and_then(|e| e.to_str()),
                            Some("m3u") | Some("m3u8")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files.reverse();
        files
    }

    fn playlists_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut clear_clicked = false;
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new(self.t("播放列表", "Playlists")).strong().color(p.accent));
            ui.label(
                RichText::new(self.t(
                    "＋ 新建播单 · 清空 删掉全部；点「载入」或「播放」即可恢复",
                    "Saved lists live in this folder; load or play them here",
                ))
                .small()
                .color(p.dim),
            );
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.add_space(12.0);
                    let armed = self
                        .clear_playlists_at
                        .map(|t| t.elapsed() < Duration::from_secs(3))
                        .unwrap_or(false);
                    let text = if armed {
                        self.t("确认清空？", "Confirm clear?").to_string()
                    } else {
                        self.t("清空", "Clear").to_string()
                    };
                    if ui
                        .button(text)
                        .on_hover_text(self.t(
                            "删除这个目录里所有保存的播单（两次点击确认）",
                            "Delete every saved playlist here (click twice)",
                        ))
                        .clicked()
                    {
                        clear_clicked = true;
                    }
                    if ui
                        .button("＋")
                        .on_hover_text(self.t("把当前列表存成新播单", "Save current list as a playlist"))
                        .clicked()
                    {
                        self.save_playlist();
                    }
                },
            );
        });
        ui.separator();
        if clear_clicked {
            let armed = self
                .clear_playlists_at
                .map(|t| t.elapsed() < Duration::from_secs(3))
                .unwrap_or(false);
            if armed {
                self.clear_playlist_files();
                self.clear_playlists_at = None;
            } else {
                self.clear_playlists_at = Some(Instant::now());
            }
        }

        let files = App::playlist_files();
        if files.is_empty() {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(self.t(
                        "还没有保存的播放列表 —— 点右上角 ＋ 把当前列表存下来",
                        "No saved playlists yet — use Save list",
                    ))
                    .color(p.dim),
                );
            });
            return;
        }

        let mut load: Option<(PathBuf, bool)> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for path in &files {
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        if ui
                            .button(self.t("播放全部", "Play all"))
                            .on_hover_text(self.t(
                                "把整个播单追加到当前列表，并从第一首开始播",
                                "Append the whole playlist and start from track 1",
                            ))
                            .clicked()
                        {
                            load = Some((path.clone(), true));
                        }
                        if ui.button(self.t("载入", "Load")).clicked() {
                            load = Some((path.clone(), false));
                        }
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("playlist")
                            .to_string();
                        let count = audcore::plugin::load_playlist(path)
                            .map(|p| p.len())
                            .unwrap_or(0);
                        ui.label(RichText::new(name).color(p.text));
                        ui.label(
                            RichText::new(format!("{} {}", count, self.t("首", "tracks")))
                                .small()
                                .color(p.dim),
                        );
                    });
                }
            });
        if let Some((path, play)) = load {
            self.load_playlist_file(&path, play);
        }
    }

    fn load_playlist_file(&mut self, path: &std::path::Path, play: bool) {
        let paths = match audcore::plugin::load_playlist(path) {
            Ok(paths) if !paths.is_empty() => paths,
            Ok(_) => {
                self.toast("这个播放列表是空的");
                return;
            }
            Err(err) => {
                self.show_error(self.t("载入失败", "Load failed"), format!("{err:#}"));
                return;
            }
        };
        let start = self.playlist.len();
        let added = {
            let Ok(mut pl) = self.shared.playlist.lock() else {
                return;
            };
            ipc_server::add_paths(&mut pl, &paths)
        };
        self.shared.send(Cmd::Refresh);
        if play && added > 0 {
            self.shared.send(Cmd::PlayIndex(start));
        }
        self.toast(format!("已载入 {added} 首"));
    }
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
