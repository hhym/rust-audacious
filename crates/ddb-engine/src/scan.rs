//! 播放列表来源：把命令行给的若干文件/目录展开成一串可播放路径。
//!
//! 这一层看起来只是"读目录"，但有两个决定听感的细节：
//!
//! 1. **自然排序**。按字节序排的话 `track10` 会排在 `track2` 前面，一整张专辑的顺序
//!    就散了。这里按"数字段的数值"比较，`2 < 10`。
//! 2. **显式给的文件不按扩展名过滤**。用户明确点名一个文件，即使扩展名不认识也应该
//!    试着解（symphonia 可能靠内容嗅探），而扫目录时必须过滤，否则会把封面 jpg、
//!    cue、log 全塞进队列。

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// 扫目录时认的扩展名。小写比较。
pub const SUPPORTED_EXTS: &[&str] = &[
    "flac", "mp3", "ogg", "oga", "opus", "wav", "wave", "m4a", "aac", "mp4", "caf",
];

const MAX_DEPTH: usize = 16;

pub fn is_supported(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(e) => {
            let e = e.to_ascii_lowercase();
            SUPPORTED_EXTS.contains(&e.as_str())
        }
        None => false,
    }
}

/// 展开输入列表：目录递归扫描（过滤扩展名、跳过隐藏项），文件原样保留。
/// 结果里目录内部自然排序，输入之间的相对顺序保持不变。
pub fn scan<P: AsRef<Path>>(inputs: &[P]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for input in inputs {
        let p = input.as_ref();
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => walk(p, 0, &mut out),
            Ok(_) => out.push(p.to_path_buf()),
            Err(_) => eprintln!("跳过（不存在）: {}", p.display()),
        }
    }
    out
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.') || name.starts_with('$')
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("跳过目录 {}: {e}", dir.display());
            return;
        }
    };
    let mut entries: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| !is_hidden(n))
                .unwrap_or(false)
        })
        .collect();
    entries.sort_by(|a, b| natural_cmp(&entry_key(a), &entry_key(b)));
    for p in entries {
        let meta = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            walk(&p, depth + 1, out);
        } else if is_supported(&p) {
            out.push(p);
        }
    }
}

fn entry_key(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 自然序比较：连续数字段按数值比，其余按字符比。
///
/// `track2 < track10`，`01 - a < 2 - b`，`a2b < a10b`。
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (0usize, 0usize);
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    while ai < ab.len() && bi < bb.len() {
        let (ad, bd) = (ab[ai].is_ascii_digit(), bb[bi].is_ascii_digit());
        if ad && bd {
            let (as_, ae) = digit_run(ab, ai);
            let (bs_, be) = digit_run(bb, bi);
            let an: u128 = a[as_..ae].parse().unwrap_or(0);
            let bn: u128 = b[bs_..be].parse().unwrap_or(0);
            match an.cmp(&bn) {
                Ordering::Equal => {}
                o => return o,
            }
            ai = ae;
            bi = be;
        } else {
            match ab[ai].cmp(&bb[bi]) {
                Ordering::Equal => {
                    ai += 1;
                    bi += 1;
                }
                o => return o,
            }
        }
    }
    (ab.len() - ai).cmp(&(bb.len() - bi))
}

fn digit_run(s: &[u8], start: usize) -> (usize, usize) {
    let mut end = start;
    while end < s.len() && s[end].is_ascii_digit() {
        end += 1;
    }
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_puts_track2_before_track10() {
        let mut v = vec!["track10.flac", "track2.flac", "track1.flac"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["track1.flac", "track2.flac", "track10.flac"]);
    }

    #[test]
    fn natural_order_handles_prefix_space_and_letters() {
        let mut v = vec!["2 - b", "01 - a", "10 - c", "1 - z"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["01 - a", "1 - z", "2 - b", "10 - c"]);
        assert_eq!(natural_cmp("a2b", "a10b"), Ordering::Less);
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
    }

    #[test]
    fn extension_filter_is_case_insensitive_and_rejects_junk() {
        assert!(is_supported(Path::new("x/a.FLAC")));
        assert!(is_supported(Path::new("x/a.Mp3")));
        assert!(!is_supported(Path::new("x/cover.jpg")));
        assert!(!is_supported(Path::new("x/noext")));
    }

    #[test]
    fn scan_walks_dir_and_keeps_explicit_files() {
        let root = std::env::temp_dir().join(format!("ddb-scan-{}", std::process::id()));
        let sub = root.join("disc2");
        std::fs::create_dir_all(&sub).unwrap();
        for f in ["z9.flac", "track10.mp3", "track2.mp3", ".hidden.mp3", "cover.jpg"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        std::fs::write(sub.join("b.wav"), b"x").unwrap();
        // 显式指定的文件即使扩展名不认识也要保留
        let explicit = root.join("notes.txt");
        std::fs::write(&explicit, b"x").unwrap();

        let list = scan(&[root.clone(), explicit.clone()]);
        let names: Vec<String> = list
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["b.wav", "track2.mp3", "track10.mp3", "z9.flac", "notes.txt"],
            "目录自然排序 + 递归 + 过滤，显式文件排在最后"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
