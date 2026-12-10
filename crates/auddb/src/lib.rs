//! auddb：把 ddb-rs 的解码内核接成 rodio 的 `Source`。
//!
//! 这一层**只换解码，不换输出**：rodio 的 `Sink`、`EqSource`、`TapSource`（频谱）
//! 全部保持不动，rust-audacious 的引擎线程、IPC、UI 都不用改。
//!
//! 换来的是 ddb-rs 已经做好的那部分能力：
//!   - CUE 分轨（本层 `open_decoder` 认 `Track::is_range`，交给 `RangeDecoder` 裁区间）
//!   - 各路容器（走 symphonia；ape/wv 这类需要 C 插件的格式本层不碰）
//!   - mp3 gapless 的宿主侧修正
//!
//! 注意：ddb 的解码器输出 f32 交错样本，这里转成 i16 交给 rodio——
//! rodio 的 `Sink` 混音是 f32 内部做的，i16 输入不损失精度量级（16 bit 源本来如此）。

use std::path::Path;
use std::time::Duration;

use ddb_abi::WaveFormat;
use rodio::source::{SeekError, Source};

/// 一次读多少帧。1024 帧 @44.1k ≈ 23ms，够喂 `Sink` 又不至于一次占太多内存。
const FRAMES_PER_READ: usize = 1024;

/// CUE 拆出来的一轨：`audio` 是 `FILE` 行指向的音频文件（已按 CUE 所在目录解析成绝对路径）。
#[derive(Debug, Clone, PartialEq)]
pub struct CueTrack {
    pub number: u32,
    pub title: String,
    pub artist: String,
    pub audio: std::path::PathBuf,
    /// 起点（秒，来自 INDEX 01）
    pub start: f64,
    /// 终点（秒，下一轨起点）；最后一轨为 None，表示到文件尾
    pub end: Option<f64>,
}

/// 探测一个音频文件的时长（秒）。打不开或容器不报时长就返回 None。
///
/// CUE 的最后一轨没有终点，它的时长只能这么来：`文件总时长 - 起点`。
/// 不探的话播放列表会把"整张专辑的时长"当成最后一首的时长，
/// 于是最后一轨显示 43:00、进度条也走 43 分钟。
/// 打开一个（可按区间的）解码器。
///
/// 为什么不直接用 `ddb_host::open_decoder`：ddb-host 是一个面向 C 插件 ABI 的大 crate
/// （播放列表、VFS、插件加载器都在里面），auddb 只需要"解一条文件"这一件事。
/// 所以这里把 ddb-host 里那 20 行逻辑原样带过来，好处是 vendored 依赖只剩
/// ddb-abi + ddb-engine 两个小 crate，仓库 clone 下来就能编。
///
/// 区间语义与 ddb-host 完全一致：先按整文件打开，再由 `RangeDecoder` 在外层裁，
/// 这样"从第 N 秒开始"的精度只在这一处保证，各个解码器不用各写一遍。
fn open_decoder(
    track: &ddb_engine::Track,
) -> Result<Box<dyn ddb_engine::Decoder>, ddb_engine::DecodeError> {
    if track.is_range() {
        let inner = ddb_engine::SymphoniaDecoder::open(&track.whole())?;
        return Ok(Box::new(ddb_engine::RangeDecoder::new(
            Box::new(inner),
            track.offset_sec,
            track.end_sec,
        )));
    }
    Ok(Box::new(ddb_engine::SymphoniaDecoder::open(track)?))
}

pub fn media_duration(path: &Path) -> Option<f64> {
    // symphonia 对 ape/wv/tta 这类容器只能靠「猜」：内置的 mp3 解复用器会把整个文件当成
    // 一帧帧垃圾扫过去（28MB 的专辑能刷出 5 千多行 warn，还要几百毫秒）。这类格式的时长
    // 交给上层 ffmpeg 兜底去算，这里直接判否，别硬试。
    if !symphonia_maybe_knows(path) {
        return None;
    }
    let track = ddb_engine::Track::new(path);
    open_decoder(&track).ok().and_then(|d| d.duration())
}

/// 按扩展名判断 symphonia 默认注册的解复用器有没有戏；没戏就别让它去猜。
fn symphonia_maybe_knows(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "flac" | "mp3" | "wav" | "wave" | "ogg" | "oga" | "opus" | "m4a" | "mp4" | "aac" | "adts"
            | "caf"
    )
}

