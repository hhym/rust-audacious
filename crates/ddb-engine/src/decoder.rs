//! 解码器抽象。
//!
//! 与 C 侧的 `DB_decoder_t` 一一对应，但用 trait + 所有权代替函数指针表：
//! - C: `open()` 返回 `DB_fileinfo_t*`，`init(info, it)`，`read(info, buf, n)`
//! - Rust: `open()` 构造自身，`read(&mut [f32])` 直接返回帧数
//!
//! C 插件通过 `ddb-host` 里的适配器实现本 trait，因此引擎不区分解码器来自哪一侧。

use ddb_abi::WaveFormat;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub enum DecodeError {
    Io(std::io::Error),
    Unsupported(String),
    Upstream(String),
    EndOfStream,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Io(e) => write!(f, "io: {e}"),
            DecodeError::Unsupported(s) => write!(f, "unsupported: {s}"),
            DecodeError::Upstream(s) => write!(f, "decoder: {s}"),
            DecodeError::EndOfStream => write!(f, "end of stream"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<std::io::Error> for DecodeError {
    fn from(e: std::io::Error) -> Self {
        DecodeError::Io(e)
    }
}

/// 一条待播放的音轨。CUE 分轨时 `offset_sec` / `end_sec` 非空。
///
/// 区间语义由 [`RangeDecoder`] 统一负责：解码器本身总是从文件开头解，
/// 分轨只在外层裁，避免"每个解码器各自实现一遍偏移"。
#[derive(Debug, Clone)]
pub struct Track {
    pub path: PathBuf,
    pub title: Option<String>,
    /// 起点（秒），0 表示整文件
    pub offset_sec: f64,
    /// 终点（秒），`None` 表示到文件尾
    pub end_sec: Option<f64>,
    /// 容器拿不到时长时的兜底值（一般不用）
    pub duration_sec: Option<f64>,
}

impl Track {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            title: None,
            offset_sec: 0.0,
            end_sec: None,
            duration_sec: None,
        }
    }

    /// 一条 CUE 分轨：`[start, end)`，`end` 为空表示到文件尾。
    pub fn range(path: impl AsRef<Path>, start: f64, end: Option<f64>) -> Self {
        Self { offset_sec: start.max(0.0), end_sec: end, ..Self::new(path) }
    }

    /// 是否需要区间裁剪。
    pub fn is_range(&self) -> bool {
        self.offset_sec > 0.0 || self.end_sec.is_some()
    }

    /// 去掉区间信息，得到"整文件"的版本（给内层解码器用）。
    pub fn whole(&self) -> Self {
        Self { offset_sec: 0.0, end_sec: None, duration_sec: None, ..self.clone() }
    }
}

///
/// `Box<dyn Decoder>` 自身也实现 `Decoder`：这样"按扩展名挑解码器"的工厂
/// 返回的 `Box<dyn Decoder>` 可以直接塞进任何收 `Box<dyn Decoder>` 的地方，
/// 不必在多处引入第二层泛型。
impl<T: Decoder + ?Sized> Decoder for Box<T> {
    fn format(&self) -> WaveFormat {
        (**self).format()
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        (**self).read(out)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), DecodeError> {
        (**self).seek(seconds)
    }

    fn position(&self) -> f64 {
        (**self).position()
    }

    fn title(&self) -> String {
        (**self).title()
    }

    fn duration(&self) -> Option<f64> {
        (**self).duration()
    }
}

/// 解码器实例。生命周期由引擎线程持有，因此要求 `Send`。
pub trait Decoder: Send {
    /// 输出格式（交错、f32）。
    fn format(&self) -> WaveFormat;

    /// 读取最多 `out.len() / channels` 帧，返回实际帧数；0 表示流结束。
    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError>;

    /// 跳转到绝对秒数。失败时不应破坏当前解码状态。
    fn seek(&mut self, seconds: f64) -> Result<(), DecodeError>;

    /// 当前播放位置（秒）。
    fn position(&self) -> f64;

    /// 展示名，用于事件回报。
    fn title(&self) -> String {
        "unknown".into()
    }

    /// 总时长（秒）。能拿到的容器才报，拿不到返回 `None`（UI 就该把进度条画成不确定态）。
    fn duration(&self) -> Option<f64> {
        None
    }
}

// ------------------------------------------------------------------ symphonia

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder as SDecoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

