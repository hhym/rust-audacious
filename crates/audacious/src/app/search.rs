//! search —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    pub(super) fn poll_media_channels(&mut self, ctx: &egui::Context) {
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

    pub(super) fn start_search(&mut self) {
        self.search_page = 0;
        self.search_exhausted = false;
        self.run_search(1, false);
    }

    /// 当前进行中的请求是不是「加载更多」（用来决定底部显示 spinner 还是按钮）。
    pub(super) fn search_more_pending(&self) -> bool {
        self.search_more
    }

    /// 结果列表底部的「加载更多」：同一个关键词往后翻一页。
    pub(super) fn load_more_search(&mut self) {
        if self.search_rx.is_some() || self.search_exhausted || self.search_page == 0 {
            return;
        }
        self.run_search(self.search_page + 1, true);
    }

    /// 真正起线程去搜。`more = true` 时结果会追加到现有列表后面。
    pub(super) fn run_search(&mut self, page: u32, more: bool) {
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
    pub(super) fn resolve_media(&mut self, item: &serde_json::Value, play_now: bool) {
        self.resolve_with(item, play_now, self.search_plugin);
    }

    /// 指定插件解析播放地址（喜欢页的条目可能来自不同插件）。
    pub(super) fn resolve_with(&mut self, item: &serde_json::Value, play_now: bool, plugin_index: usize) {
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

    pub(super) fn search_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn search_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
    pub(super) fn search_results_grid(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn like_online(&mut self, item: &serde_json::Value) {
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
}
