//! radio —— 从 `app.rs` 拆出来的页面/逻辑，行为与拆分前一致。

use super::*;

impl App {
    /// 电台目录：空关键词拿中文热门台，有关键词就按台名搜。
    pub(super) fn run_radio_search(&mut self) {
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

    pub(super) fn poll_radio(&mut self) {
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
    pub(super) fn play_radio(&mut self, index: usize) {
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

    pub(super) fn radio_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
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
}
