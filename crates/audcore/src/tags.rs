//! 标签读取，对应 libaudtag 的常用部分。
//!
//! 用 lofty 读取 title/artist/album、时长与容器格式；失败时退回扩展名推断。

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use std::path::Path;

#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub length: Option<f64>,
    pub format: String,
}

/// 读取单个文件的元信息。任何一步失败都不会中断，只是字段留空。
pub fn read(path: &Path) -> Metadata {
    let mut meta = Metadata {
        format: format_from_ext(path),
        ..Default::default()
    };

    let tagged = match Probe::open(path).and_then(|p| p.read()) {
        Ok(t) => t,
        Err(err) => {
            log::debug!("标签读取失败 {}: {err}", path.display());
            return meta;
        }
    };


    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        meta.title = clean_text(tag.title().as_deref().unwrap_or(""));
        meta.artist = clean_text(tag.artist().as_deref().unwrap_or(""));
        meta.album = clean_text(tag.album().as_deref().unwrap_or(""));
    }

    // 只有「艺人 - 歌名」没有艺人字段的老 MP3：把艺人拆出来，别再让艺人列全是「—」
    if meta.artist.trim().is_empty() {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let source = if meta.title.trim().is_empty() {
            stem
        } else {
            meta.title.clone()
        };
        if let Some((artist, title)) = split_artist_title(&source) {
            meta.artist = artist;
            // 标题里带着的艺人也摘出去，免得「标题 BEYOND - 光辉岁月 / 艺人 BEYOND」重一遍
            meta.title = title;
        }
    }

    let dur = tagged.properties().duration();
    if !dur.is_zero() {
        meta.length = Some(dur.as_secs_f64());
    }

    meta
}

/// 标签文本的收尾处理：去掉 ID3v1 用来补位的空格 / NUL，再修编码。
pub fn clean_text(raw: &str) -> String {
    let trimmed = raw.trim_end_matches(['\0', ' ']);
    repair_legacy_encoding(trimmed.trim_start_matches('\0'))
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3000..=0x303F | 0xFF00..=0xFFEF)
}

/// 还原「被当成 Latin-1 读的中文」。
///
/// 国内很多老 MP3 的 ID3v1 标签是按 GBK 写进去的，而 ID3v1 规范里这个字段是
/// ISO-8859-1，lofty 照规范解，于是「董文华」变成 `¶­ÎÄ»ª`。这里做一次有把握的
/// 反解：仅当原文里出现 0x80–0xFF 的 Latin-1 补充字符、且重新解出来的结果确实
/// 含中文时才替换；法语 `Café` 这类真 Latin-1 文本会因为解不出中文而原样保留。
pub fn repair_legacy_encoding(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    // 没有 Latin-1 补充区字符：要么纯 ASCII，要么本来就是正常中文
    if !text.chars().any(|c| ('\u{80}'..='\u{FF}').contains(&c)) {
        return text.to_string();
    }
    // 孤立的一两个高位字符多半是标题里本来就有的「·」「°」「©」这类符号，
    // 不是整串被当成拉丁字母解码的乱码；按字节重解会把它们连同后面的字母一起吃掉。
    let total = text.chars().count();
    let high = text
        .chars()
        .filter(|c| ('\u{80}'..='\u{FF}').contains(c))
        .count();
    if high < 2 || high * 100 < total * 20 {
        return text.to_string();
    }
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = c as u32;
        if code > 0xFF {
            // 混进了真 Unicode 字符，说明整体不是「字节被当拉丁字母」，不动它
            return text.to_string();
        }
        bytes.push(code as u8);
    }
    // 先看是不是「UTF-8 被当 Latin-1」：能按 UTF-8 解出中文就用它
    if let Ok(utf8) = std::str::from_utf8(&bytes) {
        if utf8.chars().any(is_cjk) {
            return utf8.to_string();
        }
    }
    let (decoded, _, had_errors) = encoding_rs::GBK.decode(&bytes);
    if !had_errors && decoded.chars().any(is_cjk) {
        return decoded.into_owned();
    }
    text.to_string()
}

/// 读第一张内嵌封面（ID3 APIC / FLAC PICTURE），解码交给界面做缩略图。
pub fn read_art(path: &Path) -> Option<Vec<u8>> {
    let tagged = Probe::open(path).ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let picture = tag.pictures().first()?;
    Some(picture.data().to_vec())
}

/// 读歌词文本：优先同目录同名 `.lrc`，其次内嵌歌词标签（ID3 USLT / FLAC LYRICS）。
pub fn read_lyric(path: &Path) -> Option<String> {
    let lrc = path.with_extension("lrc");
    if let Ok(text) = std::fs::read_to_string(&lrc) {
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    if lrc.exists() {
        // 有 .lrc 但读不出来（编码问题）就不再往内嵌标签找，避免拿到完全无关的文本
        return None;
    }
    let tagged = Probe::open(path).ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    tag.get_string(&ItemKey::Lyrics)
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
}

/// 从「艺人 - 歌名」这种写法里拆出艺人和歌名。
///
/// 国内老 MP3 很多只写一个标题字段（`BEYOND - 光辉岁月`、`0091董文华 - 军港之夜`），
/// 艺人字段是空的；这里把开头的曲目编号和分隔符去掉再拆，拆不出来就返回 None。
pub fn split_artist_title(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    let rest = trimmed[digits..].trim_start();
    let (left, right) = rest.split_once(" - ")?;
    let (left, right) = (left.trim(), right.trim());
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left.to_string(), right.to_string()))
}

