//! lyrics —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    /// 歌词页：可切对齐方式（居左/居中/居右）与「滚动歌词 / 卡拉OK」两种模式。
    pub(super) fn lyrics_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
    pub(super) fn karaoke_view(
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
    pub(super) fn current_lyric_key(&self) -> String {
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
    pub(super) fn lyric_plugin(&self) -> Vec<audplugins::OnlinePlugin> {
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
    pub(super) fn fetch_local_lyric(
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
    pub(super) fn plugin_id_cache_path() -> std::path::PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(audcore::APP_NAME)
            .join("local")
            .join("plugin-ids.json")
    }

    pub(super) fn plugin_id_cache()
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

    pub(super) fn plugin_id_cached(plugin: &str, title: &str) -> Option<String> {
        let key = format!("{plugin}｜{title}");
        Self::plugin_id_cache().lock().ok()?.get(&key).cloned()
    }

    pub(super) fn plugin_id_remember(plugin: &str, title: &str, id: &str) {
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
    pub(super) fn plugin_local_id(plugin: &audplugins::OnlinePlugin, title: &str) -> Option<String> {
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

    pub(super) fn plugin_local_id_lookup(plugin: &audplugins::OnlinePlugin, title: &str) -> Option<String> {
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

    pub(super) fn start_lyric_load(&mut self) {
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
}
