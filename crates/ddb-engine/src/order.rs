//! 按标签排序：M14 读出了 `artist/album/disc/track/title`，这一层把它们变成顺序。
//!
//! 只做两件事，都是纯函数（不碰文件系统、不碰界面）：
//! 1. `sort_by_album`：把路径列表就地在"专辑 → 碟号 → 音轨号 → 标题"下排好；
//! 2. `group_of`：给出某一首属于哪个分组（画分组标题用）。
//!
//! 三条刻意的规则：
//! - **没有标签的排在最后**，不排最前。它们本来不属于任何专辑，插在专辑中间会造成
//!   "第 3 轨后面跟着 track10.mp3"这种非常刺眼的断裂。
//! - **大小写不敏感**：`The Beatles` / `the beatles` 是同一张专辑的两个写法。
//! - **排序是稳定的**：键完全相同的两首保持原有相对顺序（通常是文件名自然序），
//!   所以同一张专辑里两首都没写音轨号时，不会随机换位。

use std::collections::HashMap;
use std::path::PathBuf;

use crate::queue::QueueItem;
use crate::tags::Tags;

/// 排序键。字段顺序就是比较优先级。
///
/// `group` 这一位用来把"没有专辑信息"的条目整体推到后面：0 = 有专辑，1 = 没有。
/// 不能直接用 `Option<&str>`，因为 `None` 在 `Ord` 里排在 `Some` 前面。
type Key = (u8, String, u32, u32, String, String);

fn key_of(tags: Option<&Tags>, path: &PathBuf) -> Key {
    let file = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.display().to_string());
    match tags {
        Some(t) if t.album.is_some() || t.title.is_some() => (
            0,
            t.album.as_deref().unwrap_or("").to_lowercase(),
            t.disc.unwrap_or(0),
            t.track.unwrap_or(0),
            t.title.as_deref().unwrap_or("").to_lowercase(),
            file.clone(),
        ),
        _ => (1, String::new(), 0, 0, String::new(), file),
    }
}

/// 就地按专辑排序。`tags` 里没有的路径按"无标签"处理（排最后）。
pub fn sort_by_album(list: &mut [PathBuf], tags: &HashMap<PathBuf, Tags>) {
    list.sort_by_key(|p| key_of(tags.get(p), p));
}

/// 队列条目版的排序键：**条目自带的（cue）优先，其次文件标签**。
///
/// 不能只查 `tags`：一张 cue 分出来的三轨共用一个文件，文件标签里只有一个
/// "专辑"，标题和音轨号必须从 cue 里拿，否则排出来就是三条一模一样的键。
fn key_of_item(item: &QueueItem, tags: Option<&Tags>) -> Key {
    let file = item
        .path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| item.path.display().to_string());
    let album = item.album.clone().or_else(|| tags.and_then(|t| t.album.clone()));
    let title = item.title.clone().or_else(|| tags.and_then(|t| t.title.clone()));
    let track = item.track_no.or_else(|| tags.and_then(|t| t.track));
    let disc = tags.and_then(|t| t.disc);
    match (album, title) {
        (None, None) => (1, String::new(), 0, 0, String::new(), file),
        (album, title) => (
            0,
            album.map(|a| a.to_lowercase()).unwrap_or_default(),
            disc.unwrap_or(0),
            track.unwrap_or(0),
            title.map(|t| t.to_lowercase()).unwrap_or_default(),
            file,
        ),
    }
}

/// 队列条目就地按专辑排序（界面里"按专辑"走这个）。
pub fn sort_items_by_album(list: &mut [QueueItem], tags: &HashMap<PathBuf, Tags>) {
    list.sort_by_key(|it| key_of_item(it, tags.get(&it.path)));
}

/// 队列条目所属的分组标题：条目自带的专辑/艺术家优先，其次文件标签。
///
/// cue 分出来的条目只按**专辑**分组，不带艺术家：一张唱片里常有客座歌手，
/// 若带艺术家就会把同一张专辑劈成好几个分组头。
pub fn group_of_item(item: &QueueItem, tags: Option<&Tags>) -> String {
    let album = item.album.as_deref().or_else(|| tags.and_then(|t| t.album.as_deref()));
    let artist = item.artist.as_deref().or_else(|| tags.and_then(|t| t.artist.as_deref()));
    if item.cue.is_some() {
        return album.filter(|a| !a.is_empty()).map(|a| a.to_string()).unwrap_or_default();
    }
    match (album, artist) {
        (Some(a), Some(ar)) if !a.is_empty() && !ar.is_empty() => format!("{a} · {ar}"),
        (Some(a), _) if !a.is_empty() => a.to_string(),
        (None, Some(ar)) if !ar.is_empty() => ar.to_string(),
        _ => String::new(),
    }
}

