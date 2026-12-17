//! settings —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    /// 贴着主题按钮弹出的小菜单，三选一，点完立即换肤并存盘。
    pub(super) fn theme_menu_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn set_theme(&mut self, t: audcore::Theme) {
        if self.config.theme == t {
            return;
        }
        self.config.theme = t;
        // 让下一帧的 style_key 检查发现变化并重刷 style
        let _ = self.config.save();
    }

    pub(super) fn settings_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn eq_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    /// 错误弹窗：居中、带标题、正文可滚动可选中，点关闭才消失。
    pub(super) fn error_dialog_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    pub(super) fn about_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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
    pub(super) fn failures_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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
}