/// 基于 symphonia 的原生解码器：flac / mp3 / aac / m4a / ogg-vorbis / wav / pcm。
pub struct SymphoniaDecoder {
    reader: Box<dyn FormatReader>,
    decoder: Box<dyn SDecoder>,
    track_id: u32,
    sample_rate: u32,
    channels: usize,
    position_frames: u64,
    seek_anchor_sec: f64,
    title: String,
    pending: Vec<f32>,
    /// seek 后还需要丢弃的前导帧数（symphonia 只能定位到包边界，
    /// 包首比目标点早，必须自己裁掉多出来的部分才能做到逐样本精确）
    seek_skip: Option<u64>,
    /// 容器报的总时长（秒），拿不到就是 `None`。
    duration: Option<f64>,
    _file: std::fs::File,
}

impl SymphoniaDecoder {
    pub fn open(track: &Track) -> Result<Self, DecodeError> {
        let file = std::fs::File::open(&track.path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if let Some(ext) = track.path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
            .map_err(|e| DecodeError::Unsupported(e.to_string()))?;

        let reader = probed.format;
        let track_ref = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != symphonia::core::codecs::CODEC_TYPE_NULL)
            .ok_or_else(|| DecodeError::Unsupported("no decodable track".into()))?;

        let track_id = track_ref.id;
        let params = track_ref.codec_params.clone();
        let sample_rate = params.sample_rate.ok_or_else(|| DecodeError::Unsupported("unknown sample rate".into()))?;
        let channels = params.channels.map(|c| c.count()).unwrap_or(2);

        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(|e| DecodeError::Unsupported(e.to_string()))?;

        let title = track
            .title
            .clone()
            .or_else(|| track.path.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "unknown".into());

        // 总时长：`n_frames` 不是所有容器都有（mp3 要靠 Xing/Info 帧），
        // 拿不到就老实报 None，别拿"当前已解了多少"当总长去骗进度条。
        let duration = params
            .n_frames
            .map(|n| n as f64 / sample_rate as f64 - track.offset_sec)
            .filter(|d| *d > 0.0)
            .or(track.duration_sec);

        Ok(Self {
            reader,
            decoder,
            track_id,
            sample_rate,
            channels,
            position_frames: 0,
            seek_anchor_sec: 0.0,
            title,
            pending: Vec::new(),
            seek_skip: None,
            duration,
            _file: std::fs::File::open(&track.path)?,
        })
    }
}

impl Decoder for SymphoniaDecoder {
    fn format(&self) -> WaveFormat {
        WaveFormat { bps: 32, channels: self.channels as i32, samplerate: self.sample_rate as i32, channelmask: 0, is_float: 1, flags: 0 }
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let ch = self.channels.max(1);
        let max_frames = out.len() / ch;
        let mut written = 0;

        // 先吐上一次解出来但没被消费完的样本
        while written < max_frames && !self.pending.is_empty() {
            let take = ((max_frames - written) * ch).min(self.pending.len());
            out[written * ch..written * ch + take].copy_from_slice(&self.pending[..take]);
            self.pending.drain(..take);
            written += take / ch;
        }

        while written < max_frames {
            let packet = match self.reader.next_packet() {
                Ok(p) => p,
                Err(symphonia::core::errors::Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(symphonia::core::errors::Error::ResetRequired) => return Err(DecodeError::Upstream("reset required".into())),
                Err(e) => return Err(DecodeError::Upstream(e.to_string())),
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(audio_buf) => {
                    let spec = *audio_buf.spec();
                    let frames = audio_buf.frames();
                    if frames == 0 {
                        continue;
                    }
                    // symphonia 要求缓冲容量 >= 整个 packet 的帧数，所以整包拷贝后
                    // 把没用完的留在 pending 里，避免块边界处丢样本（会听成咔哒声）。
                    let mut sbuf: SampleBuffer<f32> = SampleBuffer::new(frames as u64, spec);
                    sbuf.copy_interleaved_ref(audio_buf);
                    let mut samples: &[f32] = sbuf.samples();

                    // seek 之后：按包时间戳裁掉目标点之前的帧，做到逐样本对齐
                    if let Some(target) = self.seek_skip {
                        let ts = packet.ts();
                        if ts + frames as u64 <= target {
                            continue; // 整个包都在目标点之前，直接丢
                        }
                        if ts < target {
                            let skip = ((target - ts) as usize * ch).min(samples.len());
                            samples = &samples[skip..];
                        }
                        self.seek_skip = None;
                    }

                    let nframes = samples.len() / ch;
                    self.position_frames += nframes as u64;

                    let mut off = 0;
                    while written < max_frames && off < samples.len() {
                        let take = ((max_frames - written) * ch).min(samples.len() - off);
                        out[written * ch..written * ch + take].copy_from_slice(&samples[off..off + take]);
                        off += take;
                        written += take / ch;
                    }
                    if off < samples.len() {
                        self.pending.extend_from_slice(&samples[off..]);
                    }
                }
                // 损坏帧：跳过而不是终止，和 deadbeef 的 streamer 行为一致
                Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
                Err(e) => return Err(DecodeError::Upstream(e.to_string())),
            }
        }

        Ok(written)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), DecodeError> {
        let time = Time::from(seconds);
        self.reader
            .seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track_id) })
            .map_err(|e| DecodeError::Upstream(format!("seek: {e}")))?;
        self.decoder.reset();
        self.position_frames = 0;
        self.pending.clear();
        self.seek_anchor_sec = seconds;
        // symphonia 的 Accurate seek 落在"包含目标样本的那个包"的起点，通常比目标早
        // 一段（FLAC 是 1024 帧的整数倍）。这里记下目标样本号，由 read 精确裁剪。
        self.seek_skip = Some((seconds * self.sample_rate as f64).round() as u64);
        Ok(())
    }

    fn position(&self) -> f64 {
        self.seek_anchor_sec + self.position_frames as f64 / self.sample_rate as f64
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn duration(&self) -> Option<f64> {
        self.duration
    }
}

