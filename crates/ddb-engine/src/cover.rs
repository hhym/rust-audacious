//! 封面读取：内嵌图（FLAC PICTURE 块 / ID3v2 APIC 帧）优先，其次目录里的封面文件。
//!
//! 和 `tags.rs` 一样的手写解析，只做"取出一段图片字节"，**不解码**——
//! 解码交给前端（UI 用 `image` 解码成纹理），引擎层保持 `#![deny(unsafe_code)]`
//! 且不背图像库依赖。
//!
//! 三个刻意的取舍：
//! - **不读 ID3v2.2 的 `PIC` 帧**（结构不同，且 2.2 的文件极罕见）；
//! - **不处理 ID3v2 的 unsynchronisation**（整体 unsync 的标签在 2.3 之后基本绝迹，
//!   真遇到只会读不到封面，不会读错）；
//! - **目录回退只认固定几个文件名**，不做"最大图片"式的猜测——猜错的代价是
//!   把 `扫描件.jpg` 当封面显示。

use std::path::{Path, PathBuf};

/// 一张封面。`mime` 可能为空串（FLAC 里有些工具不写 mime，只能靠前端嗅探）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub mime: String,
    pub data: Vec<u8>,
    /// 来源，调试与验收用：`embedded` 或 `file:cover.jpg`。
    pub source: String,
}

/// 目录回退时依次尝试的文件名（小写比较）。
const FALLBACK_NAMES: &[&str] = &[
    "cover.jpg",
    "cover.jpeg",
    "cover.png",
    "folder.jpg",
    "folder.png",
    "front.jpg",
    "front.png",
    "album.jpg",
    "album.png",
];

/// 读某个音频文件的封面。
pub fn read(path: &Path) -> Option<Picture> {
    let data = std::fs::read(path).ok()?;
    if let Some(pic) = from_bytes(&data) {
        return Some(pic);
    }
    sibling_cover(path)
}

/// 只从文件内容里找内嵌封面（不看同目录）。
pub fn from_bytes(data: &[u8]) -> Option<Picture> {
    if data.starts_with(b"fLaC") {
        return flac_picture(data);
    }
    if data.starts_with(b"ID3") {
        return id3_apic(data);
    }
    // Ogg 的 METADATA_BLOCK_PICTURE 是 base64 编码的 FLAC 图片块，需要 base64 解码，
    // 这一版不做（收益低：Ogg 里内嵌封面的文件很少）。
    None
}

/// 同目录里的封面文件。只认 `FALLBACK_NAMES` 里的名字。
pub fn sibling_cover(path: &Path) -> Option<Picture> {
    let dir = path.parent()?;
    let entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    for want in FALLBACK_NAMES {
        // 大小写不敏感匹配：Windows 上 `Cover.JPG` 很常见
        if let Some(hit) = entries.iter().find(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_lowercase() == *want)
                .unwrap_or(false)
        }) {
            let data = std::fs::read(hit).ok()?;
            let mime = mime_of(hit, &data);
            return Some(Picture {
                mime,
                data,
                source: format!("file:{}", hit.file_name()?.to_string_lossy()),
            });
        }
    }
    None
}

