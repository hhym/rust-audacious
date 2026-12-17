//! sidebar —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    /// 主面板：左侧导航栏 + 顶部搜索条 + 内容区。
    pub(super) fn main_panel(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn sidebar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn sidebar_tab(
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
    pub(super) fn config_accent(&self) -> Color32 {
        self.pal().accent
    }

    /// 当前这套配色：跟随封面的强调色会盖掉配置里的 `accent`。
    pub(super) fn pal(&self) -> theme::Palette {
        match self.cover_accent_rgb {
            Some(a) if self.config.cover_accent => {
                theme::palette_for(self.config.theme, a)
            }
            _ => theme::palette(&self.config),
        }
    }

    /// 换曲时重新从封面挑主色，同一张专辑走缓存。
    pub(super) fn refresh_cover_accent(&mut self) {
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
    pub(super) fn current_liked_entry(&self) -> Option<LikedItem> {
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

    pub(super) fn current_liked(&self) -> bool {
        self.current_liked_entry()
            .map(|it| self.liked.contains(&it))
            .unwrap_or(false)
    }

    /// 迷你播放器那颗心：已收藏就从「喜欢」里移除，没收藏就加进去。
    pub(super) fn toggle_current_liked(&mut self) {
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
    pub(super) fn current_round_cover(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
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
    pub(super) fn current_cover(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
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

    pub(super) fn album_counts_btn_count(&self) -> usize {
        self.album_counts()
            .iter()
            .find(|(name, _)| name == &self.album_filter)
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    pub(super) fn album_counts(&self) -> Vec<(String, usize)> {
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
    pub(super) fn top_search_bar(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn page_header(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
}
