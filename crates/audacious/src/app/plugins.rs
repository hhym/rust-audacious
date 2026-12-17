//! plugins —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    pub(super) fn collect_plugins(&self) -> Vec<audcore::plugin::PluginInfo> {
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

    /// 把插件列表同步给引擎要用的注册表（克隆很便宜，插件内部是 Arc）。
    pub(super) fn sync_plugin_registry(&self) {
        if let Ok(mut reg) = self.plugin_registry.lock() {
            *reg = self.media_plugins.clone();
        }
    }

    pub(super) fn reload_media_plugins(&mut self) {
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
    pub(super) fn plugin_disabled(&self, plugin: &audplugins::OnlinePlugin) -> bool {
        self.config.disabled_plugins.iter().any(|p| p == plugin.path())
    }

    pub(super) fn toggle_plugin_disabled(&mut self, plugin: &audplugins::OnlinePlugin) {
        let path = plugin.path().to_path_buf();
        if let Some(pos) = self.config.disabled_plugins.iter().position(|p| *p == path) {
            self.config.disabled_plugins.remove(pos);
        } else {
            self.config.disabled_plugins.push(path);
        }
        let _ = self.config.save();
    }

    pub(super) fn start_plugin_check(&mut self, name: String, plugin: audplugins::OnlinePlugin) {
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
    pub(super) fn poll_plugin_check(&mut self) {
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
    pub(super) fn remember_check(&mut self, name: &str, ok: bool, detail: &str) {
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

    pub(super) fn plugins_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    /// 「选 zip / 选文件夹」的小浏览窗口：选中后直接安装。
    pub(super) fn plugin_pick_ui(&mut self, ctx: &egui::Context, p: &Palette) {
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

    /// 插件选择弹层：每页 8 个，底部翻页。
    pub(super) fn plugin_picker_ui(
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
}
