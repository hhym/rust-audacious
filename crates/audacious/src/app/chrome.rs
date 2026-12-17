//! chrome —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    pub(super) fn menubar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn toolbar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn statusbar_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn playlist_panel(&mut self, ctx: &egui::Context, p: &Palette) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(p.bg))
            .show(ctx, |ui| {
                self.playlist_table(ui, p);
            });
    }

    /// 歌曲页顶部：全选 / 取消选择 / 删除所选。
    pub(super) fn songs_toolbar(&mut self, ui: &mut egui::Ui, p: &Palette) {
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

    pub(super) fn playlist_table(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
    pub(super) fn nowband_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn mini_ui(&mut self, ctx: &egui::Context, _p: &Palette) {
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
}
