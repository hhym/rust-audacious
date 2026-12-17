//! playlists —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    pub(super) fn liked_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn play_liked(&mut self, item: LikedItem) {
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
    pub(super) fn batch_add_selected(&mut self, picked: Vec<LikedItem>) {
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

    pub(super) fn playlist_files() -> Vec<PathBuf> {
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

    pub(super) fn playlists_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn load_playlist_file(&mut self, path: &std::path::Path, play: bool) {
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
