//! 退出时留住播放队列，下次启动再接上。
//!
//! 队列写进 `<config>/audacious-rs/queue.json`。之所以不用 M3U：
//! M3U 只有路径，装不下「这条在线歌是哪个插件给的、原始条目长什么样」，
//! 存下去就是一张过期票，下次点开必然 403。

use std::path::PathBuf;

use audcore::Playlist;
use serde::{Deserialize, Serialize};

/// `queue.json` 的路径。
pub fn path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(audcore::APP_NAME)
        .join("queue.json")
}

#[derive(Serialize, Deserialize)]
struct SessionFile {
    version: u32,
    playlist: Playlist,
    /// 退出时已经播到第几秒（下次点同一首可以从这里续上）
    #[serde(default)]
    position: f64,
}

/// 存一份队列快照。空列表时删掉文件，免得下次启动恢复一个空队列。
pub fn save(playlist: &Playlist, position: f64) {
    let file = path();
    if playlist.entries.is_empty() {
        let _ = std::fs::remove_file(&file);
        return;
    }
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let data = SessionFile {
        version: 1,
        playlist: playlist.clone(),
        position,
    };
    match serde_json::to_string(&data) {
        Ok(text) => {
            if let Err(err) = std::fs::write(&file, text) {
                log::warn!("写入队列快照失败：{err}");
            }
        }
        Err(err) => log::warn!("序列化队列快照失败：{err}"),
    }
}

/// 读回上次的队列与播放进度；文件不存在或解析不了就当没有。
pub fn load() -> Option<(Playlist, f64)> {
    let text = std::fs::read_to_string(path()).ok()?;
    match serde_json::from_str::<SessionFile>(&text) {
        Ok(mut data) if !data.playlist.entries.is_empty() => {
            // 老快照里可能存着按 Latin-1 解出来的中文标签（ID3v1 里其实是 GBK 字节），
            // 读回来先修一遍——不然升级之后还得把本地库重新加一次才正常
            for entry in &mut data.playlist.entries {
                if entry.plugin.is_some() {
                    continue;
                }
                entry.title = audcore::tags::clean_text(&entry.title);
                entry.artist = audcore::tags::clean_text(&entry.artist);
                entry.album = audcore::tags::clean_text(&entry.album);
            }
            Some((data.playlist, data.position))
        }
        Ok(_) => None,
        Err(err) => {
            log::warn!("队列快照解析失败，忽略：{err}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audcore::Entry;
    use std::path::PathBuf;

    #[test]
    fn playlist_snapshot_keeps_online_provenance() {
        let mut pl = Playlist::default();
        pl.add(Entry {
            path: PathBuf::from("/music/a.mp3"),
            title: "本地歌".into(),
            ..Default::default()
        });
        pl.add(Entry {
            path: PathBuf::from("https://cdn.example.com/a.m4a"),
            title: "在线歌".into(),
            plugin: Some("85听书网".into()),
            item: Some(serde_json::json!({"id": "abc", "title": "在线歌"})),
            ..Default::default()
        });
        pl.mark_playing(1);

        let data = SessionFile {
            version: 1,
            playlist: pl.clone(),
            position: 12.5,
        };
        let text = serde_json::to_string(&data).unwrap();
        let back: SessionFile = serde_json::from_str(&text).unwrap();

        assert_eq!(back.playlist.len(), 2);
        assert_eq!(back.playlist.playing, Some(1));
        let online = &back.playlist.entries[1];
        assert_eq!(online.plugin.as_deref(), Some("85听书网"));
        assert_eq!(online.item.as_ref().unwrap()["id"], "abc");
        assert_eq!(back.position, 12.5);
    }
}