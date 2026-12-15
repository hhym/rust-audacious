//! 本地音乐伪源。
//!
//! 它不是真插件（没有 JS 沙箱、没有网络），而是把「本地文件」聚成一个音源：界面把它
//! 当成普通在线插件放到音源列表第一位，于是搜索框、首页、批量加入、喜欢这些流程
//! 全都不用另写一套，本地歌和在线歌走同一条路径。
//!
//! 内容由宿主推进来（`set_tracks`）：当前播放列表里的本地文件、「喜欢」里的本地文件、
//! 已保存歌单里的本地文件，三处去重后合并。宿主侧数据变了就重新推一次，这里只负责
//! 过滤、排序和出条目。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde_json::{json, Value};

use crate::{HomePage, HomeQuery, HomeSection};

/// 界面上的名字：不带 `· MusicFree` 之类的后缀，一眼看出是本地。
pub const LOCAL_NAME: &str = "本地音乐";
/// 伪插件没有真目录，用配置目录下的同名路径记账（停用列表、检测记录都按路径存）。
pub const LOCAL_ID: &str = "local-music";
/// 一次返回多少条（搜索翻页、首页都给这个量级）。
pub const PAGE: usize = 100;
/// 首页「本地歌曲」最多铺多少条，避免几千首时首帧太慢。
const HOME_LIMIT: usize = 300;

/// 一首本地曲目。字段来自宿主的 `Entry` / `LikedItem`，不再回读标签。
#[derive(Clone, Debug)]
pub struct LocalTrack {
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub length: Option<f64>,
    pub format: String,
}