/// 把歌词写成同目录同名 `.lrc`（UTF-8）。已有非空 `.lrc` 时不动它，返回 None。
pub fn write_lyric(path: &Path, text: &str) -> Option<std::path::PathBuf> {
    if text.trim().is_empty() {
        return None;
    }
    let lrc = path.with_extension("lrc");
    if let Ok(existing) = std::fs::read_to_string(&lrc) {
        if !existing.trim().is_empty() {
            return None;
        }
    }
    let mut body = text.to_string();
    if !body.ends_with('\n') {
        body.push('\n');
    }
    std::fs::write(&lrc, body).ok()?;
    Some(lrc)
}

fn format_from_ext(path: &Path) -> String {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp3" => "MP3",
        "flac" => "FLAC",
        "ogg" | "oga" => "Ogg Vorbis",
        "opus" => "Opus",
        "wav" => "WAV",
        "m4a" | "mp4" | "aac" => "AAC/M4A",
        "mka" | "webm" => "Matroska",
        "aiff" | "aif" => "AIFF",
        _ => "音频",
    }
    .into()
}

/// 常见可播放扩展名（与 C 版 input 插件集合对应）。
pub const AUDIO_EXTENSIONS: &[&str] = &[
    // symphonia 原生
    "mp3", "flac", "ogg", "oga", "opus", "wav", "m4a", "aac", "mp4", "mka", "webm", "aiff", "aif",
    // 交给 FFmpeg 兜底解码的格式
    "ape", "wma", "wv", "dsf", "dff", "ac3", "eac3", "dts", "tak", "tta", "amr", "mpc", "spx",
    "au", "caf", "xm", "mod", "s3m", "it", "ofr",
];

pub fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .map(|e| {
            let e = e.to_string_lossy().to_lowercase();
            AUDIO_EXTENSIONS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn extension_gate() {
        assert!(is_audio_file(&PathBuf::from("a.MP3")));
        assert!(!is_audio_file(&PathBuf::from("a.txt")));
    }

    /// 造一个「GBK 字节被当 Latin-1 解」的字符串，模拟老 ID3v1 标签。
    fn as_latin1(text: &str) -> String {
        let (bytes, _, _) = encoding_rs::GBK.encode(text);
        bytes.iter().map(|b| *b as char).collect()
    }

    #[test]
    fn repairs_gbk_tag_read_as_latin1() {
        let broken = as_latin1("0091董文华 - 军港之夜");
        assert!(broken.contains("¶"), "造出来的样本应该是乱码：{broken}");
        assert_eq!(repair_legacy_encoding(&broken), "0091董文华 - 军港之夜");
    }

    #[test]
    fn repairs_utf8_read_as_latin1() {
        let broken: String = "你好".as_bytes().iter().map(|b| *b as char).collect();
        assert_eq!(repair_legacy_encoding(&broken), "你好");
    }

    #[test]
    fn keeps_plain_text() {
        assert_eq!(repair_legacy_encoding("Beyond"), "Beyond");
        assert_eq!(repair_legacy_encoding("晴天"), "晴天");
        // 真 Latin-1 文本（法语）不该被动
        let cafe = "Caf\u{e9}";
        assert_eq!(repair_legacy_encoding(cafe), cafe);
    }

    #[test]
    fn keeps_separators_in_plain_titles() {
        // 「·」是 U+00B7，落在 Latin-1 补充区里，但它是标题本来的一部分，不是乱码
        for text in ["DJ·Remix", "Love·You", "A·B", "周杰伦·稻香"] {
            assert_eq!(repair_legacy_encoding(text), text, "{text} 不该被当成乱码");
        }
    }

    #[test]
    fn still_repairs_short_mojibake() {
        let broken = as_latin1("董文华");
        assert_eq!(repair_legacy_encoding(&broken), "董文华");
    }

    #[test]
    fn splits_artist_from_title_when_artist_missing() {
        assert_eq!(
            split_artist_title("BEYOND - 光辉岁月"),
            Some(("BEYOND".to_string(), "光辉岁月".to_string()))
        );
        // 曲目编号要先去掉
        assert_eq!(
            split_artist_title("0091董文华 - 军港之夜"),
            Some(("董文华".to_string(), "军港之夜".to_string()))
        );
        // 拆不出来就保持原样，不瞎猜
        assert_eq!(split_artist_title("晴天"), None);
        assert_eq!(split_artist_title(" - 光辉岁月"), None);
        assert_eq!(split_artist_title(""), None);
    }

    #[test]
    fn clean_text_strips_id3v1_padding() {
        let broken = as_latin1("军港之夜");
        let padded = format!("{broken}   \0");
        assert_eq!(clean_text(&padded), "军港之夜");
    }
}
