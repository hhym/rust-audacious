//! 播放队列：把文件/目录/CUE 展开成一串"可播条目"。
//!
//! 与 [`scan`](crate::scan) 的区别：`scan` 只回答"有哪些文件"，本模块回答
//! "要播哪几段"。一个 `.cue` 会展开成多轨，它引用的那个整轨音频文件不再单独出现
//! （否则整张专辑会被播两遍：一次分轨、一次整轨）。
//!
//! 三个容易做错的地方：
//! 1. **CUE 的 FILE 行可能指向不存在的名字**（抓轨改名、或干脆没写 FILE），
//!    这时按"同目录唯一的音频文件"兜底，而不是直接放弃整个 cue。
//! 2. **引用关系要先收集再输出**。cue 在自然序里可能排在音频文件之后，
//!    边走边标记会把整轨文件先播出去。
//! 3. **最后一轨没有终点**。`end = None` 表示解到文件尾，不要拿"最后一轨的起点
//!    加一个猜测时长"来造终点。

use crate::cue;
use crate::scan::{is_supported, natural_cmp};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 16;

/// 队列里的一条。区间语义与 [`Track`](crate::Track) 一致。
#[derive(Debug, Clone, PartialEq)]
pub struct QueueItem {
    /// 实际要打开的音频文件
    pub path: PathBuf,
    /// 起点（秒）
    pub start: f64,
    /// 终点（秒），`None` = 到文件尾
    pub end: Option<f64>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    /// 来自 cue 时是轨号
    pub track_no: Option<u32>,
    /// 来自哪个 cue 文件
    pub cue: Option<PathBuf>,
}

impl QueueItem {
    pub fn file(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            start: 0.0,
            end: None,
            title: None,
            artist: None,
            album: None,
            track_no: None,
            cue: None,
        }
    }

    pub fn to_track(&self) -> crate::Track {
        let mut t = crate::Track::range(&self.path, self.start, self.end);
        t.title = self.title.clone();
        t
    }

    /// 展示名：有标签用"艺术家 - 标题"，没有就用文件名（行内再带区间）。
    pub fn label(&self) -> String {
        let base = match (&self.artist, &self.title) {
            (Some(a), Some(t)) if !a.is_empty() => format!("{a} - {t}"),
            (_, Some(t)) => t.clone(),
            _ => self
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| self.path.display().to_string()),
        };
        match self.end {
            Some(e) => format!("{base}  [{:.2}-{:.2}s]", self.start, e),
            None if self.start > 0.0 => format!("{base}  [{:.2}s-]", self.start),
            None => base,
        }
    }

    /// 区间长度；到文件尾时为 `None`。
    pub fn span(&self) -> Option<f64> {
        self.end.map(|e| (e - self.start).max(0.0))
    }
}

/// 展开输入。目录递归、自然排序；`.cue` 展开成多轨。
pub fn expand<P: AsRef<Path>>(inputs: &[P]) -> Vec<QueueItem> {
    let mut out = Vec::new();
    for input in inputs {
        let p = input.as_ref();
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => {
                let mut files = Vec::new();
                walk(p, 0, &mut files);
                expand_dir(&files, &mut out);
            }
            Ok(_) => {
                if is_cue(p) {
                    expand_cue(p, &mut out);
                } else {
                    out.push(QueueItem::file(p));
                }
            }
            Err(_) => eprintln!("跳过（不存在）: {}", p.display()),
        }
    }
    out
}

fn is_cue(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cue"))
        .unwrap_or(false)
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
    entries.sort_by(|a, b| natural_cmp(&key(a), &key(b)));
    for p in entries {
        let meta = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            walk(&p, depth + 1, out);
        } else if is_supported(&p) || is_cue(&p) {
            out.push(p);
        }
    }
}

