//! 标签解析：把"文件名"升级成"艺术家 - 标题"。
//!
//! 只做**读**，不写、不改文件。四种容器，全部手写解析，不引第三方库：
//!
//! | 容器 | 位置 | 说明 |
//! |---|---|---|
//! | FLAC | `fLaC` 元数据块 type 4 | VORBIS_COMMENT，长度前缀全是小端 |
//! | Ogg Vorbis / Opus | 第二个包 | `\x03vorbis` / `OpusTags`，结构同 Vorbis comment |
//! | MP3 | 文件头 `ID3` | ID3v2.3 / 2.4（2.2 太老，不认）；尾部 ID3v1 兜底 |
//! | WAV | `RIFF` 的 `LIST/INFO` | INAM / IART / IPRD / ITRK |
//!
//! 三个反复咬人的细节：
//! 1. **ID3v2 的帧长度在 2.4 里是 syncsafe（每字节只用低 7 位），2.3 里是普通大端**。
//!    用错会读到一个放大 4 倍的长度，直接把后面几帧跳过。
//! 2. **ID3v2 文本帧第一个字节是编码**：0=latin1、1=UTF-16 带 BOM、2=UTF-16BE、3=UTF-8。
//!    当 UTF-8 硬解 UTF-16 会得到一堆 `\u{fffd}`。
//! 3. **Vorbis comment 的长度前缀是小端**，而 FLAC 元数据块头是大端。同一个文件里混着两种字节序。

#![allow(clippy::needless_range_loop)]

use std::path::Path;

/// 读出来的一首歌的元信息。全都可能缺，缺了就是 `None`，调用方自己决定退回文件名。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<String>,
    /// 容器类型，仅用于调试与验收输出。
    pub container: &'static str,
}

impl Tags {
    /// 列表里显示的一行："艺术家 - 标题"。缺艺术家就只显示标题。
    pub fn display(&self, fallback: &str) -> String {
        match (&self.artist, &self.title) {
            (Some(a), Some(t)) if !a.is_empty() => format!("{a} - {t}"),
            (_, Some(t)) if !t.is_empty() => t.clone(),
            _ => fallback.to_string(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.artist.is_none() && self.album.is_none()
    }
}

/// 按文件内容嗅探容器（**不看扩展名**：扩展名撒谎的次数比想象中多）。
pub fn read(path: &Path) -> Option<Tags> {
    let data = std::fs::read(path).ok()?;
    read_bytes(&data)
}

pub fn read_bytes(data: &[u8]) -> Option<Tags> {
    if data.len() < 12 {
        return None;
    }
    if data.starts_with(b"fLaC") {
        return parse_flac(data);
    }
    if data.starts_with(b"OggS") {
        return parse_ogg(data);
    }
    if data.starts_with(b"ID3") {
        return parse_id3v2(data);
    }
    if data.starts_with(b"RIFF") && &data[8..12] == b"WAVE" {
        return parse_wav(data);
    }
    // 没有 ID3v2 的裸 mp3：试着看尾部有没有 ID3v1。
    if let Some(t) = parse_id3v1(data) {
        return Some(t);
    }
    None
}

// ------------------------------------------------------------------ 通用小工具

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// ID3v2 的 syncsafe 整数：每个字节只有低 7 位有效。
fn syncsafe(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7f) << 21)
        | ((b[1] as u32 & 0x7f) << 14)
        | ((b[2] as u32 & 0x7f) << 7)
        | (b[3] as u32 & 0x7f)
}

