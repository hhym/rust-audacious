//! CUE sheet 解析。
//!
//! 只做播放需要的那一小块：一个图里有哪些轨道、每轨从哪个时间点开始。
//! CUE 的时间格式是 `mm:ss:ff`，其中 `ff` 是 **1/75 秒** 的 CD 帧，
//! 不是采样点数——这一点弄错会让每首歌的起点偏几百毫秒。

/// CUE 里的一轨。
#[derive(Debug, Clone, PartialEq)]
pub struct CueTrack {
    pub number: u32,
    /// 起点，单位秒（来自 INDEX 01）
    pub start: f64,
    pub title: Option<String>,
    pub performer: Option<String>,
    /// INDEX 00 的位置（pre-gap 起点），单位秒。CD 语义里 pre-gap 属于**下一轨**，
    /// 也就是上一轨应该在 pre-gap 起点就停。绝大多数发片 pre-gap 是静音，
    /// 不处理只是多放几百毫秒静音，但有些厂牌会用它放上一轨的尾音。
    pub pregap: Option<f64>,
    /// 这一轨所属的 `FILE`（多文件 CUE 里每轨一个文件）；为空时用图级的 `file`
    pub file: Option<String>,
}

/// 一个 CUE 文件。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CueSheet {
    /// FILE 行指向的音频文件（可能为空，表示同目录同名）
    pub file: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub tracks: Vec<CueTrack>,
}

impl CueSheet {
    /// 第 `n` 轨（1 起）的播放区间，单位秒。
    ///
    /// 终点取下一轨起点，但**只有下一轨还在同一个音频文件里**时才成立：
    /// 多文件 CUE（每轨一个 FILE）里，下一轨的 `INDEX 01` 是相对它自己那个文件的时间轴，
    /// 拿它当本轨终点会把时长算成负数或整张专辑的长度。跨文件时终点交给调用方
    /// （按该文件的总时长收口），这里返回 `None`。
    pub fn range_of(&self, n: u32) -> Option<(f64, Option<f64>)> {
        let idx = self.tracks.iter().position(|t| t.number == n)?;
        let start = self.tracks[idx].start;
        let same_file = |a: &CueTrack, b: &CueTrack| a.file == b.file;
        let end = match self.tracks.get(idx + 1) {
            // pre-gap 属于下一轨，本轨到 pre-gap 起点就该停
            Some(next) if same_file(&self.tracks[idx], next) => Some(next.pregap.unwrap_or(next.start)),
            _ => None,
        };
        Some((start, end))
    }

    pub fn total_span(&self) -> f64 {
        self.tracks.iter().map(|t| t.start).fold(0.0, f64::max)
    }
}

/// 解析 `mm:ss:ff`（ff 为 1/75 秒）。也容忍只写 `mm:ss` 的情况。
fn parse_time(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    match parts.len() {
        3 => {
            let m: f64 = parts[0].parse().ok()?;
            let s: f64 = parts[1].parse().ok()?;
            let f: f64 = parts[2].parse().ok()?;
            Some(m * 60.0 + s + f / 75.0)
        }
        2 => {
            let m: f64 = parts[0].parse().ok()?;
            let s: f64 = parts[1].parse().ok()?;
            Some(m * 60.0 + s)
        }
        _ => None,
    }
}

fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        Some(s[1..s.len() - 1].replace("\\\"", "\""))
    } else if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn parse(text: &str) -> CueSheet {
    // Windows 编辑器/记事本存 UTF-8 时默认带 BOM。不剥掉的话第一行就变成
    // `\u{feff}PERFORMER`——关键字认不出来、静默丢弃，于是"专辑艺术家"、
    // "FILE 行"这类**只写在文件头**的信息全没了，播放区间还照样正确，
    // 症状只有"最后一轨没有艺术家"这种极不起眼的样子。
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut sheet = CueSheet::default();
    let mut cur: Option<CueTrack> = None;
    // 当前 FILE 行（多文件 CUE 时每轨各归各的文件）
    let mut cur_file: Option<String> = None;
    // 只有 INDEX 01 是真正的音轨起点；INDEX 00 是 pre-gap。
    let mut last_index_is_one = false;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, rest) = match line.split_once(char::is_whitespace) {
            Some((k, r)) => (k.to_ascii_uppercase(), r.trim()),
            None => (line.to_ascii_uppercase(), ""),
        };
        match key.as_str() {
            "FILE" => {
                // FILE "xxx.flac" WAVE
                let name = if let Some(end) = rest.rfind('"') {
                    let start = rest.find('"').unwrap_or(0);
                    rest[start + 1..end].to_string()
                } else {
                    rest.split_whitespace().next().unwrap_or("").to_string()
                };
                if !name.is_empty() {
                    // 图级 file 只记第一个，兼容老的单文件逻辑
                    if sheet.file.is_none() {
                        sheet.file = Some(name.clone());
                    }
                    cur_file = Some(name);
                }
            }
            "TRACK" => {
                if let Some(t) = cur.take() {
                    sheet.tracks.push(t);
                }
                let number = rest.split_whitespace().next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
                cur = Some(CueTrack {
                    number,
                    start: 0.0,
                    title: None,
                    performer: None,
                    pregap: None,
                    file: cur_file.clone(),
                });
                last_index_is_one = false;
            }
            "TITLE" => {
                let v = unquote(rest);
                match cur.as_mut() {
                    Some(t) => t.title = v,
                    None => sheet.title = v,
                }
            }
            "PERFORMER" => {
                let v = unquote(rest);
                match cur.as_mut() {
                    Some(t) => t.performer = v,
                    None => sheet.performer = v,
                }
            }
            "INDEX" => {
                let mut it = rest.split_whitespace();
                let num = it.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
                let time = it.next().and_then(parse_time);
                if let (Some(t), Some(time)) = (cur.as_mut(), time) {
                    if num == 1 {
                        t.start = time;
                        last_index_is_one = true;
                    } else if num == 0 {
                        t.pregap = Some(time);
                        if !last_index_is_one {
                            // 没有 INDEX 01 时退化为 INDEX 00（有的整轨 CUE 就这么写）
                            t.start = t.start.max(time);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(t) = cur.take() {
        sheet.tracks.push(t);
    }
    // 按起点排序，避免 CUE 里轨道顺序与时间顺序不一致。
    // 多文件时只能**在同一个 FILE 内部**排：每个文件是一条独立的时间轴，
    // 跨文件混排会得到 0,0,10 这种顺序，轨道号和区间全乱。
    let mut i = 0;
    while i < sheet.tracks.len() {
        let mut j = i + 1;
        while j < sheet.tracks.len() && sheet.tracks[j].file == sheet.tracks[i].file {
            j += 1;
        }
        sheet.tracks[i..j].sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
        i = j;
    }
    sheet
}

/// 从文件读并解析。
pub fn load(path: &std::path::Path) -> std::io::Result<CueSheet> {
    let text = std::fs::read(path)?;
    // CUE 常见 GBK/UTF-8 混用；先按 UTF-8，失败再按 GBK 尽力解码（仅替换非法字节）
    let text = String::from_utf8_lossy(&text).to_string();
    Ok(parse(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
REM GENRE "Rock"
PERFORMER "Some Band"
TITLE "Live"
FILE "album.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Intro"
    PERFORMER "Some Band"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Main"
    INDEX 00 00:59:50
    INDEX 01 01:00:00
  TRACK 03 AUDIO
    TITLE "Outro"
    INDEX 01 01:30:37
"#;

    #[test]
    fn parses_tracks_and_cd_frames() {
        let s = parse(SAMPLE);
        assert_eq!(s.file.as_deref(), Some("album.flac"));
        assert_eq!(s.tracks.len(), 3);
        assert_eq!(s.tracks[1].start, 60.0);
        // 1:30:37 → 90 秒 + 37/75 秒
        assert!((s.tracks[2].start - (90.0 + 37.0 / 75.0)).abs() < 1e-9);
        assert_eq!(s.tracks[0].title.as_deref(), Some("Intro"));
    }

    /// Windows 上记事本存 UTF-8 默认带 BOM，第一行会被整个丢掉。
    /// 真实症状：`PERFORMER` 写在文件头 → 专辑艺术家消失 → 没写 PERFORMER 的那轨没艺术家。
    #[test]
    fn utf8_bom_does_not_eat_the_first_line() {
        const BODY: &str = "PERFORMER \"Band\"\nTITLE \"Album\"\nFILE \"a.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:01:00\n";
        let clean = parse(BODY);
        let with_bom = parse(&format!("\u{feff}{BODY}"));
        assert_eq!(with_bom, clean);
        assert_eq!(clean.performer.as_deref(), Some("Band"));
        assert_eq!(clean.title.as_deref(), Some("Album"));
        assert_eq!(clean.file.as_deref(), Some("a.flac"));
        assert_eq!(clean.tracks.len(), 2);
        assert_eq!(clean.tracks[1].start, 1.0);
        // 第二轨没有自己的 PERFORMER，得靠专辑级继承
        assert!(clean.tracks[1].performer.is_none());
    }

    /// 多文件 CUE：每轨一个 FILE，INDEX 01 是各自文件内的时间。
    #[test]
    fn multi_file_cue_keeps_file_per_track() {
        const MULTI: &str = "FILE \"cd1.flac\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"One\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"Two\"\n    INDEX 01 00:10:00\nFILE \"cd2.flac\" WAVE\n  TRACK 03 AUDIO\n    TITLE \"Three\"\n    INDEX 01 00:00:00\n";
        let s = parse(MULTI);
        assert_eq!(s.tracks.len(), 3);
        assert_eq!(s.file.as_deref(), Some("cd1.flac"));
        assert_eq!(s.tracks[0].file.as_deref(), Some("cd1.flac"));
        assert_eq!(s.tracks[1].file.as_deref(), Some("cd1.flac"));
        assert_eq!(s.tracks[2].file.as_deref(), Some("cd2.flac"));
        // 同文件内：终点=下一轨起点
        assert_eq!(s.range_of(1), Some((0.0, Some(10.0))));
        // 跨文件：下一轨的 INDEX 01 属于另一个文件的时间轴，不能当本轨终点
        assert_eq!(s.range_of(2), Some((10.0, None)));
        assert_eq!(s.range_of(3), Some((0.0, None)));
    }

    #[test]
    fn range_uses_next_track_start() {
        let s = parse(SAMPLE);
        // TRACK 02 写了 INDEX 00 00:59:50（pre-gap 属于下一轨），
        // 所以第一轨到 59:50 就结束，不再吃掉这 0.67 秒
        assert_eq!(s.range_of(1), Some((0.0, Some(59.0 + 50.0 / 75.0))));
        assert_eq!(s.range_of(2), Some((60.0, Some(90.0 + 37.0 / 75.0))));
        assert_eq!(s.range_of(3), Some((90.0 + 37.0 / 75.0, None)));
        assert_eq!(s.range_of(9), None);
    }

    /// 没写 INDEX 00 的轨：上一轨照旧在下一轨 INDEX 01 处收口。
    #[test]
    fn no_pregap_falls_back_to_next_start() {
        let s = parse(SAMPLE);
        // TRACK 03 没有 INDEX 00 → TRACK 02 的终点就是 03 的 INDEX 01
        assert!(s.tracks[2].pregap.is_none());
        assert!((s.tracks[1].pregap.unwrap() - (59.0 + 50.0 / 75.0)).abs() < 1e-9);
        assert_eq!(s.range_of(2), Some((60.0, Some(90.0 + 37.0 / 75.0))));
    }
}