/// 没写 `FILE` 时的兜底：按 CUE 同名音频猜扩展名（CUE + 同名 flac/wav 是最常见的发片方式）。
fn same_stem_audio(cue: &Path, dir: &Path) -> anyhow::Result<std::path::PathBuf> {
    let stem = cue.file_stem().map(|s| s.to_os_string()).unwrap_or_default();
    for ext in ["wav", "flac", "ape", "wv", "mp3", "ogg", "m4a"] {
        let cand = dir.join(&stem).with_extension(ext);
        if cand.exists() {
            return Ok(cand);
        }
    }
    anyhow::bail!("CUE 没写 FILE，且同目录下找不到同名音频：{}", cue.display())
}

/// 解析一个 `.cue`，给出可直接放进播放列表的 N 条区间。
///
/// 三个容易错的地方都在这里收口：
///   - `FILE` 行是相对 CUE 所在目录的，不是相对当前工作目录；
///   - 没写 `FILE` 时按同名音频猜扩展名；
///   - 多文件 CUE（一个 `FILE` 跟一组 TRACK）里，每轨的 `INDEX 01` 是相对**它自己那个文件**
///     的时间轴，所以终点只在“下一轨还在同一个文件”时才取下一轨起点，跨文件时按本文件
///     总时长收口——否则跨文件那轨的时长会算成负数或者整张专辑的长度。
pub fn cue_tracks(cue: &Path) -> anyhow::Result<Vec<CueTrack>> {
    let sheet = ddb_engine::cue::load(cue)?;
    if sheet.tracks.is_empty() {
        anyhow::bail!("CUE 里没有 TRACK 行：{}", cue.display());
    }
    let dir = cue.parent().unwrap_or_else(|| Path::new("."));
    let album_artist = sheet.performer.clone().unwrap_or_default();

    // 同一个文件可能承载好多轨，时长只探一次（探时长要开一次解码器，别每轨都开）
    let mut dur_cache: std::collections::HashMap<std::path::PathBuf, Option<f64>> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(sheet.tracks.len());

    for (i, t) in sheet.tracks.iter().enumerate() {
        let name = t
            .file
            .as_deref()
            .or(sheet.file.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let audio = match name {
            Some(f) => dir.join(f),
            None => same_stem_audio(cue, dir)?,
        };
        if !audio.exists() {
            anyhow::bail!("CUE 指向的音频不存在：{}", audio.display());
        }

        let own_total = *dur_cache
            .entry(audio.clone())
            .or_insert_with(|| media_duration(&audio));

        // 下一轨还在同一个文件里，才能拿它的位置当本轨终点。
        // 有 INDEX 00 就用 pre-gap 起点（CD 语义里 pre-gap 归下一轨），否则用 INDEX 01。
        let next_start = sheet
            .tracks
            .get(i + 1)
            .filter(|n| n.file == t.file)
            .map(|n| n.pregap.unwrap_or(n.start));
        let end = next_start.or(own_total);

        out.push(CueTrack {
            number: t.number,
            title: t.title.clone().unwrap_or_default(),
            artist: t.performer.clone().unwrap_or_else(|| album_artist.clone()),
            audio,
            start: t.start,
            end,
        });
    }
    Ok(out)
}

pub struct DdbSource {
    dec: Box<dyn ddb_engine::Decoder>,
    format: WaveFormat,
    channels: u16,
    sample_rate: u32,
    total: Option<Duration>,
    /// 当前这一块已转成 i16 的样本（交错），`pos` 是读到哪了。
    buf: Vec<i16>,
    pos: usize,
}

impl DdbSource {
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let track = ddb_engine::Track::new(path);
        let dec = open_decoder(&track)?;
        let format = dec.format();
        let channels = format.channels.max(1) as u16;
        let sample_rate = format.samplerate.max(1) as u32;
        let total = dec.duration().map(Duration::from_secs_f64);
        Ok(Self {
            dec,
            format,
            channels,
            sample_rate,
            total,
            buf: Vec::new(),
            pos: 0,
        })
    }

    /// CUE 分轨用：`[start, end)` 秒，`end` 为空表示到文件尾。
    ///
    /// 区间裁剪交给 ddb 的 `RangeDecoder`，本层不重复实现偏移，
    /// 免得"每个解码器各自算一遍起点"这种错误分散在各处。
    pub fn open_range(
        path: impl AsRef<Path>,
        start: f64,
        end: Option<f64>,
    ) -> anyhow::Result<Self> {
        let track = ddb_engine::Track::range(path, start, end);
        let dec = open_decoder(&track)?;
        let format = dec.format();
        let channels = format.channels.max(1) as u16;
        let sample_rate = format.samplerate.max(1) as u32;
        let total = dec.duration().map(Duration::from_secs_f64);
        Ok(Self {
            dec,
            format,
            channels,
            sample_rate,
            total,
            buf: Vec::new(),
            pos: 0,
        })
    }

    pub fn format(&self) -> WaveFormat {
        self.format
    }

    /// 跳转。rodio 的 `try_seek` 只能在 `Source` 内部表达 `SeekError`，
    /// 而 ddb 的错误类型跨不过来，所以引擎层走这个显式接口（见 audacious/src/engine.rs 的 seek）。
    pub fn seek_to(&mut self, secs: f64) -> anyhow::Result<()> {
        self.dec.seek(secs.max(0.0))?;
        self.buf.clear();
        self.pos = 0;
        Ok(())
    }

    pub fn position(&self) -> f64 {
        self.dec.position()
    }

    pub fn duration(&self) -> Option<f64> {
        self.dec.duration()
    }

    fn refill(&mut self) -> bool {
        self.buf.clear();
        self.pos = 0;
        let mut tmp = vec![0f32; FRAMES_PER_READ * self.channels as usize];
        match self.dec.read(&mut tmp) {
            Ok(0) => false,
            Ok(frames) => {
                let n = frames * self.channels as usize;
                self.buf.reserve(n);
                for s in &tmp[..n] {
                    // f32 → i16：先夹到 [-1, 1]，再四舍五入。
                    // 直接 `as i16` 在 Rust 里是饱和转换，和 C 的截断行为不同，这里显式 round。
                    let v = (s.clamp(-1.0, 1.0) * 32767.0).round();
                    self.buf.push(v as i16);
                }
                true
            }
            Err(e) => {
                log::warn!("ddb 解码失败，提前结束：{e}");
                false
            }
        }
    }
}