/// 去掉尾部 NUL 与空白。标签里带尾 NUL 是常态，不裁会在界面上显示成空框。
fn tidy(s: String) -> Option<String> {
    let t = s.trim_end_matches(|c: char| c == '\0' || c.is_whitespace()).trim_start_matches('\0').to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

fn utf16(bytes: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if big_endian {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// ID3 文本帧的解码：第一个字节是编码，剩下是正文。
fn decode_id3_text(body: &[u8]) -> Option<String> {
    let (&enc, rest) = body.split_first()?;
    let s = match enc {
        0 => rest.iter().map(|&b| b as char).collect::<String>(),
        1 => {
            // UTF-16 带 BOM；没 BOM 时按小端（Windows 上的常见情况）。
            if rest.len() >= 2 && rest[0] == 0xff && rest[1] == 0xfe {
                utf16(&rest[2..], false)
            } else if rest.len() >= 2 && rest[0] == 0xfe && rest[1] == 0xff {
                utf16(&rest[2..], true)
            } else {
                utf16(rest, false)
            }
        }
        2 => utf16(rest, true),
        3 => String::from_utf8_lossy(rest).to_string(),
        _ => return None,
    };
    tidy(s)
}

/// `3/12` → 3。只取斜杠前面的主编号。
fn leading_number(s: &str) -> Option<u32> {
    let head = s.split('/').next().unwrap_or("").trim();
    head.parse::<u32>().ok()
}

// ------------------------------------------------------------------ FLAC

fn parse_flac(data: &[u8]) -> Option<Tags> {
    let mut tags = Tags { container: "flac", ..Default::default() };
    let mut off = 4usize; // 跳过 "fLaC"
    while off + 4 <= data.len() {
        let header = data[off];
        let is_last = header & 0x80 != 0;
        let block_type = header & 0x7f;
        let len = ((data[off + 1] as usize) << 16)
            | ((data[off + 2] as usize) << 8)
            | (data[off + 3] as usize);
        let body_start = off + 4;
        let body_end = body_start.checked_add(len)?;
        if body_end > data.len() {
            break;
        }
        if block_type == 4 {
            apply_vorbis_comment(&data[body_start..body_end], &mut tags);
        }
        off = body_end;
        if is_last {
            break;
        }
    }
    // **没有 VORBIS_COMMENT 块也算成功**：容器认出来了，只是没有标签。
    // 这里返回 None 会让调用方把"这首没填标签"和"这不是音频"混为一谈。
    Some(tags)
}

/// Vorbis comment 本体：`u32le 厂商标识长度 | 厂商 | u32le 条目数 | (u32le 长度 | KEY=value)*`
fn apply_vorbis_comment(body: &[u8], tags: &mut Tags) {
    if body.len() < 8 {
        return;
    }
    let vendor_len = le32(&body[0..4]) as usize;
    let mut off = 4 + vendor_len;
    if off + 4 > body.len() {
        return;
    }
    let count = le32(&body[off..off + 4]) as usize;
    off += 4;
    for _ in 0..count.min(4096) {
        if off + 4 > body.len() {
            return;
        }
        let len = le32(&body[off..off + 4]) as usize;
        off += 4;
        if off + len > body.len() {
            return;
        }
        let entry = String::from_utf8_lossy(&body[off..off + len]).to_string();
        off += len;
        if let Some((k, v)) = entry.split_once('=') {
            apply_field(&k.to_ascii_uppercase(), v, tags);
        }
    }
}

fn apply_field(key: &str, value: &str, tags: &mut Tags) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    match key {
        "TITLE" => tags.title = Some(value.to_string()),
        "ARTIST" => tags.artist = Some(value.to_string()),
        "ALBUM" => tags.album = Some(value.to_string()),
        "ALBUMARTIST" | "ALBUM ARTIST" | "ALBUM_ARTIST" => {
            tags.album_artist = Some(value.to_string())
        }
        "TRACKNUMBER" => tags.track = leading_number(value),
        "DISCNUMBER" => tags.disc = leading_number(value),
        "DATE" | "YEAR" => tags.year = Some(value.to_string()),
        _ => {}
    }
}

// ------------------------------------------------------------------ Ogg

fn parse_ogg(data: &[u8]) -> Option<Tags> {
    let mut tags = Tags { container: "ogg", ..Default::default() };
    // 简化处理：注释包几乎总在第一个页里，直接在文件开头一段里找标记，
    // 不实现"包跨页拼接"——真碰上极端的超大标签会读不到，但不会误读。
    let head = &data[..data.len().min(1 << 20)];
    let marker_pos = find(head, b"\x03vorbis")
        .map(|p| (p + 7, "vorbis"))
        .or_else(|| find(head, b"OpusTags").map(|p| (p + 8, "opus")));
    let Some((start, kind)) = marker_pos else { return None };
    tags.container = if kind == "opus" { "opus" } else { "ogg" };
    apply_vorbis_comment(&head[start..], &mut tags);
    Some(tags)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

// ------------------------------------------------------------------ MP3 / ID3v2

fn parse_id3v2(data: &[u8]) -> Option<Tags> {
    if data.len() < 10 {
        return None;
    }
    let major = data[3];
    let flags = data[5];
    let size = syncsafe(&data[6..10]) as usize;
    let mut body = &data[10..data.len().min(10 + size)];
    // 2.2 / 2.3 / 2.4 都可能整体 unsynchronise（把 FF 00 还原成 FF），
    // 这里只在**文件头标了 unsync** 时处理正文，够用且不会误伤。
    let mut unspun: Vec<u8>;
    if flags & 0x80 != 0 {
        unspun = Vec::with_capacity(body.len());
        let mut i = 0;
        while i < body.len() {
            unspun.push(body[i]);
            if body[i] == 0xff && i + 1 < body.len() && body[i + 1] == 0x00 {
                i += 2;
            } else {
                i += 1;
            }
        }
        body = &unspun;
    }
    let mut tags = Tags { container: if major == 4 { "id3v2.4" } else { "id3v2.3" }, ..Default::default() };
    // 扩展头：v2.3 是 4 字节普通长度，v2.4 是 4 字节 syncsafe。
    let mut off = 0usize;
    if flags & 0x40 != 0 && body.len() >= 4 {
        let ext = if major >= 4 { syncsafe(&body[0..4]) as usize } else { be32(&body[0..4]) as usize };
        off = ext.min(body.len());
    }
    while off + 10 <= body.len() {
        let id = &body[off..off + 4];
        if id[0] == 0 {
            break; // 进入 padding
        }
        let frame_size = if major >= 4 {
            syncsafe(&body[off + 4..off + 8]) as usize
        } else {
            be32(&body[off + 4..off + 8]) as usize
        };
        let frame_flags = u16::from_be_bytes([body[off + 8], body[off + 9]]);
        let start = off + 10;
        let end = match start.checked_add(frame_size) {
            Some(e) if e <= body.len() => e,
            _ => break,
        };
        // v2.4 的 per-frame unsync（0x0002）与数据长度指示（0x0001）只影响极少数文件，
        // 碰上就直接跳过该帧，宁可少一个字段也不猜错。
        if frame_flags & 0x0003 != 0 {
            off = end;
            continue;
        }
        let content = &body[start..end];
        match id {
            b"TIT2" => tags.title = decode_id3_text(content),
            b"TPE1" => tags.artist = decode_id3_text(content),
            b"TPE2" => tags.album_artist = decode_id3_text(content),
            b"TALB" => tags.album = decode_id3_text(content),
            b"TRCK" => tags.track = decode_id3_text(content).and_then(|s| leading_number(&s)),
            b"TPOS" => tags.disc = decode_id3_text(content).and_then(|s| leading_number(&s)),
            _ => {
                // TYER（v2.3）/ TDRC（v2.4）都可能出现，都收。
                if id == b"TYER" || id == b"TDRC" {
                    tags.year = decode_id3_text(content);
                }
            }
        }
        off = end;
    }
    if tags.is_empty() {
        None
    } else {
        Some(tags)
    }
}

/// 尾部 128 字节的 ID3v1："TAG" + 30/30/30 字节的 latin1 标题/艺术家/专辑 + 年份 + 注释 + 曲目。
fn parse_id3v1(data: &[u8]) -> Option<Tags> {
    if data.len() < 128 {
        return None;
    }
    let t = &data[data.len() - 128..];
    if &t[0..3] != b"TAG" {
        return None;
    }
    let field = |s: &[u8]| tidy(s.iter().map(|&b| b as char).collect::<String>());
    let mut tags = Tags { container: "id3v1", ..Default::default() };
    tags.title = field(&t[3..33]);
    tags.artist = field(&t[33..63]);
    tags.album = field(&t[63..93]);
    let year = field(&t[93..97]);
    if year.is_some() {
        tags.year = year;
    }
    // ID3v1.1：注释第 29 字节为 0 且第 30 字节为曲目号。
    if t[125] == 0 && t[126] != 0 {
        tags.track = Some(t[126] as u32);
    }
    if tags.is_empty() {
        None
    } else {
        Some(tags)
    }
}

// ------------------------------------------------------------------ WAV

fn parse_wav(data: &[u8]) -> Option<Tags> {
    let mut tags = Tags { container: "wav", ..Default::default() };
    let mut off = 12usize; // 跳过 "RIFF"+size+"WAVE"
    while off + 8 <= data.len() {
        let id = &data[off..off + 4];
        let len = le32(&data[off + 4..off + 8]) as usize;
        let start = off + 8;
        let end = start.checked_add(len)?;
        if end > data.len() {
            break;
        }
        if id == b"LIST" && len >= 4 && &data[start..start + 4] == b"INFO" {
            let mut p = start + 4;
            while p + 8 <= end {
                let sid = &data[p..p + 4];
                let slen = le32(&data[p + 4..p + 8]) as usize;
                let s0 = p + 8;
                let s1 = (s0 + slen).min(end);
                let val = tidy(String::from_utf8_lossy(&data[s0..s1]).to_string());
                if let Some(v) = val {
                    match sid {
                        b"INAM" => tags.title = Some(v),
                        b"IART" => tags.artist = Some(v),
                        b"IPRD" => tags.album = Some(v),
                        b"ITRK" | b"IPRT" => tags.track = leading_number(&v),
                        b"ICRD" => tags.year = Some(v),
                        _ => {}
                    }
                }
                // INFO 子块按偶数对齐
                p = s0 + slen + (slen & 1);
            }
        }
        off = start + len + (len & 1);
    }
    Some(tags)
}

// ------------------------------------------------------------------ 测试

#[cfg(test)]
mod tests {
    use super::*;

    fn vorbis_comment(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut v = Vec::new();
        let vendor = b"ddb-rs test";
        v.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        v.extend_from_slice(vendor);
        v.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (k, val) in entries {
            let e = format!("{k}={val}");
            v.extend_from_slice(&(e.len() as u32).to_le_bytes());
            v.extend_from_slice(e.as_bytes());
        }
        v
    }

    fn flac_with(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut f = b"fLaC".to_vec();
        let vc = vorbis_comment(entries);
        // 中间塞一个 STREAMINFO（type 0，长度 34）验证"要跳过无关块"
        f.push(0x00);
        f.extend_from_slice(&(34u32).to_be_bytes()[1..]);
        f.extend_from_slice(&[0u8; 34]);
        // 最后一个块：VORBIS_COMMENT(4)，带 last 标志
        f.push(0x80 | 4);
        let len = vc.len() as u32;
        f.extend_from_slice(&len.to_be_bytes()[1..]);
        f.extend_from_slice(&vc);
        f
    }

    #[test]
    fn flac_vorbis_comment_is_little_endian() {
        let f = flac_with(&[
            ("TITLE", "海阔天空"),
            ("ARTIST", "Beyond"),
            ("ALBUM", "乐与怒"),
            ("TRACKNUMBER", "03/10"),
        ]);
        let t = read_bytes(&f).expect("应当解析出标签");
        assert_eq!(t.container, "flac");
        assert_eq!(t.title.as_deref(), Some("海阔天空"));
        assert_eq!(t.artist.as_deref(), Some("Beyond"));
        assert_eq!(t.album.as_deref(), Some("乐与怒"));
        assert_eq!(t.track, Some(3));
        assert_eq!(t.display("x.flac"), "Beyond - 海阔天空");
    }

    #[test]
    fn flac_without_comment_block_still_recognized() {
        // 只有 STREAMINFO、没有 VORBIS_COMMENT 的 FLAC：容器认识，标签全空。
        // 这种情况必须是 Some —— 否则 UI 无法区分"没标签"和"不是音频"。
        let mut f = b"fLaC".to_vec();
        f.push(0x80); // last=1, type=0 (STREAMINFO)
        f.extend_from_slice(&(34u32).to_be_bytes()[1..]);
        f.extend_from_slice(&[0u8; 34]);
        let t = read_bytes(&f).expect("应当认出 flac 容器");
        assert_eq!(t.container, "flac");
        assert!(t.is_empty());
        assert_eq!(t.display("bare.flac"), "bare.flac");
    }

    fn id3_frame(major: u8, id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(id);
        if major >= 4 {
            // syncsafe
            let n = body.len() as u32;
            f.extend_from_slice(&[
                ((n >> 21) & 0x7f) as u8,
                ((n >> 14) & 0x7f) as u8,
                ((n >> 7) & 0x7f) as u8,
                (n & 0x7f) as u8,
            ]);
        } else {
            f.extend_from_slice(&(body.len() as u32).to_be_bytes());
        }
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(body);
        f
    }

    fn id3_file(major: u8, frames: Vec<u8>) -> Vec<u8> {
        let mut f = b"ID3".to_vec();
        f.push(major);
        f.push(0);
        f.push(0);
        let n = frames.len() as u32;
        f.extend_from_slice(&[
            ((n >> 21) & 0x7f) as u8,
            ((n >> 14) & 0x7f) as u8,
            ((n >> 7) & 0x7f) as u8,
            (n & 0x7f) as u8,
        ]);
        f.extend_from_slice(&frames);
        f
    }

    #[test]
    fn id3v23_utf16_bom_frame() {
        let mut body = vec![1u8, 0xff, 0xfe];
        for u in "晴天".encode_utf16() {
            body.extend_from_slice(&u.to_le_bytes());
        }
        let frames = id3_frame(3, b"TIT2", &body);
        let f = id3_file(3, frames);
        let t = read_bytes(&f).unwrap();
        assert_eq!(t.title.as_deref(), Some("晴天"));
        assert_eq!(t.container, "id3v2.3");
    }

    #[test]
    fn id3v24_uses_syncsafe_frame_sizes() {
        // 正文里塞够 200 字节，让 syncsafe 与普通大端产生差别（0xC8 vs 0x00 0x00 0x00 0xC8）
        let mut text = vec![3u8];
        let long = "x".repeat(200);
        text.extend_from_slice(long.as_bytes());
        let mut frames = id3_frame(4, b"TIT2", &text);
        frames.extend_from_slice(&id3_frame(4, b"TPE1", b"\x03Artist"));
        frames.extend_from_slice(&id3_frame(4, b"TRCK", b"\x034/12"));
        let f = id3_file(4, frames);
        let t = read_bytes(&f).unwrap();
        assert_eq!(t.title.as_deref(), Some(long.as_str()), "syncsafe 长度读错会把后面的帧全吞掉");
        assert_eq!(t.artist.as_deref(), Some("Artist"));
        assert_eq!(t.track, Some(4));
    }

    #[test]
    fn id3v23_frame_size_is_plain_big_endian() {
        // v2.3 的 200 字节长度是 00 00 00 C8；若按 syncsafe 解会得到 200 也碰巧对，
        // 所以这里用 300 字节（0x012C）——syncsafe 会解成 0xAC=172，立刻露馅。
        let long = "y".repeat(300);
        let mut body = vec![3u8];
        body.extend_from_slice(long.as_bytes());
        let mut frames = id3_frame(3, b"TIT2", &body);
        frames.extend_from_slice(&id3_frame(3, b"TALB", b"\x03Album"));
        let f = id3_file(3, frames);
        let t = read_bytes(&f).unwrap();
        assert_eq!(t.title.as_deref(), Some(long.as_str()));
        assert_eq!(t.album.as_deref(), Some("Album"));
    }

    #[test]
    fn ogg_opus_tags() {
        let mut f = b"OggS".to_vec();
        f.extend_from_slice(&[0u8; 22]);
        f.extend_from_slice(b"OpusHead");
        f.extend_from_slice(&[0u8; 11]);
        f.extend_from_slice(b"OpusTags");
        f.extend_from_slice(&vorbis_comment(&[("TITLE", "夜曲"), ("ARTIST", "周杰伦")]));
        let t = read_bytes(&f).unwrap();
        assert_eq!(t.container, "opus");
        assert_eq!(t.title.as_deref(), Some("夜曲"));
        assert_eq!(t.display("a.opus"), "周杰伦 - 夜曲");
    }

    #[test]
    fn wav_list_info() {
        let mut info = b"INFO".to_vec();
        let push = |info: &mut Vec<u8>, id: &[u8; 4], s: &str| {
            info.extend_from_slice(id);
            info.extend_from_slice(&(s.len() as u32).to_le_bytes());
            info.extend_from_slice(s.as_bytes());
            if s.len() % 2 == 1 {
                info.push(0);
            }
        };
        push(&mut info, b"INAM", "Test Tune");
        push(&mut info, b"IART", "Someone");
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&0u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"LIST");
        wav.extend_from_slice(&(info.len() as u32).to_le_bytes());
        wav.extend_from_slice(&info);
        let t = read_bytes(&wav).unwrap();
        assert_eq!(t.container, "wav");
        assert_eq!(t.title.as_deref(), Some("Test Tune"));
        assert_eq!(t.artist.as_deref(), Some("Someone"));
    }

    #[test]
    fn id3v1_fallback() {
        let mut data = vec![0u8; 1000];
        let mut tag = vec![0u8; 128];
        tag[0..3].copy_from_slice(b"TAG");
        tag[3..3 + 5].copy_from_slice(b"Hello");
        tag[33..33 + 5].copy_from_slice(b"World");
        tag[125] = 0;
        tag[126] = 7;
        data.extend_from_slice(&tag);
        let t = read_bytes(&data).unwrap();
        assert_eq!(t.container, "id3v1");
        assert_eq!(t.display("x.mp3"), "World - Hello");
        assert_eq!(t.track, Some(7));
    }

    #[test]
    fn display_falls_back_to_filename() {
        let t = Tags::default();
        assert_eq!(t.display("unknown.flac"), "unknown.flac");
    }
}