fn key(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 处理一个目录里的文件列表（已自然排序）。
fn expand_dir(files: &[PathBuf], out: &mut Vec<QueueItem>) {
    // 第一遍：所有 cue 引用了哪些音频文件
    let mut consumed: HashSet<PathBuf> = HashSet::new();
    let mut sheets: Vec<(PathBuf, Vec<QueueItem>)> = Vec::new();
    for f in files.iter().filter(|p| is_cue(p)) {
        let before = out.len();
        let _ = before;
        let items = cue_items(f, files);
        for it in &items {
            consumed.insert(canon(&it.path));
        }
        sheets.push((f.clone(), items));
    }

    // 第二遍：按自然序输出
    for f in files {
        if is_cue(f) {
            if let Some((_, items)) = sheets.iter().find(|(c, _)| c == f) {
                out.extend(items.iter().cloned());
            }
        } else if !consumed.contains(&canon(f)) {
            out.push(QueueItem::file(f));
        }
    }
}

fn canon(p: &Path) -> PathBuf {
    // 只做大小写/相对路径归一，不要求文件存在（cue 可能写错大小写）
    let s = p.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    PathBuf::from(s)
}

fn expand_cue(cue_path: &Path, out: &mut Vec<QueueItem>) {
    let items = cue_items(cue_path, &[]);
    if items.is_empty() {
        eprintln!("cue 里没有可用轨道: {}", cue_path.display());
    }
    out.extend(items);
}

/// 解析一个 cue，返回它包含的条目；`siblings` 是同目录文件（用于兜底找音频）。
fn cue_items(cue_path: &Path, siblings: &[PathBuf]) -> Vec<QueueItem> {
    let sheet = match cue::load(cue_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("读不了 cue {}: {e}", cue_path.display());
            return Vec::new();
        }
    };
    let dir = cue_path.parent().unwrap_or(Path::new("."));
    let audio = resolve_audio(cue_path, &sheet, dir, siblings);
    let Some(audio) = audio else {
        eprintln!("cue 找不到对应的音频文件: {}", cue_path.display());
        return Vec::new();
    };

    let mut items = Vec::new();
    let n = sheet.tracks.len();
    for (i, t) in sheet.tracks.iter().enumerate() {
        let end = sheet.tracks.get(i + 1).map(|n| n.start);
        items.push(QueueItem {
            path: audio.clone(),
            start: t.start,
            end,
            title: t.title.clone(),
            artist: t.performer.clone().or_else(|| sheet.performer.clone()),
            album: sheet.title.clone(),
            track_no: Some(t.number),
            cue: Some(cue_path.to_path_buf()),
        });
        let _ = n;
    }
    items
}

/// 找 cue 对应的音频文件，按可靠度依次尝试：
/// FILE 行 → 同名（cue 的 stem + 音频扩展名）→ 目录里唯一的音频文件。
fn resolve_audio(
    cue_path: &Path,
    sheet: &cue::CueSheet,
    dir: &Path,
    siblings: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(name) = &sheet.file {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
        // FILE 里有时写的是 Windows 路径分隔符
        let alt = dir.join(name.replace('\\', "/"));
        if alt.is_file() {
            return Some(alt);
        }
    }
    let stem = cue_path.file_stem()?.to_string_lossy().to_string();
    for ext in crate::scan::SUPPORTED_EXTS {
        for cand in [format!("{stem}.{ext}"), format!("{stem}.{}", ext.to_uppercase())] {
            let p = dir.join(&cand);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // 同目录只有一个音频文件时直接用（抓轨后改名是很常见的）。
    // 统一拷贝成 owned，避免 siblings 与临时读目录两种来源的生命周期纠缠。
    let mut audios: Vec<PathBuf> = siblings.iter().filter(|p| is_supported(p)).cloned().collect();
    if audios.is_empty() {
        if let Ok(rd) = std::fs::read_dir(dir) {
            audios = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| is_supported(p)).collect();
        }
    }
    audios.sort_by(|a, b| natural_cmp(&key(a), &key(b)));
    if audios.len() == 1 {
        return audios.into_iter().next();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ddb-queue-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const CUE: &str = "PERFORMER \"Band\"\nTITLE \"Album\"\nFILE \"album.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 01:00:00\n  TRACK 03 AUDIO\n    TITLE \"Three\"\n    INDEX 01 02:30:00\n";

    #[test]
    fn cue_expands_and_hides_the_whole_file() {
        let d = tmpdir("cue");
        std::fs::write(d.join("album.flac"), b"x").unwrap();
        std::fs::write(d.join("album.cue"), CUE).unwrap();
        std::fs::write(d.join("other.flac"), b"x").unwrap();

        let items = expand(&[&d]);
        let labels: Vec<String> = items.iter().map(|i| i.label()).collect();
        assert_eq!(items.len(), 4, "3 轨 cue + 1 个独立文件，整轨 album.flac 不应重复出现");
        assert!(labels[0].starts_with("Band - One"));
        // album.cue 自然序在 album.flac 之前，展开后仍占这个位置
        assert_eq!(items[1].start, 60.0);
        assert_eq!(items[1].end, Some(150.0));
        assert_eq!(items[2].start, 150.0);
        assert_eq!(items[2].end, None, "最后一轨没有终点");
        assert_eq!(items[3].path.file_name().unwrap(), "other.flac");
        assert_eq!(items[0].album.as_deref(), Some("Album"));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn cue_falls_back_to_same_stem_and_single_audio() {
        let d = tmpdir("fallback");
        // FILE 行写错名字，但同目录有同名音频
        std::fs::write(d.join("disc.cue"), CUE.replace("album.flac", "nope.flac")).unwrap();
        std::fs::write(d.join("disc.flac"), b"x").unwrap();
        let items = expand(&[d.join("disc.cue").as_path()]);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].path.file_name().unwrap(), "disc.flac");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn explicit_file_stays_whole() {
        let d = tmpdir("whole");
        std::fs::write(d.join("a.flac"), b"x").unwrap();
        let items = expand(&[d.join("a.flac").as_path()]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].start, 0.0);
        assert!(items[0].end.is_none());
        std::fs::remove_dir_all(&d).ok();
    }
}
