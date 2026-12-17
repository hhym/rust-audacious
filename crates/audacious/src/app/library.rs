//! library —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    pub(super) fn add_paths(&mut self, paths: &[PathBuf]) {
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
    pub(super) fn poll_scan(&mut self) {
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
    pub(super) fn clear_playlist_files(&mut self) {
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

    pub(super) fn save_playlist(&mut self) {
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

    /// 重新收一遍本地曲目：播放列表里的本地文件 + 「喜欢」里的本地文件，按路径去重。
    /// 只搬已有的 `Entry` / `LikedItem` 字段，不回读标签，所以可以频繁调用。
    pub(super) fn refresh_local_source(&mut self) {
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
    pub(super) fn install_local_source(&mut self) {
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
    pub(super) fn add_local_item(&mut self, item: &serde_json::Value, play_now: bool) {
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

    pub(super) fn browser_ui(&mut self, ctx: &egui::Context, p: &Palette) -> Vec<PathBuf> {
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