fn mime_of(path: &Path, data: &[u8]) -> String {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "image/jpeg".into();
    }
    if data.starts_with(b"\x89PNG") {
        return "image/png".into();
    }
    match path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .as_deref()
    {
        Some("png") => "image/png".into(),
        Some("jpg") | Some("jpeg") => "image/jpeg".into(),
        _ => String::new(),
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

// ---------------------------------------------------------------- FLAC PICTURE

/// FLAC 的 PICTURE 块（类型 6）。**块头本身是大端**，和 Vorbis comment 的小端正好相反。
fn flac_picture(data: &[u8]) -> Option<Picture> {
    let mut off = 4usize; // 跳过 "fLaC"
    while off + 4 <= data.len() {
        let header = data[off];
        let is_last = header & 0x80 != 0;
        let block_type = header & 0x7f;
        let len = ((data[off + 1] as usize) << 16)
            | ((data[off + 2] as usize) << 8)
            | (data[off + 3] as usize);
        let start = off + 4;
        let end = start.checked_add(len)?;
        if end > data.len() {
            break;
        }
        if block_type == 6 {
            if let Some(pic) = parse_flac_picture_body(&data[start..end]) {
                return Some(pic);
            }
        }
        if is_last {
            break;
        }
        off = end;
    }
    None
}

/// 块内布局（全大端）：type(4) mime_len(4) mime desc_len(4) desc w(4) h(4) depth(4)
/// colors(4) data_len(4) data。
fn parse_flac_picture_body(body: &[u8]) -> Option<Picture> {
    let mut p = 0usize;
    let need = |p: usize, n: usize, body: &[u8]| -> Option<()> {
        if p + n <= body.len() {
            Some(())
        } else {
            None
        }
    };
    need(p, 4, body)?;
    let _pic_type = be32(&body[p..]);
    p += 4;
    need(p, 4, body)?;
    let mime_len = be32(&body[p..]) as usize;
    p += 4;
    need(p, mime_len, body)?;
    let mime = String::from_utf8_lossy(&body[p..p + mime_len]).to_string();
    p += mime_len;
    need(p, 4, body)?;
    let desc_len = be32(&body[p..]) as usize;
    p += 4 + desc_len;
    p += 16; // w / h / depth / colors
    need(p, 4, body)?;
    let data_len = be32(&body[p..]) as usize;
    p += 4;
    need(p, data_len, body)?;
    Some(Picture {
        mime,
        data: body[p..p + data_len].to_vec(),
        source: "embedded".into(),
    })
}

// ------------------------------------------------------------------ ID3v2 APIC

/// ID3v2.3/2.4 的 APIC 帧。
///
/// 帧头长度规则同 `tags.rs`：2.4 是 syncsafe，2.3 是普通大端。
fn id3_apic(data: &[u8]) -> Option<Picture> {
    let major = data[3];
    let flags = data[5];
    let size = syncsafe(&data[6..10]) as usize;
    let body_all_end = (10 + size).min(data.len());
    let mut p = 10usize;
    // 扩展头（flag 0x40）跳过
    if flags & 0x40 != 0 && p + 4 <= body_all_end {
        let ext = if major >= 4 {
            syncsafe(&data[p..p + 4]) as usize
        } else {
            be32(&data[p..]) as usize + 4
        };
        p += ext;
    }
    let mut cursor = p;
    while cursor + 10 <= body_all_end {
        let id = &data[cursor..cursor + 4];
        if id[0] == 0 {
            break; // 进入填充区
        }
        let fsize = if major >= 4 {
            syncsafe(&data[cursor + 4..cursor + 8]) as usize
        } else {
            be32(&data[cursor + 4..cursor + 8]) as usize
        };
        let body = cursor + 10;
        let end = (body + fsize).min(body_all_end);
        if id == b"APIC" {
            if let Some(pic) = parse_apic(&data[body..end]) {
                return Some(pic);
            }
        }
        cursor = end;
    }
    None
}

/// APIC 正文：编码(1) mime(以 \0 结尾, latin1) 图片类型(1) 描述(按编码终止) 数据。
fn parse_apic(body: &[u8]) -> Option<Picture> {
    let (&enc, rest) = body.split_first()?;
    let nul = rest.iter().position(|&b| b == 0)?;
    let mime = String::from_utf8_lossy(&rest[..nul]).to_string();
    let mut p = nul + 1;
    if p >= rest.len() {
        return None;
    }
    let _pic_type = rest[p];
    p += 1;
    // 描述串的终止符随编码变：latin1/utf8 是 1 个 0，utf16 是 2 个 0
    if enc == 1 || enc == 2 {
        while p + 1 < rest.len() && !(rest[p] == 0 && rest[p + 1] == 0) {
            p += 2;
        }
        p = (p + 2).min(rest.len());
    } else {
        while p < rest.len() && rest[p] != 0 {
            p += 1;
        }
        p = (p + 1).min(rest.len());
    }
    if p >= rest.len() {
        return None;
    }
    Some(Picture {
        mime,
        data: rest[p..].to_vec(),
        source: "embedded".into(),
    })
}

fn syncsafe(b: &[u8]) -> u32 {
    ((b[0] as u32 & 0x7f) << 21)
        | ((b[1] as u32 & 0x7f) << 14)
        | ((b[2] as u32 & 0x7f) << 7)
        | (b[3] as u32 & 0x7f)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个最小的 ID3v2.3 文件：一个 APIC 帧。
    fn id3_with_apic(major: u8, mime: &str, desc: &[u8], enc: u8, img: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(enc);
        payload.extend_from_slice(mime.as_bytes());
        payload.push(0);
        payload.push(3); // front cover
        payload.extend_from_slice(desc);
        payload.extend_from_slice(img);

        let mut frame = Vec::new();
        frame.extend_from_slice(b"APIC");
        if major >= 4 {
            let n = payload.len() as u32;
            frame.extend_from_slice(&[
                ((n >> 21) & 0x7f) as u8,
                ((n >> 14) & 0x7f) as u8,
                ((n >> 7) & 0x7f) as u8,
                (n & 0x7f) as u8,
            ]);
        } else {
            frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        }
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&payload);

        let size = frame.len() as u32;
        let mut out = b"ID3".to_vec();
        out.extend_from_slice(&[major, 0, 0]);
        out.extend_from_slice(&[
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]);
        out.extend_from_slice(&frame);
        out
    }

    #[test]
    fn id3v23_apic_latin1_desc() {
        let img = b"JPEGDATA";
        let f = id3_with_apic(3, "image/jpeg", b"\0", 0, img);
        let pic = from_bytes(&f).expect("应当读到封面");
        assert_eq!(pic.mime, "image/jpeg");
        assert_eq!(pic.data, img.to_vec());
    }

    #[test]
    fn id3v24_apic_syncsafe_frame_size() {
        // 正文超过 127 字节：syncsafe 与普通大端在这个长度会分道扬镳
        let img = vec![0xABu8; 300];
        let f = id3_with_apic(4, "image/png", b"\0", 3, &img);
        let pic = from_bytes(&f).expect("应当读到封面");
        assert_eq!(pic.mime, "image/png");
        assert_eq!(pic.data.len(), 300);
    }

    #[test]
    fn id3_apic_utf16_description() {
        // UTF-16 描述串是双字节终止符，跳过长度算错就会把描述尾部当成图片数据
        let img = b"PNGDATA";
        let desc = [0xFFu8, 0xFE, b'c', 0, b'o', 0, b'v', 0, 0, 0];
        let f = id3_with_apic(3, "image/png", &desc, 1, img);
        let pic = from_bytes(&f).expect("应当读到封面");
        assert_eq!(pic.data, img.to_vec());
    }

    /// 造一个带 PICTURE 块的 FLAC 文件头。
    fn flac_with_picture(mime: &str, img: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&3u32.to_be_bytes()); // picture type: front cover
        body.extend_from_slice(&(mime.len() as u32).to_be_bytes());
        body.extend_from_slice(mime.as_bytes());
        body.extend_from_slice(&0u32.to_be_bytes()); // desc len
        body.extend_from_slice(&500u32.to_be_bytes()); // width
        body.extend_from_slice(&500u32.to_be_bytes()); // height
        body.extend_from_slice(&24u32.to_be_bytes()); // depth
        body.extend_from_slice(&0u32.to_be_bytes()); // colors
        body.extend_from_slice(&(img.len() as u32).to_be_bytes());
        body.extend_from_slice(img);

        let mut f = b"fLaC".to_vec();
        // 先来一个 STREAMINFO，验证"要跳过前面的块"
        f.push(0x00);
        f.extend_from_slice(&(34u32).to_be_bytes()[1..]);
        f.extend_from_slice(&[0u8; 34]);
        f.push(0x80 | 6);
        let len = body.len() as u32;
        f.extend_from_slice(&len.to_be_bytes()[1..]);
        f.extend_from_slice(&body);
        f
    }

    #[test]
    fn flac_picture_block() {
        let img = b"FLACIMAGE";
        let f = flac_with_picture("image/jpeg", img);
        let pic = from_bytes(&f).expect("应当读到封面");
        assert_eq!(pic.mime, "image/jpeg");
        assert_eq!(pic.data, img.to_vec());
        assert_eq!(pic.source, "embedded");
    }

    #[test]
    fn no_cover_returns_none() {
        let f = id3_with_apic(3, "image/jpeg", b"\0", 0, b"x");
        // 把帧 ID 改坏，变成不认识的帧
        let mut broken = f.clone();
        let pos = broken.windows(4).position(|w| w == b"APIC").unwrap();
        broken[pos] = b'X';
        assert!(from_bytes(&broken).is_none());
        // 完全不是音频
        assert!(from_bytes(b"not audio at all").is_none());
    }
}