impl LocalTrack {
    /// 归一成和 MusicFree / MyGo 一样的条目形状，界面各处按同一套字段取值。
    pub fn item(&self) -> Value {
        let path = self.path.to_string_lossy().to_string();
        let title = if self.title.trim().is_empty() {
            self.path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.clone())
        } else {
            self.title.clone()
        };
        json!({
            "id": path,
            "path": path,
            "title": title,
            "artist": self.artist,
            "album": if self.album.trim().is_empty() { "本地".to_string() } else { self.album.clone() },
            "duration": self.length,
            "artwork": "",
            "format": self.format,
            // 宿主据此判断「这条不用去找在线地址，直接按本地文件入列」
            "source": "local",
        })
    }

    fn haystack(&self) -> String {
        format!(
            "{} {} {} {}",
            self.title,
            self.artist,
            self.album,
            self.path.to_string_lossy()
        )
        .to_lowercase()
    }

    fn folder(&self) -> String {
        self.path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

/// 伪源的句柄：克隆便宜，宿主和插件列表各持一份，内容共享。
#[derive(Clone)]
pub struct LocalSource {
    tracks: Arc<RwLock<Vec<LocalTrack>>>,
    path: PathBuf,
}

impl Default for LocalSource {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSource {
    pub fn new() -> Self {
        let path = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(audcore::APP_NAME)
            .join(LOCAL_ID);
        Self {
            tracks: Arc::new(RwLock::new(Vec::new())),
            path,
        }
    }

    /// 伪路径：只用来在「停用插件」「检测结论」这些按路径记账的地方占个位。
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &'static str {
        LOCAL_NAME
    }

    /// 宿主推最新的一份本地曲目（已去重、按需要的顺序排好）。
    pub fn set_tracks(&self, tracks: Vec<LocalTrack>) {
        if let Ok(mut guard) = self.tracks.write() {
            *guard = tracks;
        }
    }

    pub fn len(&self) -> usize {
        self.tracks.read().map(|t| t.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn snapshot(&self) -> Vec<LocalTrack> {
        self.tracks
            .read()
            .map(|t| t.clone())
            .unwrap_or_default()
    }

    /// 搜索：空白分隔的多个关键词全部命中才算（标题、艺人、专辑、路径都参与）。
    pub fn search(&self, query: &str, offset: u64) -> Vec<Value> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let tracks = self.snapshot();
        let mut out = Vec::new();
        let mut skipped = 0u64;
        for track in &tracks {
            if !terms.is_empty() {
                let hay = track.haystack();
                if !terms.iter().all(|t| hay.contains(t)) {
                    continue;
                }
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            out.push(track.item());
            if out.len() >= PAGE {
                break;
            }
        }
        out
    }

    /// 本地曲目的播放地址就是文件路径本身；宿主看到 `source: local` 会直接按文件入列。
    pub fn media(&self, item: &Value) -> anyhow::Result<String> {
        let path = item["path"].as_str().unwrap_or_default();
        if path.is_empty() {
            anyhow::bail!("本地条目缺少文件路径");
        }
        if !Path::new(path).is_file() {
            anyhow::bail!("本地文件不存在：{path}");
        }
        Ok(path.to_string())
    }

    /// 歌词：同名 `.lrc`，其次音频文件里内嵌的歌词标签。
    pub fn lyric(&self, item: &Value) -> anyhow::Result<Value> {
        let path = item["path"].as_str().unwrap_or_default();
        if path.is_empty() {
            anyhow::bail!("本地条目缺少文件路径");
        }
        let text = audcore::tags::read_lyric(Path::new(path))
            .ok_or_else(|| anyhow::anyhow!("本地文件没有歌词：放一个同名 .lrc，或写入歌词标签"))?;
        Ok(json!({ "lyrics": text }))
    }

    /// 首页：本地歌曲 + 本地歌手 + 按文件夹。
    pub fn home(&self) -> HomePage {
        self.page_root()
    }

    pub fn query(&self, query: &HomeQuery) -> anyhow::Result<HomePage> {
        match query {
            HomeQuery::Root => Ok(self.page_root()),
            HomeQuery::Browse(page) => Ok(self.page_browse(page.parse().unwrap_or(1))),
            HomeQuery::Card { kind, id } => self.page_card(kind, id),
        }
    }

    fn page_root(&self) -> HomePage {
        let tracks = self.snapshot();
        let mut page = HomePage {
            title: LOCAL_NAME.to_string(),
            subtitle: if tracks.is_empty() {
                "还没有本地歌曲：把文件或文件夹加进播放列表，这里会自动收进来".to_string()
            } else {
                format!("{} 首本地歌曲", tracks.len())
            },
            sections: Vec::new(),
        };
        if tracks.is_empty() {
            return page;
        }

        // 本地歌手：按曲目数排前 24 位，「未知艺人」不单独建卡
        let mut artists: Vec<(String, usize)> = Vec::new();
        for track in &tracks {
            let name = track.artist.trim();
            if name.is_empty() {
                continue;
            }
            match artists.iter_mut().find(|(a, _)| a == name) {
                Some((_, count)) => *count += 1,
                None => artists.push((name.to_string(), 1)),
            }
        }
        artists.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let artist_cards: Vec<Value> = artists
            .iter()
            .take(24)
            .map(|(name, count)| {
                json!({
                    "kind": "artist",
                    "id": name,
                    "title": name,
                    "cover": "",
                    "subtitle": format!("{count} 首"),
                    "count": count,
                })
            })
            .collect();
        if !artist_cards.is_empty() {
            page.sections.push(HomeSection {
                title: "本地歌手".into(),
                cards: artist_cards,
                ..Default::default()
            });
        }

        // 按文件夹：同一目录里 ≥2 首才建卡，避免一堆单曲目录把首屏占满
        let mut folders: Vec<(String, usize)> = Vec::new();
        for track in &tracks {
            let dir = track.folder();
            if dir.is_empty() {
                continue;
            }
            match folders.iter_mut().find(|(d, _)| *d == dir) {
                Some((_, count)) => *count += 1,
                None => folders.push((dir, 1)),
            }
        }
        folders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let folder_cards: Vec<Value> = folders
            .iter()
            .filter(|(_, count)| *count >= 2)
            .take(24)
            .map(|(dir, count)| {
                json!({
                    "kind": "folder",
                    "id": dir,
                    "title": Path::new(dir)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| dir.clone()),
                    "cover": "",
                    "subtitle": format!("{count} 首"),
                    "count": count,
                })
            })
            .collect();
        if !folder_cards.is_empty() {
            page.sections.push(HomeSection {
                title: "按文件夹".into(),
                cards: folder_cards,
                ..Default::default()
            });
        }

        page.sections.push(HomeSection {
            title: "本地歌曲".into(),
            tracks: tracks.iter().take(HOME_LIMIT).map(LocalTrack::item).collect(),
            ..Default::default()
        });
        page
    }

    fn page_browse(&self, page: u32) -> HomePage {
        let start = (page.saturating_sub(1) as usize) * HOME_LIMIT;
        let tracks = self.snapshot();
        let slice: Vec<Value> = tracks
            .iter()
            .skip(start)
            .take(HOME_LIMIT)
            .map(LocalTrack::item)
            .collect();
        let mut out = HomePage {
            title: format!("本地歌曲 · 第 {} 页", page.max(1)),
            subtitle: format!("共 {} 首", tracks.len()),
            sections: Vec::new(),
        };
        if !slice.is_empty() {
            out.sections.push(HomeSection {
                title: "本地歌曲".into(),
                tracks: slice,
                ..Default::default()
            });
        }
        out
    }

    fn page_card(&self, kind: &str, id: &str) -> anyhow::Result<HomePage> {
        let tracks = self.snapshot();
        let picked: Vec<&LocalTrack> = match kind {
            "artist" => tracks.iter().filter(|t| t.artist.trim() == id).collect(),
            "folder" => tracks.iter().filter(|t| t.folder() == id).collect(),
            other => anyhow::bail!("本地音乐没有 {other} 这类页面"),
        };
        let title = if kind == "folder" {
            Path::new(id)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| id.to_string())
        } else {
            id.to_string()
        };
        let mut page = HomePage {
            title,
            subtitle: format!("{} 首", picked.len()),
            sections: Vec::new(),
        };
        if !picked.is_empty() {
            page.sections.push(HomeSection {
                title: "本地歌曲".into(),
                tracks: picked.iter().take(HOME_LIMIT).map(|t| t.item()).collect(),
                ..Default::default()
            });
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, artist: &str, path: &str) -> LocalTrack {
        LocalTrack {
            path: PathBuf::from(path),
            title: title.into(),
            artist: artist.into(),
            album: "专辑".into(),
            length: Some(180.0),
            format: "MP3".into(),
        }
    }

    #[test]
    fn search_matches_all_terms_and_pages() {
        let source = LocalSource::new();
        source.set_tracks(vec![
            track("夜的第七章", "周杰伦", "/m/a.mp3"),
            track("晴天", "周杰伦", "/m/b.mp3"),
            track("海阔天空", "Beyond", "/m/c.mp3"),
        ]);
        assert_eq!(source.search("周杰伦", 0).len(), 2);
        assert_eq!(source.search("周杰伦 晴天", 0).len(), 1);
        assert_eq!(source.search("", 2).len(), 1);
        assert_eq!(source.search("不存在", 0).len(), 0);
    }

    #[test]
    fn item_marks_local_source() {
        let value = track("晴天", "周杰伦", "/m/b.mp3").item();
        assert_eq!(value["source"], "local");
        assert_eq!(value["path"], "/m/b.mp3");
        assert_eq!(value["album"], "专辑");
    }

    #[test]
    fn home_groups_artists_and_folders() {
        let source = LocalSource::new();
        source.set_tracks(vec![
            track("夜的第七章", "周杰伦", "/m/a.mp3"),
            track("晴天", "周杰伦", "/m/b.mp3"),
            track("海阔天空", "Beyond", "/m/c.mp3"),
        ]);
        let page = source.home();
        let titles: Vec<&str> = page.sections.iter().map(|s| s.title.as_str()).collect();
        assert!(titles.contains(&"本地歌手"));
        assert!(titles.contains(&"本地歌曲"));
        // 两张周杰伦 + 一张 Beyond：都进歌手卡，卡里按曲目数降序
        let artists = page.sections.iter().find(|s| s.title == "本地歌手").unwrap();
        assert_eq!(artists.cards[0]["id"], "周杰伦");
    }
}
/// 把本地曲目导出成 MyGo 规范里的「本地曲库索引」：
/// `<config>/audacious-rs/local/index.json`。
///
/// 歌词插件（LRCLib Lyrics 这类）按 id 去这张表里查标题 / 艺人 / 时长，
/// 所以本地歌想用插件找歌词，这张表必须先落地。id 直接用文件路径，
/// 和宿主调用 `lyrics({ id })` 时传的值一致。
/// 国内老曲库常见「0091董文华 - 军港之夜」这种文件名，ID3 里艺人常是空的。
/// 拆出干净的艺人和歌名，在线歌词库（LRCLib）才搜得到。
pub fn split_title_artist(title: &str, artist: &str) -> (String, String) {
    let artist = artist.trim();
    if !artist.is_empty() && artist != "—" {
        return (title.trim().to_string(), artist.to_string());
    }
    let mut rest = title.trim();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        rest = rest[digits.len()..].trim_start();
    }
    if let Some((left, right)) = rest.split_once(" - ") {
        let left = left.trim();
        let right = right.trim();
        if !left.is_empty() && !right.is_empty() {
            return (right.to_string(), left.to_string());
        }
    }
    (title.trim().to_string(), String::new())
}

pub fn write_index(tracks: &[LocalTrack]) -> std::io::Result<usize> {
    let file = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(audcore::APP_NAME)
        .join("local")
        .join("index.json");
    // 曲库来自"播放列表里的本地文件 + 喜欢"，队列一旦只剩几首就会把整张表写没，
    // 所以这里做增量合并：旧表里还存在的文件保留，新的一批覆盖同路径的旧行。
    let mut merged: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(&file) {
        if let Ok(old) = serde_json::from_str::<Value>(&text) {
            let old_rows = match old.get("tracks").and_then(|v| v.as_array()) {
                Some(rows) => rows.clone(),
                // 兼容更早的裸数组格式
                None => old.as_array().cloned().unwrap_or_default(),
            };
            for mut row in old_rows {
                let Some(path) = row.get("path").and_then(|v| v.as_str()) else { continue };
                if path.trim().is_empty() || !Path::new(path).is_file() {
                    continue;
                }
                let path = path.to_string();
                // 早期版本把时长写成秒；LRC Lib 插件按毫秒读（它会 /1000 再请求），
                // 秒值会被算成 0 秒，LRCLib 直接回 400。这里把老表就地换算成毫秒。
                let ms = row.get("duration").and_then(|v| v.as_i64()).unwrap_or(0);
                if ms > 0 && ms < 7_200 {
                    row["duration"] = serde_json::json!(ms * 1000);
                }
                merged.insert(path, row);
            }
        }
    }
    for track in tracks {
        let path = track.path.to_string_lossy().to_string();
        // 在线条目的 path 是 http 链接，空路径多半是没地址的条目，都不该进这张本地表
        if path.trim().is_empty() || path.starts_with("http://") || path.starts_with("https://") {
            continue;
        }
        let (title, artist) = split_title_artist(&track.title, &track.artist);
        merged.insert(
            path.clone(),
            json!({
                "id": path,
                "path": path,
                "title": title,
                "artist": artist,
                "album": track.album,
                // 时长按毫秒写（int64）：LRCLib 的 helper 原样透传这张表，插件再除 1000 去查，
                // 写成秒会被当成 0 秒，取词第一步就被 LRCLib 判 400
                "duration": (track.length.unwrap_or(0.0) * 1000.0).round() as i64,
                "cover": "",
            }),
        );
    }
    let rows: Vec<Value> = merged.into_values().collect();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // LRCLib 的 read-index helper 解的是 {"tracks":[...]}，裸数组会被 Go 侧直接判错
    let text = serde_json::to_string(&json!({ "tracks": rows })).unwrap_or_else(|_| "{\"tracks\":[]}".into());
    std::fs::write(&file, text)?;
    Ok(rows.len())
}