// ------------------------------------------------------------------ 区间播放

/// 把解码器限制在 `[start, end)` 区间内播放——CUE 分轨就是这么实现的。
///
/// 关键点：起点用解码器的 `seek` 到达（M3 已保证逐样本精确），终点靠帧数截断，
/// 不去依赖"总时长"这种可能不准的元数据。
pub struct RangeDecoder {
    inner: Box<dyn Decoder>,
    start: f64,
    /// 起点/终点的**样本号**（不是秒）。用样本号而不是秒来算长度，
    /// 相邻两轨的切点才是同一个整数：`[a,b) + [b,c) == [a,c)`，不会各舍入一次多/少一帧。
    start_frame: u64,
    end_frame: Option<u64>,
    sample_rate: u32,
    channels: usize,
    /// 已输出的帧数（相对区间起点）
    frames: u64,
    seeked: bool,
}

impl RangeDecoder {
    pub fn new(inner: Box<dyn Decoder>, start: f64, end: Option<f64>) -> Self {
        let fmt = inner.format();
        let sample_rate = fmt.samplerate.max(1) as u32;
        let channels = fmt.channels.max(1) as usize;
        let start = start.max(0.0);
        let start_frame = (start * sample_rate as f64).round() as u64;
        let end_frame = end.map(|e| (e * sample_rate as f64).round() as u64);
        Self { inner, start, start_frame, end_frame, sample_rate, channels, frames: 0, seeked: false }
    }

    fn total_frames(&self) -> Option<u64> {
        self.end_frame.map(|e| e.saturating_sub(self.start_frame))
    }
}

impl Decoder for RangeDecoder {
    fn format(&self) -> WaveFormat {
        self.inner.format()
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        if !self.seeked {
            if self.start > 0.0 {
                self.inner.seek(self.start)?;
            }
            self.seeked = true;
        }
        let ch = self.channels;

        let mut cap = out.len();
        if let Some(total) = self.total_frames() {
            let left = total.saturating_sub(self.frames);
            if left == 0 {
                return Ok(0);
            }
            cap = cap.min((left as usize).saturating_mul(ch));
        }
        let n = self.inner.read(&mut out[..cap])?;
        self.frames += n as u64; // inner.read 返回帧数
        Ok(n)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), DecodeError> {
        // 区间内的相对跳转
        let off = seconds.max(0.0);
        self.inner.seek(self.start + off)?;
        self.frames = (off * self.sample_rate as f64).round() as u64;
        self.seeked = true;
        Ok(())
    }

    fn position(&self) -> f64 {
        self.frames as f64 / self.sample_rate as f64
    }

    fn title(&self) -> String {
        self.inner.title()
    }

    /// 区间模式下总时长就是区间长度，比容器报的 `n_frames` 更可信。
    ///
    /// 只有起点没有终点时（CUE 最后一轨）退回"整文件时长 − 起点"。
    fn duration(&self) -> Option<f64> {
        match self.total_frames() {
            Some(n) => Some(n as f64 / self.sample_rate as f64),
            None => self.inner.duration().map(|d| (d - self.start).max(0.0)),
        }
    }
}