impl Iterator for DdbSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        if self.pos >= self.buf.len() && !self.refill() {
            return None;
        }
        let s = self.buf[self.pos];
        self.pos += 1;
        Some(s)
    }
}

impl Source for DdbSource {
    fn current_frame_len(&self) -> Option<usize> {
        // 块大小固定，但最后一块可能短；返回 None 让 rodio 按需取。
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total
    }

    fn try_seek(&mut self, _pos: Duration) -> Result<(), SeekError> {
        // 见 `seek_to`：rodio 的 SeekError 装不下 ddb 的错误。
        Err(SeekError::NotSupported { underlying_source: "auddb::DdbSource" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 现造一个 WAV，避免测试依赖外部素材。
    fn tiny_wav(path: &Path, secs: f64) -> anyhow::Result<()> {
        let rate = 44100u32;
        let frames = (rate as f64 * secs) as usize;
        let mut data = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / rate as f32;
            let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            data.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes());
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        let mut f = std::fs::File::create(path)?;
        f.write_all(&out)?;
        Ok(())
    }

    #[test]
    fn opens_and_decodes_a_wav() {
        let dir = std::env::temp_dir().join(format!("auddb-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("tiny.wav");
        tiny_wav(&p, 0.1).unwrap();

        let mut src = DdbSource::open(&p).expect("ddb 应该能打开这个 wav");
        assert_eq!(src.channels(), 1);
        assert_eq!(src.sample_rate(), 44100);
        let total = src.total_duration().expect("wav 应该能报时长");
        assert!((total.as_secs_f64() - 0.1).abs() < 0.02, "时长 {} 不对", total.as_secs_f64());

        // 前 100 个样本里至少有一个不为 0（不是静音）
        let nz = (0..100).filter(|_| src.next().map(|s| s != 0).unwrap_or(false)).count();
        assert!(nz > 0, "解出来全是静音，说明根本没读到样本");
    }

    #[test]
    fn seek_moves_position() {
        let dir = std::env::temp_dir().join(format!("auddb-seek-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("tiny.wav");
        tiny_wav(&p, 0.1).unwrap();
        let mut src = DdbSource::open(&p).unwrap();
        src.seek_to(0.05).unwrap();
        let pos = src.position();
        assert!((pos - 0.05).abs() < 0.03, "seek 后位置是 {pos}");
    }

    #[test]
    fn decoded_samples_match_original_pcm() {
        // 对拍：DdbSource 吐出来的 i16 必须和造 WAV 时写进去的 PCM 一致（±2 LSB）。
        // ddb 内部走 f32，量化往返会差最低几位，但波形不能变。
        let dir = std::env::temp_dir().join(format!("auddb-pcm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("tiny.wav");
        tiny_wav(&p, 0.1).unwrap();

        let rate = 44100.0f32;
        let mut src = DdbSource::open(&p).unwrap();
        let mut got = Vec::with_capacity(4410);
        for _ in 0..4410 {
            match src.next() {
                Some(s) => got.push(s),
                None => break,
            }
        }
        assert_eq!(got.len(), 4410, "样本数不对：{}", got.len());
        for (i, &g) in got.iter().enumerate() {
            let t = i as f32 / rate;
            let want = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
            let diff = (g as i32 - want as i32).abs();
            assert!(diff <= 2, "第 {i} 个样本 {g} 与原始 {want} 差 {diff}");
        }
    }

    #[test]
    fn range_keeps_only_the_requested_slice() {
        // CUE 分轨的实际行为：0.3 秒文件里取 [0.1, 0.2)，应该正好 0.1 秒、4410 个样本。
        let dir = std::env::temp_dir().join(format!("auddb-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("whole.wav");
        tiny_wav(&p, 0.3).unwrap();

        let mut src = DdbSource::open_range(&p, 0.1, Some(0.2)).expect("区间应该能打开");
        assert_eq!(src.channels(), 1);
        let total = src.total_duration().expect("区间应该能报时长");
        assert!((total.as_secs_f64() - 0.1).abs() < 0.01, "区间时长 {} 不对", total.as_secs_f64());

        let got: usize = (&mut src).count();
        assert!((got as i64 - 4410).abs() <= 8, "区间样本数 {got} 不等于 4410");

        // 区间起点必须是 440Hz 正弦的正相位附近，而不是原文件第 0 个样本。
        let mut src2 = DdbSource::open_range(&p, 0.1, Some(0.2)).unwrap();
        let first = src2.next().unwrap();
        let at_010 = ((2.0 * std::f32::consts::PI * 440.0 * 0.1).sin() * 32767.0) as i16;
        let diff = (first as i32 - at_010 as i32).abs();
        assert!(diff <= 400, "区间起点样本 {first} 与 0.1 秒处的 {at_010} 差 {diff}，像是没裁");
    }

    #[test]
    fn cue_tracks_resolves_relative_file_and_splits() {
        // CUE 的 FILE 行是相对 CUE 目录的：这里故意把 CUE 放在子目录，
        // 若实现里用了"当前工作目录"，这个测试就会因为找不到文件而失败。
        let root = std::env::temp_dir().join(format!("auddb-cue-{}", std::process::id()));
        let sub = root.join("album");
        std::fs::create_dir_all(&sub).unwrap();
        let wav = sub.join("tone.wav");
        tiny_wav(&wav, 3.0).unwrap();
        let cue = sub.join("album.cue");
        std::fs::write(
            &cue,
            "FILE \"tone.wav\" WAVE\n  TRACK 01 AUDIO\n    TITLE \"第一段\"\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    TITLE \"第二段\"\n    PERFORMER \"某人\"\n    INDEX 01 00:01:00\n  TRACK 03 AUDIO\n    INDEX 01 00:02:00\n",
        )
        .unwrap();

        let tracks = cue_tracks(&cue).expect("应该能解析");
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].title, "第一段");
        assert_eq!(tracks[1].artist, "某人");
        assert_eq!(tracks[0].start, 0.0);
        assert!((tracks[1].start - 1.0).abs() < 0.001);
        assert_eq!(tracks[0].end, Some(1.0));
        assert!(
            (tracks[2].end.unwrap_or(0.0) - 3.0).abs() < 0.05,
            "最后一轨的终点应该探到文件时长 3.0，实际 {:?}",
            tracks[2].end
        );
        assert!(tracks[0].audio.exists(), "FILE 行应按 CUE 目录解析");
    }

    #[test]
    fn cue_without_file_line_guesses_same_stem() {
        let root = std::env::temp_dir().join(format!("auddb-cue2-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        tiny_wav(&root.join("noFile.wav"), 0.5).unwrap();
        let cue = root.join("noFile.cue");
        std::fs::write(&cue, "TRACK 01 AUDIO\n  INDEX 01 00:00:00\n").unwrap();
        let tracks = cue_tracks(&cue).expect("同名音频应该能猜到");
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].audio.ends_with("noFile.wav"));
    }

    /// ape/wv 这类 symphonia 只认识扩展名外的容器：别把整文件交给它逐帧猜。
    #[test]
    fn duration_probe_skips_containers_symphonia_cannot_read() {
        use std::path::Path;
        assert!(!symphonia_maybe_knows(Path::new("album.ape")));
        assert!(!symphonia_maybe_knows(Path::new("album.WV")));
        assert!(!symphonia_maybe_knows(Path::new("album.tta")));
        assert!(symphonia_maybe_knows(Path::new("album.flac")));
        assert!(symphonia_maybe_knows(Path::new("album.MP3")));
        assert!(symphonia_maybe_knows(Path::new("album.wav")));
        assert!(
            media_duration(Path::new("album.ape")).is_none(),
            "不存在的 ape 不该被探成某个时长"
        );
    }

}
