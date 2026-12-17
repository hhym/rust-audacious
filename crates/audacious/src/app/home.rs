//! home —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    /// 打开首页里的一个子页（歌单 / 榜单 / 分类）。
    pub(super) fn open_home_query(&mut self, query: audplugins::HomeQuery) {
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
    pub(super) fn home_back(&mut self) {
        if self.home_stack.pop().is_some() {
            self.home = None;
            self.home_error = None;
            self.home_rx = None;
            self.load_home();
        }
    }

    /// 请求一张封面（同一个 URL 只下一次）。
    pub(super) fn ensure_cover(&mut self, ctx: &egui::Context, url: &str) {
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
    pub(super) fn poll_covers(&mut self, ctx: &egui::Context) {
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
    pub(super) fn poll_home(&mut self) {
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
    pub(super) fn load_home(&mut self) {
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

    /// 按专辑视图：列出这张专辑里的曲目，点一行直接播。
    pub(super) fn album_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn home_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
    pub(super) fn plugin_home_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn stat_card(&self, ui: &mut egui::Ui, p: &Palette, value: &str, label: &str) {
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
}