/// 某一首所属的分组标题："专辑 · 艺术家"。
///
/// 只有艺术家没有专辑时退回"艺术家"；什么都没有就返回空串（调用方不画分组头）。
pub fn group_of(tags: Option<&Tags>) -> String {
    let Some(t) = tags else { return String::new() };
    match (t.album.as_deref(), t.artist.as_deref()) {
        (Some(a), Some(ar)) if !a.is_empty() && !ar.is_empty() => format!("{a} · {ar}"),
        (Some(a), _) if !a.is_empty() => a.to_string(),
        (None, Some(ar)) if !ar.is_empty() => ar.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(album: Option<&str>, disc: Option<u32>, track: Option<u32>, title: Option<&str>) -> Tags {
        Tags {
            album: album.map(|s| s.to_string()),
            disc,
            track,
            title: title.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn map(pairs: &[(&str, Tags)]) -> HashMap<PathBuf, Tags> {
        pairs.iter().map(|(p, t)| (PathBuf::from(*p), t.clone())).collect()
    }

    #[test]
    fn orders_by_album_then_track_number() {
        let mut list = paths(&["c.mp3", "b.mp3", "a.mp3"]);
        let t = map(&[
            ("a.mp3", tags(Some("专辑X"), None, Some(10), Some("十"))),
            ("b.mp3", tags(Some("专辑X"), None, Some(2), Some("二"))),
            ("c.mp3", tags(Some("专辑Y"), None, Some(1), Some("一"))),
        ]);
        sort_by_album(&mut list, &t);
        // 音轨号必须按数字比：2 在 10 前面，不能按字符串比成 "10" < "2"
        assert_eq!(list, paths(&["b.mp3", "a.mp3", "c.mp3"]));
    }

    #[test]
    fn disc_number_wins_over_track_number() {
        let mut list = paths(&["d2t1.mp3", "d1t9.mp3"]);
        let t = map(&[
            ("d1t9.mp3", tags(Some("双碟"), Some(1), Some(9), None)),
            ("d2t1.mp3", tags(Some("双碟"), Some(2), Some(1), None)),
        ]);
        sort_by_album(&mut list, &t);
        assert_eq!(list, paths(&["d1t9.mp3", "d2t1.mp3"]));
    }

    #[test]
    fn untagged_sink_to_the_end() {
        let mut list = paths(&["zzz.mp3", "tagged.mp3", "aaa.mp3"]);
        let t = map(&[("tagged.mp3", tags(Some("专辑"), None, Some(1), None))]);
        sort_by_album(&mut list, &t);
        // 有标签的在前；无标签的两首退化成按文件名排（键末位是文件名，保证确定性）
        assert_eq!(list, paths(&["tagged.mp3", "aaa.mp3", "zzz.mp3"]));
    }

    #[test]
    fn album_name_is_case_insensitive() {
        let mut list = paths(&["b.mp3", "a.mp3"]);
        let t = map(&[
            ("a.mp3", tags(Some("The Beatles"), None, Some(2), None)),
            ("b.mp3", tags(Some("the beatles"), None, Some(1), None)),
        ]);
        sort_by_album(&mut list, &t);
        // 大小写不同视为同一专辑，按音轨号排
        assert_eq!(list, paths(&["b.mp3", "a.mp3"]));
    }

    #[test]
    fn same_key_keeps_input_order() {
        let mut list = paths(&["first.mp3", "second.mp3", "third.mp3"]);
        let same = tags(Some("专辑"), None, None, Some("同名"));
        let t = map(&[
            ("first.mp3", same.clone()),
            ("second.mp3", same.clone()),
            ("third.mp3", same),
        ]);
        sort_by_album(&mut list, &t);
        assert_eq!(list, paths(&["first.mp3", "second.mp3", "third.mp3"]));
    }

    #[test]
    fn group_label_falls_back() {
        assert_eq!(group_of(Some(&tags(Some("专辑A"), None, None, None))), "专辑A");
        let mut with_artist = tags(Some("专辑A"), None, None, None);
        with_artist.artist = Some("某人".into());
        assert_eq!(group_of(Some(&with_artist)), "专辑A · 某人");
        let mut only_artist = tags(None, None, None, None);
        only_artist.artist = Some("某人".into());
        assert_eq!(group_of(Some(&only_artist)), "某人");
        assert_eq!(group_of(None), "");
    }

    fn cue_item(path: &str, start: f64, track: u32, title: &str) -> QueueItem {
        let mut q = QueueItem::file(path);
        q.start = start;
        q.track_no = Some(track);
        q.title = Some(title.to_string());
        q.album = Some("抓轨专辑".into());
        q.artist = Some("乐队".into());
        q
    }

    /// cue 的三轨共用一个文件、文件标签也只有一个，排序必须用条目自带的信息。
    #[test]
    fn cue_items_use_their_own_track_numbers() {
        let mut list = vec![
            cue_item("album.flac", 150.0, 3, "三"),
            cue_item("album.flac", 0.0, 1, "一"),
            cue_item("album.flac", 60.0, 2, "二"),
        ];
        // 文件标签故意给一个"跟条目无关"的专辑名，验证条目优先
        let t = map(&[("album.flac", tags(Some("别的专辑"), None, Some(9), Some("九")))]);
        sort_items_by_album(&mut list, &t);
        let starts: Vec<f64> = list.iter().map(|q| q.start).collect();
        assert_eq!(starts, vec![0.0, 60.0, 150.0]);
        assert_eq!(group_of_item(&list[0], t.get(&PathBuf::from("album.flac"))), "抓轨专辑 · 乐队");
    }

    /// 一张 cue 里有客座歌手时，分组头不能被劈开：cue 条目只按专辑分组。
    #[test]
    fn cue_items_group_by_album_only() {
        let mut a = cue_item("album.flac", 0.0, 1, "一");
        a.cue = Some(PathBuf::from("album.cue"));
        let mut b = cue_item("album.flac", 480.0, 2, "二");
        b.cue = Some(PathBuf::from("album.cue"));
        b.artist = Some("客座歌手".into());
        let t = map(&[]);
        assert_eq!(group_of_item(&a, None), "抓轨专辑");
        assert_eq!(group_of_item(&b, None), "抓轨专辑");
        let _ = t;
    }
}
