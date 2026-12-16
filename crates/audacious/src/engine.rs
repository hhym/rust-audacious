//! 播放引擎：对应 libaudcore 的 playback 线程与 output 抽象。
//!
//! 引擎跑在独立线程里，独占 rodio 的 `OutputStream`/`Sink`；
//! UI 与 audtool 只通过 [`Shared`] 发命令、读状态快照。
//!
//! 没有可用音频设备时（服务器、CI、声卡被独占）自动进入「静音解码」模式：
//! 仍然按实时速度解码、驱动频谱与进度，只是不出声，相当于 Audacious 的空输出插件。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audcore::spectrum::SpectrumBuffer;
use audcore::{Config, Playlist};
use rodio::source::SeekError;
use rodio::{OutputStream, OutputStreamHandle, Sink, Source};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder as SymDecoder, DecoderOptions};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use serde::{Deserialize, Serialize};

use crate::effects::{EqSettings, EqSource, TapSource};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    Stopped,
    Playing,
    Paused,
    Error,
}

impl Default for Status {
    fn default() -> Self {
        Status::Stopped
    }
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Stopped => "停止",
            Status::Playing => "播放中",
            Status::Paused => "暂停",
            Status::Error => "出错",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Stopped => "stopped",
            Status::Playing => "playing",
            Status::Paused => "paused",
            Status::Error => "error",
        }
    }
}

/// 给 UI / audtool 的状态快照。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackState {
    pub status: Status,
    pub position: f64,
    pub length: f64,
    pub volume: f32,
    pub current: Option<usize>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub format: String,
    pub sample_rate: u32,
    pub message: String,
}

impl Default for PlaybackState {
    fn default() -> Self {
        PlaybackState {
            status: Status::Stopped,
            position: 0.0,
            length: 0.0,
            volume: 0.8,
            current: None,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            format: String::new(),
            sample_rate: 44100,
            message: "就绪".into(),
        }
    }
}

/// 发往引擎线程的命令。
#[derive(Clone, Debug)]
pub enum Cmd {
    PlayIndex(usize),
    Toggle,
    Play,
    Pause,
    Stop,
    Next,
    Prev,
    Seek(f64),
    SeekRelative(f64),
    SetVolume(f32),
    /// UI/audtool 改了列表后通知刷新标题信息
    Refresh,
    Shutdown,
}

/// 在线曲目重新取地址的回调：给条目，返回一个新的播放地址。
///
/// 播放前调用，用来把过期的 CDN 地址换掉；返回 `None` 表示沿用条目里原有的地址。
pub type MediaResolver = Arc<dyn Fn(&audcore::Entry) -> Option<String> + Send + Sync>;

/// 进程内共享状态，UI 和 IPC 服务共用。
#[derive(Clone)]
pub struct Shared {
    pub playlist: Arc<Mutex<Playlist>>,
    pub state: Arc<Mutex<PlaybackState>>,
    pub config: Arc<Mutex<Config>>,
    pub eq: Arc<EqSettings>,
    pub spectrum: Arc<Mutex<SpectrumBuffer>>,
    /// audtool `quit` 置位，UI/无界面模式据此退出。
    pub shutdown: Arc<AtomicBool>,
    /// 在线曲目重新解析（插件装好之后由 UI 注入）
    resolver: Arc<Mutex<Option<MediaResolver>>>,
    /// 上次退出时播到第几秒：启动恢复队列后交给 UI，等这首真正开播再 seek
    resume: Arc<Mutex<Option<(usize, f64)>>>,
    tx: Sender<Cmd>,
}

impl Shared {
    /// 启动引擎线程并返回共享句柄。
    pub fn spawn(config: Config) -> Shared {
        let playlist = Arc::new(Mutex::new(Playlist::new_with(
            config.repeat,
            config.shuffle,
        )));
        let state = Arc::new(Mutex::new(PlaybackState {
            volume: config.volume,
            ..Default::default()
        }));
        let eq = Arc::new(EqSettings::new(config.eq_gains.clone(), config.eq_enabled));
        let spectrum = Arc::new(Mutex::new(SpectrumBuffer::default()));

        let (tx, rx) = channel();
        let resolver: Arc<Mutex<Option<MediaResolver>>> = Arc::new(Mutex::new(None));
        let shared = Shared {
            playlist: playlist.clone(),
            state: state.clone(),
            config: Arc::new(Mutex::new(config)),
            eq: eq.clone(),
            spectrum: spectrum.clone(),
            shutdown: Arc::new(AtomicBool::new(false)),
            resolver: resolver.clone(),
            resume: Arc::new(Mutex::new(None)),
            tx,
        };

        cleanup_transcode_cache();
        if let Some(p) = ffmpeg_path() {
            log::info!("FFmpeg 解码插件已就绪：{}", p.display());
        } else {
            log::info!("FFmpeg 解码插件未启用（未找到 ffmpeg.exe）");
        }

        std::thread::Builder::new()
            .name("audacious-engine".into())
            .spawn(move || {
                let mut engine = Engine::new(rx, playlist, state, eq, spectrum, resolver);
                engine.run();
            })
            .expect("无法启动播放线程");

        shared
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn state(&self) -> PlaybackState {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// 记下「上次播到哪首的第几秒」，等恢复队列后由 UI 取走。
    pub fn set_resume(&self, index: usize, position: f64) {
        if let Ok(mut slot) = self.resume.lock() {
            *slot = Some((index, position));
        }
    }

    /// 取一次就清掉，避免每帧重复 seek。
    pub fn take_resume(&self) -> Option<(usize, f64)> {
        self.resume.lock().ok().and_then(|mut g| g.take())
    }

    /// UI 加载完插件后把「重新取地址」的能力交给引擎。
    pub fn set_resolver(&self, f: MediaResolver) {
        if let Ok(mut slot) = self.resolver.lock() {
            *slot = Some(f);
        }
    }

    pub fn playlist(&self) -> Playlist {
        self.playlist.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

/// 基于 symphonia 的自有解码源。
///
/// 不用 rodio 自带的 `Decoder`：它把输入包成 `byte_len()` 未知的适配器，
/// MP4/M4A（iTunes 试听、常见在线音源）因此在探测阶段就触发 SeekError 崩溃。
/// 这里直接把 `File` 交给 symphonia（它知道文件长度），并实现 `Source`。
struct SymSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn SymDecoder>,
    track_id: u32,
    spec: SignalSpec,
    buffer: Vec<i16>,
    index: usize,
    finished: bool,
    duration: Option<Duration>,
    /// CUE 分轨区间（绝对秒）。整文件播放为 None。
    range: Option<(f64, Option<f64>)>,
    /// 区间模式还剩多少样本可放；到 0 就结束，不靠解码器自己到不了尾
    remaining: Option<u64>,
}

impl SymSource {
    fn open(path: &Path) -> anyhow::Result<SymSource> {
        let file = std::fs::File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )?;
        let track = probed
            .format
            .default_track()
            .ok_or_else(|| anyhow::anyhow!("没有音频轨道"))?;
        let track_id = track.id;
        let params = track.codec_params.clone();
        let decoder = symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?;
        let duration = params
            .time_base
            .zip(params.n_frames)
            .map(|(base, frames)| base.calc_time(frames))
            .map(|t| Duration::from_secs_f64(t.seconds as f64 + t.frac));

        let fallback_rate = params.sample_rate.unwrap_or(44100);
        let fallback_channels = params
            .channels
            .unwrap_or(symphonia::core::audio::Channels::FRONT_LEFT
                | symphonia::core::audio::Channels::FRONT_RIGHT);

        let mut source = SymSource {
            format: probed.format,
            decoder,
            track_id,
            spec: SignalSpec::new(fallback_rate, fallback_channels),
            buffer: Vec::new(),
            index: 0,
            finished: false,
            duration,
            range: None,
            remaining: None,
        };
        source.fill();
        Ok(source)
    }

    /// CUE 分轨：先跳到起点，再用样本计数卡住终点。
    ///
    /// 为什么用样本计数而不是"到点就停"：`symphonia` 的 seek 落在包边界上，
    /// 按时间判断会在切点附近多放几十毫秒。样本数 = (end-start) * 采样率 * 声道，
    /// 和 `ddb` 的 `RangeDecoder` 用同一套整数口径。
    fn open_range(path: &Path, start: f64, end: Option<f64>) -> anyhow::Result<SymSource> {
        let mut src = Self::open(path)?;
        let rate = <Self as Source>::sample_rate(&src) as f64;
        let ch = <Self as Source>::channels(&src) as f64;
        let start = start.max(0.0);
        if start > 0.0 {
            <Self as Source>::try_seek(&mut src, Duration::from_secs_f64(start))
                .map_err(|e| anyhow::anyhow!("区间起点跳转失败：{e}"))?;
        }
        src.range = Some((start, end));
        src.remaining = end.map(|e| (((e - start).max(0.0)) * rate * ch).round() as u64);
        src.duration = match end {
            Some(e) => Some(Duration::from_secs_f64((e - start).max(0.0))),
            None => src.duration.map(|d| d.saturating_sub(Duration::from_secs_f64(start))),
        };
        Ok(src)
    }

    /// 解一个包填进缓冲区；返回 false 表示已到结尾。
    fn fill(&mut self) -> bool {
        if self.finished {
            return false;
        }
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(_) => {
                    self.finished = true;
                    return false;
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    self.spec = *decoded.spec();
                    let capacity = decoded.capacity() as u64;
                    let mut samples = SampleBuffer::<i16>::new(capacity, self.spec);
                    samples.copy_interleaved_ref(decoded);
                    self.buffer.clear();
                    self.buffer.extend_from_slice(samples.samples());
                    self.index = 0;
                    return true;
                }
                Err(_) => continue,
            }
        }
    }
}

impl Iterator for SymSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        if matches!(self.remaining, Some(0)) {
            return None;
        }
        loop {
            if self.index < self.buffer.len() {
                let sample = self.buffer[self.index];
                self.index += 1;
                if let Some(r) = self.remaining.as_mut() {
                    *r -= 1;
                }
                return Some(sample);
            }
            if !self.fill() {
                return None;
            }
        }
    }
}

impl Source for SymSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.spec.channels.count() as u16
    }

    fn sample_rate(&self) -> u32 {
        self.spec.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        // 区间模式下 `pos` 是"这一轨里的第几秒"，解码器要的是文件里的绝对秒。
        let (abs, rel) = match self.range {
            Some((start, end)) => {
                let rel = pos.as_secs_f64().max(0.0);
                let abs = start + rel;
                if let Some(e) = end {
                    if abs > e + 1e-6 {
                        return Err(SeekError::NotSupported { underlying_source: "SymSource::range" });
                    }
                }
                (abs, rel)
            }
            None => (pos.as_secs_f64(), pos.as_secs_f64()),
        };
        let seeked = self
            .format
            .seek(
                symphonia::core::formats::SeekMode::Accurate,
                SeekTo::Time {
                    time: abs.into(),
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| SeekError::Other(Box::new(e)))?;
        let _ = seeked;
        self.finished = false;
        self.buffer.clear();
        self.index = 0;
        if let Some(end) = self.range.and_then(|(_, e)| e) {
            let rate = <Self as Source>::sample_rate(self) as f64;
            let ch = <Self as Source>::channels(self) as f64;
            self.remaining = Some((((end - abs).max(0.0)) * rate * ch).round() as u64);
        } else if self.range.is_some() {
            self.remaining = None;
        }
        let _ = rel;
        self.fill();
        Ok(())
    }
}

/// 无设备时的静音解码器，按实时速度喂频谱。
/// 静音解码（没有音频设备时的兜底）用的统一取样本接口。
///
/// 两种来源：symphonia/ffmpeg 的 `SymSource`，以及 `DDB_ENGINE=1` 时的 ddb 源。
/// 抽这一层是因为 `NullPlayer` 的循环只需要"下一个样本 / 采样率 / 声道 / 时长 / 跳转"，
/// 而这几个能力两边的类型名不一样（ddb 的跳转叫 `seek_to`、rodio 的 `try_seek` 返回 SeekError）。
trait NullDecode: Send {
    fn next_sample(&mut self) -> Option<i16>;
    fn sample_rate_hz(&self) -> u32;
    fn channel_count(&self) -> u16;
    fn total_secs(&self) -> Option<f64>;
    fn jump_to(&mut self, secs: f64) -> bool;
}

impl NullDecode for SymSource {
    fn next_sample(&mut self) -> Option<i16> {
        self.next()
    }
    fn sample_rate_hz(&self) -> u32 {
        <Self as Source>::sample_rate(self)
    }
    fn channel_count(&self) -> u16 {
        <Self as Source>::channels(self)
    }
    fn total_secs(&self) -> Option<f64> {
        <Self as Source>::total_duration(self).map(|d| d.as_secs_f64())
    }
    fn jump_to(&mut self, secs: f64) -> bool {
        <Self as Source>::try_seek(self, Duration::from_secs_f64(secs)).is_ok()
    }
}

impl NullDecode for auddb::DdbSource {
    fn next_sample(&mut self) -> Option<i16> {
        self.next()
    }
    fn sample_rate_hz(&self) -> u32 {
        <Self as Source>::sample_rate(self)
    }
    fn channel_count(&self) -> u16 {
        <Self as Source>::channels(self)
    }
    fn total_secs(&self) -> Option<f64> {
        <Self as Source>::total_duration(self).map(|d| d.as_secs_f64())
    }
    fn jump_to(&mut self, secs: f64) -> bool {
        self.seek_to(secs).is_ok()
    }
}

struct NullPlayer {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    seek: Arc<Mutex<Option<f64>>>,
    frames: Arc<AtomicU64>,
    done: Arc<AtomicBool>,
    rate: u32,
    length: f64,
    /// 这条静音解码用的是 ddb 内核（`DDB_ENGINE=1` 且确实打开成功）
    used_ddb: bool,
    handle: Option<JoinHandle<()>>,
}

impl NullPlayer {
    fn start(
        path: PathBuf,
        range: Option<(f64, Option<f64>)>,
        spectrum: Arc<Mutex<SpectrumBuffer>>,
    ) -> anyhow::Result<NullPlayer> {
        // 没有音频输出设备时也要走同一套解码选择：DDB_ENGINE=1 就是 ddb，否则 symphonia/ffmpeg。
        // 否则"无设备环境"和"有设备环境"会解出不同的东西，验证与真机行为对不上。
        let mut used_ddb = false;
        let opened = |path: &Path| match range {
            Some((start, end)) => auddb::DdbSource::open_range(path, start, end),
            None => auddb::DdbSource::open(path),
        };
        let mut decoder: Box<dyn NullDecode> =
            if std::env::var_os("DDB_ENGINE").is_some() && !needs_ffmpeg(&path) {
            match opened(&path) {
                Ok(src) => {
                    used_ddb = true;
                    log::info!("静音解码使用 ddb 内核：{}", path.display());
                    Box::new(src)
                }
                Err(err) => {
                    log::warn!("ddb 打不开 {}（{err}），静音解码回退 symphonia/ffmpeg", path.display());
                    let src = match range {
                        Some((start, end)) => open_range_with_fallback(&path, start, end)?.0,
                        None => open_with_fallback(&path)?.0,
                    };
                    Box::new(src)
                }
            }
        } else {
            let src = match range {
                Some((start, end)) => open_range_with_fallback(&path, start, end)?.0,
                None => open_with_fallback(&path)?.0,
            };
            Box::new(src)
        };
        let rate = decoder.sample_rate_hz().max(1);
        let channels = decoder.channel_count().max(1) as usize;
        let length = decoder.total_secs().unwrap_or(0.0);

        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let seek = Arc::new(Mutex::new(None::<f64>));
        let frames = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));

        let (s_stop, s_paused, s_seek, s_frames, s_done) = (
            stop.clone(),
            paused.clone(),
            seek.clone(),
            frames.clone(),
            done.clone(),
        );
        let block = 1024usize;
        let block_secs = block as f64 / rate as f64;

        let handle = std::thread::Builder::new()
            .name("audacious-null-output".into())
            .spawn(move || {
                let mut accumulator = 0.0f32;
                let mut in_channel = 0usize;
                let mut deadline = Instant::now() + Duration::from_secs_f64(block_secs);

                loop {
                    if s_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(target) = s_seek.lock().ok().and_then(|mut g| g.take()) {
                        if decoder.jump_to(target) {
                            s_frames.store((target * rate as f64) as u64, Ordering::Relaxed);
                            deadline = Instant::now() + Duration::from_secs_f64(block_secs);
                        }
                    }
                    if s_paused.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(20));
                        deadline = Instant::now() + Duration::from_secs_f64(block_secs);
                        continue;
                    }

                    let mut produced = 0usize;
                    for _ in 0..block * channels {
                        match decoder.next_sample() {
                            Some(sample) => {
                                accumulator += sample as f32 / 32768.0;
                                in_channel += 1;
                                if in_channel == channels {
                                    if let Ok(mut buf) = spectrum.lock() {
                                        buf.push(accumulator / channels as f32);
                                    }
                                    accumulator = 0.0;
                                    in_channel = 0;
                                }
                                produced += 1;
                            }
                            None => {
                                s_done.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                    let _ = produced;
                    s_frames.fetch_add(block as u64, Ordering::Relaxed);

                    let now = Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    }
                    deadline += Duration::from_secs_f64(block_secs);
                    if deadline < Instant::now() {
                        deadline = Instant::now() + Duration::from_secs_f64(block_secs);
                    }
                }
            })?;

        Ok(NullPlayer {
            stop,
            paused,
            seek,
            frames,
            done,
            rate,
            length,
            used_ddb,
            handle: Some(handle),
        })
    }

    fn position(&self) -> f64 {
        self.frames.load(Ordering::Relaxed) as f64 / self.rate as f64
    }

    fn finished(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    fn seek(&self, pos: f64) {
        if let Ok(mut slot) = self.seek.lock() {
            *slot = Some(pos);
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct Engine {
    rx: Receiver<Cmd>,
    resolver: Arc<Mutex<Option<MediaResolver>>>,
    playlist: Arc<Mutex<Playlist>>,
    state: Arc<Mutex<PlaybackState>>,
    eq: Arc<EqSettings>,
    spectrum: Arc<Mutex<SpectrumBuffer>>,
    volume: f32,
    output: Option<(OutputStream, OutputStreamHandle)>,
    /// 设备创建失败后不再重复尝试
    device_failed: bool,
    sink: Option<Sink>,
    null: Option<NullPlayer>,
    /// 当前放的是电台流：没有时长、不能 seek
    stream_playing: bool,
    /// 走 ddb 解码时记下当前本地文件：rodio 的 try_seek 在 DdbSource 上返回 NotSupported，
    /// seek 只能重开一个带 offset 的 Source（见 `seek`）。
    ddb_path: Option<PathBuf>,
    /// 走 ddb 时的 CUE 区间；seek 重开必须带上，否则跳转后会变成整文件从头放
    ddb_range: Option<(f64, Option<f64>)>,
    /// ddb 源 seek 后丢旧 sink 重开，新 sink 的 get_pos 从 0 起算，
    /// 记下重开时的轨内起点，位置显示与“是否播完”都靠它补回来。
    ddb_pos_base: f64,
    /// 当前 sink 里排队的段（播放列表索引, 段长秒, 该段播完标记）。
    /// 只有"同文件连续区间"才会多于一段。
    chain: Vec<(usize, f64, Arc<AtomicBool>)>,
    /// 当前正在放的是链上第几段；换段（或跳转后）会更新
    chain_cursor: Option<usize>,
    /// 已经尝试过衔接的段号，避免每 50ms 重试一次
    prefetch_tried: Option<usize>,
    /// 上一次读到的 sink 位置。用来识别"换了源"：rodio 的位置是**当前源**内的位置，
    /// 队列里换到下一段时会跳回 0，这就是换段的信号。
    last_raw: f64,
    /// 上一次"自动进阶"的时间，用来识别「刚开播就结束」的连环重来
    last_advance: std::time::Instant,
    quick_advances: u32,
    /// 电台断流检测：位置多久没动就重连
    stream_mark: f64,
    stream_mark_at: std::time::Instant,
    /// 断流重连的等待时长，连不上就翻倍，最长 60 秒
    stream_wait_secs: u64,
    /// 输出停滞检测：上一次读到的 sink 位置（`-1.0` 表示刚起播还没读数）
    stall_raw: f64,
    /// 位置最后一次有变化的时间
    stall_mark_at: std::time::Instant,
    /// 连着多少轨「设备开着但没人取样本」；到 3 条就不再每轨白等
    stall_tracks: u32,
    /// 下一轨直接用静音解码（本条输出已经证实不推进）
    force_silent: bool,
    /// 下一次起播要落到的位置（停滞后接着放，不从头开始）
    pending_seek: Option<f64>,
}

/// 输出多久不推进就算「设备开着但没人取样本」
const STALL_LIMIT: Duration = Duration::from_secs(3);

/// sink 位置在一段时间里没动过，就认定这条输出其实没有出声。
///
/// 有两种表现：一种是一装东西就空（ALSA 的 null 设备），tick 里靠 `empty()` 认；
/// 另一种更隐蔽——sink 不空、位置一动不动（远程会话拿不到音频端点、默认输出被别家
/// 独占），`empty()` 永远是 false，界面就一直停在 0 秒。这里按位置是否变化来认。
fn stall_should_fallback(raw: f64, last: f64, elapsed: Duration, limit: Duration) -> bool {
    (raw - last).abs() <= 0.001 && elapsed > limit
}

/// 这台机器到底有没有真的声卡。
///
/// 容器 / 云主机里常有「假」默认设备：`OutputStream::try_default()` 返回成功，
/// 但没人取样本，sink 装进去就空，位置一直 0。于是引擎一路「起播→判空→起播」空转，
/// repeat=All 下更是无限循环。Linux 上直接看 `/proc/asound/cards` 最省事。
static SILENT_WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn system_has_audio_device() -> bool {
    if cfg!(not(target_os = "linux")) {
        return true;
    }
    if std::env::var("AUDACIOUS_NO_AUDIO").map(|v| v != "0").unwrap_or(false) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string("/proc/asound/cards") else {
        return false;
    };
    // 没有声卡时内容是 "--- no soundcards ---"
    text.lines()
        .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with("---"))
}

impl Engine {
    fn new(
        rx: Receiver<Cmd>,
        playlist: Arc<Mutex<Playlist>>,
        state: Arc<Mutex<PlaybackState>>,
        eq: Arc<EqSettings>,
        spectrum: Arc<Mutex<SpectrumBuffer>>,
        resolver: Arc<Mutex<Option<MediaResolver>>>,
    ) -> Self {
        let volume = state.lock().map(|s| s.volume).unwrap_or(0.8);
        Engine {
            rx,
            resolver,
            playlist,
            state,
            eq,
            spectrum,
            volume,
            output: None,
            device_failed: !system_has_audio_device(),
            stream_playing: false,
            stream_mark: 0.0,
            stream_mark_at: std::time::Instant::now(),
            stream_wait_secs: 12,
            ddb_path: None,
            ddb_range: None,
            ddb_pos_base: 0.0,
            chain: Vec::new(),
            chain_cursor: None,
            prefetch_tried: None,
            last_raw: 0.0,
            last_advance: std::time::Instant::now(),
            quick_advances: 0,
            sink: None,
            null: None,
            stall_raw: -1.0,
            stall_mark_at: std::time::Instant::now(),
            stall_tracks: 0,
            force_silent: false,
            pending_seek: None,
        }
    }

    fn run(&mut self) {
        loop {
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Cmd::Shutdown) => break,
                Ok(cmd) => {
                    self.handle(cmd);
                    self.tick();
                }
                Err(RecvTimeoutError::Timeout) => self.tick(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(sink) = &self.sink {
            sink.stop();
        }
        if let Some(null) = self.null.as_mut() {
            null.stop();
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::PlayIndex(i) => self.start(i),
            Cmd::Toggle => match self.status() {
                Status::Playing => self.pause(),
                Status::Paused => self.resume(),
                _ => self.play_selected(),
            },
            Cmd::Play => match self.status() {
                Status::Paused => self.resume(),
                Status::Playing => {}
                _ => self.play_selected(),
            },
            Cmd::Pause => self.pause(),
            Cmd::Stop => self.stop(),
            Cmd::Next => self.step(true),
            Cmd::Prev => self.step(false),
            Cmd::Seek(pos) => self.seek(pos),
            Cmd::SeekRelative(delta) => {
                let pos = self.state.lock().map(|s| s.position).unwrap_or(0.0);
                self.seek(pos + delta);
            }
            Cmd::SetVolume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                if let Some(sink) = &self.sink {
                    sink.set_volume(self.volume);
                }
                if let Ok(mut st) = self.state.lock() {
                    st.volume = self.volume;
                }
            }
            Cmd::Refresh => self.refresh_titles(),
            Cmd::Shutdown => {}
        }
    }

    fn status(&self) -> Status {
        self.state.lock().map(|s| s.status).unwrap_or(Status::Stopped)
    }

    fn play_selected(&mut self) {
        let index = {
            let pl = match self.playlist.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            pl.playing
                .or(pl.selected)
                .or(if pl.is_empty() { None } else { Some(0) })
        };
        if let Some(i) = index {
            self.start(i);
        }
    }

    fn pause(&mut self) {
        if let Some(sink) = &self.sink {
            sink.pause();
        }
        if let Some(null) = &self.null {
            null.pause();
        }
        if let Ok(mut st) = self.state.lock() {
            if st.status == Status::Playing {
                st.status = Status::Paused;
            }
        }
    }

    fn resume(&mut self) {
        if let Some(sink) = &self.sink {
            sink.play();
            if let Ok(mut st) = self.state.lock() {
                st.status = Status::Playing;
            }
        } else if let Some(null) = &self.null {
            null.resume();
            if let Ok(mut st) = self.state.lock() {
                st.status = Status::Playing;
            }
        } else {
            self.play_selected();
        }
    }

    fn stop(&mut self) {
        if let Some(sink) = &self.sink {
            sink.stop();
        }
        if let Some(null) = self.null.as_mut() {
            null.stop();
        }
        self.sink = None;
        self.null = None;
        self.ddb_path = None;
        self.ddb_pos_base = 0.0;
        if let Ok(mut buf) = self.spectrum.lock() {
            buf.clear();
        }
        if let Ok(mut pl) = self.playlist.lock() {
            pl.playing = None;
        }
        if let Ok(mut st) = self.state.lock() {
            st.status = Status::Stopped;
            st.position = 0.0;
            st.current = None;
            st.message = "已停止".into();
        }
    }

    fn step(&mut self, forward: bool) {
        let next = {
            let mut pl = match self.playlist.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            // 未播放时按方向从光标处起播
            if pl.playing.is_none() {
                pl.playing = pl.selected;
            }
            pl.advance(forward)
        };
        match next {
            Some(i) => self.start(i),
            None => self.stop_at_end(),
        }
    }

    fn stop_at_end(&mut self) {
        if let Some(sink) = &self.sink {
            sink.stop();
        }
        if let Some(null) = self.null.as_mut() {
            null.stop();
        }
        self.sink = None;
        self.null = None;
        self.ddb_path = None;
        self.ddb_pos_base = 0.0;
        self.stream_playing = false;
        self.chain.clear();
        self.chain_cursor = None;
        self.prefetch_tried = None;
        if let Ok(mut st) = self.state.lock() {
            st.status = Status::Stopped;
            st.position = st.length;
            st.message = "播放结束".into();
        }
    }

    fn seek(&mut self, pos: f64) {
        // 电台流没有时间轴，忽略跳转请求
        if self.stream_playing {
            return;
        }
        let length = self.state.lock().map(|s| s.length).unwrap_or(0.0);
        // 别把跳转点放到曲尾整点：区间源在终点前就 EOF，落点正好压线会让
        // "源播完但位置没到长度"的判定卡住；留 50ms 余量。
        let hi = if length > 0.0 { (length - 0.05).max(0.0) } else { pos.max(0.0) };
        let target = pos.clamp(0.0, hi);
        if let Some(path) = self.ddb_path.clone() {
            // ddb 源不实现 try_seek：丢掉旧 sink，按新位置重开一个。
            if let Some(old) = self.sink.take() {
                old.stop();
            }
            let range = self.ddb_range;
            match self.try_device_start_at(&path, Some(target), range) {
                Ok((sink, info)) => {
                    // 重开后的源已经在段内 `target` 处，但 sink 的原始位置又从 0 起算，
                    // 所以跳转点要当基准加回去（整文件/区间两种都要）。
                    self.ddb_pos_base = target;
                    self.sink = Some(sink);
                    let seg_len = if info.length > 0.0 { info.length } else { target };
                    // 跳转后这个 sink 里又只剩当前这一段；尾巴若还是同一文件的连续下一轨，
                    // tick 里的 prefetch 会把它接回同一条链。
                    let cur = self.playlist.lock().ok().and_then(|p| p.playing);
                    match cur {
                        Some(idx) => {
                            self.chain = vec![(idx, seg_len, info.done)];
                            self.chain_cursor = Some(0);
                        }
                        None => {
                            self.chain.clear();
                            self.chain_cursor = None;
                        }
                    }
                    self.prefetch_tried = None;
                    self.last_raw = 0.0;
                    log::info!(
                        "seek 到 {target:.3}s（range={range:?}，重开后 seg_len={seg_len:.3}）"
                    );
                    if let Ok(mut st) = self.state.lock() {
                        st.position = target;
                        st.length = seg_len;
                    }
                }
                Err(err) => log::warn!("ddb seek 失败：{err}"),
            }
            return;
        }
        if self.sink.is_some() {
            // 非 ddb（symphonia / ffmpeg 兜底）这条路上 `Sink::try_seek` 能跳，但跳完
            // `get_pos()` 的基准就乱了（UI 会从跳转点继续往下淌原进度），所以跟 ddb
            // 一样重开一个 sink：新源直接在段内 `target` 处起播，位置从 0 数。
            let cur = self
                .playlist
                .lock()
                .ok()
                .and_then(|p| p.playing.or(p.selected));
            if let Some(idx) = cur {
                let entry = self.playlist.lock().ok().and_then(|p| p.get(idx).cloned());
                if let Some(entry) = entry {
                    if let Ok(media_path) = local_media_path(&entry.path) {
                        let range = entry.range.map(|r| (r.start, r.end));
                        if let Some(old) = self.sink.take() {
                            old.stop();
                        }
                        match self.try_device_start_at(&media_path, Some(target), range) {
                            Ok((sink, info)) => {
                                self.sink = Some(sink);
                                self.ddb_pos_base = target;
                                self.chain = vec![(idx, info.length, info.done)];
                                self.chain_cursor = Some(0);
                                self.prefetch_tried = None;
                                self.last_raw = 0.0;
                                if let Ok(mut st) = self.state.lock() {
                                    st.position = target;
                                    st.length = info.length;
                                }
                                log::info!(
                                    "seek 到 {target:.3}s（重开 sink，段长 {:.3}s）",
                                    info.length
                                );
                            }
                            Err(err) => {
                                log::warn!("seek 重开 sink 失败（{err}），回到本轨开头");
                                self.start(idx);
                            }
                        }
                        return;
                    }
                }
            }
            // 队列里找不到当前条目（极少见）时才退回旧 sink 的 try_seek
            if let Some(sink) = &self.sink {
                let raw_before = sink.get_pos().as_secs_f64();
                if sink.try_seek(Duration::from_secs_f64(target)).is_ok() {
                    self.ddb_pos_base = (target - raw_before).max(0.0);
                    self.last_raw = raw_before;
                    if let Ok(mut st) = self.state.lock() {
                        st.position = target;
                    }
                }
            }
        } else if let Some(null) = &self.null {
            null.seek(target);
            if let Ok(mut st) = self.state.lock() {
                st.position = target;
            }
        }
    }

    /// 播放前刷新在线曲目的地址；拿不到就返回 `None`，沿用原地址。
    fn fresh_online_url(&self, entry: &audcore::Entry) -> Option<String> {
        if !is_online_entry(entry) {
            return None;
        }
        let f = self.resolver.lock().ok().and_then(|g| g.clone())?;
        match f(entry) {
            Some(url) if !url.is_empty() => {
                log::info!("在线曲目重新解析成功：{}", entry.display_title());
                Some(url)
            }
            _ => {
                log::warn!(
                    "在线曲目重新解析失败，沿用原地址：{}",
                    entry.display_title()
                );
                None
            }
        }
    }

    fn start(&mut self, index: usize) {
        let entry = {
            let pl = match self.playlist.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            pl.get(index).cloned()
        };
        let Some(entry) = entry else { return };

        // 电台是无限长的流，走「边下边放」，不能整首下载到缓存
        if entry.plugin.as_deref() == Some(crate::stream::RADIO_PLUGIN) {
            self.start_stream(index, &entry);
            return;
        }
        self.stream_playing = false;

        // 在线曲目：先用插件换一个新地址（CDN 地址几个小时就过期），
        // 换不到就沿用条目里存的旧地址，至少还有机会播。
        let mut target = entry.path.clone();
        if is_online_entry(&entry) {
            if let Some(url) = self.fresh_online_url(&entry) {
                target = PathBuf::from(url);
            }
        }

        // 在线音源：先落到本地缓存，再走正常的解码路径
        let media_path = match local_media_path(&target) {
            Ok(path) => path,
            Err(err) => {
                self.fail(&entry.title, &format!("无法获取在线音源：{err}"));
                return;
            }
        };

        if let Some(old) = self.sink.take() {
            old.stop();
        }
        if let Some(old) = self.null.as_mut() {
            old.stop();
        }
        self.null = None;
        self.ddb_path = None;
        self.ddb_pos_base = 0.0;
        if let Ok(mut buf) = self.spectrum.lock() {
            buf.clear();
        }
        if let Ok(mut pl) = self.playlist.lock() {
            pl.mark_playing(index);
        }

        let sample_rate;
        let length;
        let format;
        let message;
        let mut seg_done: Option<Arc<AtomicBool>> = None;

        let range = entry.range.map(|r| (r.start, r.end));
        // 输出停滞后接着放：这一轨直接走静音解码，并落到卡住的那个位置
        let seek_at = self.pending_seek.take();
        let want_silent = std::mem::replace(&mut self.force_silent, false);
        let device_try = if want_silent {
            Err(anyhow::anyhow!("上一轨的音频输出没有推进"))
        } else {
            self.try_device_start_at(&media_path, seek_at, range)
        };
        match device_try {
            Ok((sink, info)) => {
                self.sink = Some(sink);
                sample_rate = info.sample_rate;
                length = tagged_length(&entry, info.length);
                format = info.format;
                seg_done = Some(info.done);
                // 带偏移起播时 sink 的 get_pos 又从 0 起算，位置显示要补回偏移
                self.ddb_pos_base = seek_at.unwrap_or(0.0);
                message = format!("正在播放 {}", entry.display_title());
                log::info!("play #{} {}", index, entry.path.display());
            }
            Err(err) => {
                // 设备失败 → 静音解码兜底
                if !SILENT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!("音频输出不可用（{err}），改用静音解码（同类提示只报一次）");
                }
                match NullPlayer::start(media_path.clone(), range, self.spectrum.clone()) {
                    Ok(player) => {
                        if let Some(pos) = seek_at.filter(|p| *p > 0.0) {
                            player.seek(pos);
                        }
                        sample_rate = player.rate;
                        length = tagged_length(&entry, player.length);
                        format = if player.used_ddb {
                            format!("{} · ddb", path_format(&media_path))
                        } else {
                            path_format(&media_path)
                        };
                        message = if player.used_ddb {
                            format!("静音解码（ddb 内核）：{}", entry.display_title())
                        } else {
                            format!("静音解码（无音频设备）：{}", entry.display_title())
                        };
                        self.null = Some(player);
                    }
                    Err(err) => {
                        self.fail(&entry.title, &format!("无法解码：{err}"));
                        return;
                    }
                }
            }
        }

        // 新起播：这个 sink 里目前只有这一段
        self.chain = vec![(
            index,
            length,
            seg_done.unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        )];
        self.chain_cursor = Some(0);
        self.prefetch_tried = None;
        self.last_raw = 0.0;
        self.stall_raw = -1.0;
        self.stall_mark_at = std::time::Instant::now();

        if let Ok(mut st) = self.state.lock() {
            st.status = Status::Playing;
            st.current = Some(index);
            st.position = seek_at.unwrap_or(0.0);
            st.length = length;
            st.title = entry.display_title();
            st.artist = entry.display_artist();
            st.album = entry.display_album();
            st.format = format;
            st.sample_rate = sample_rate;
            st.message = message;
        }
    }

    /// 电台直播流：拉流解码后直接接到输出设备，边下边放。
    fn start_stream(&mut self, index: usize, entry: &audcore::Entry) {
        self.start_stream_inner(index, entry, false);
    }

    /// `retry = true` 时是断流重连：开不起来就保持「重连中」，等下一轮退避再试，
    /// 不把播放状态打成 error（服务端歇十几秒很常见，不该让用户手动点一下）。
    fn start_stream_inner(&mut self, index: usize, entry: &audcore::Entry, retry: bool) {
        if let Some(old) = self.sink.take() {
            old.stop();
        }
        if let Some(old) = self.null.as_mut() {
            old.stop();
        }
        self.null = None;
        self.ddb_path = None;
        self.ddb_pos_base = 0.0;
        if let Ok(mut buf) = self.spectrum.lock() {
            buf.clear();
        }
        if let Ok(mut pl) = self.playlist.lock() {
            pl.mark_playing(index);
        }

        let url = entry.path.to_string_lossy().to_string();
        match self.try_stream_start(&url) {
            Ok((sink, sample_rate)) => {
                self.sink = Some(sink);
                self.stream_playing = true;
                log::info!("电台开播 #{} {}", index, entry.display_title());
                if let Ok(mut st) = self.state.lock() {
                    st.status = Status::Playing;
                    st.current = Some(index);
                    st.position = 0.0;
                    st.length = 0.0;
                    st.title = entry.display_title();
                    st.artist = entry.display_artist();
                    st.album = entry.display_album();
                    st.format = "电台流".to_string();
                    st.sample_rate = sample_rate;
                    st.message = format!("正在收听 {}", entry.display_title());
                }
            }
            Err(err) => {
                if retry {
                    log::warn!("电台重连失败：{err}");
                    self.stream_playing = true;
                    self.stream_mark = 0.0;
                    self.stream_mark_at = std::time::Instant::now();
                    if let Ok(mut st) = self.state.lock() {
                        st.status = Status::Playing;
                        st.message = "电台断流，正在重连…".into();
                    }
                } else {
                    self.fail(&entry.title, &format!("电台打不开：{err}"));
                }
            }
        }
    }

    /// 断流重连：还是同一台，重开一次流。
    fn reconnect_stream(&mut self) {
        let index = self.state.lock().ok().and_then(|s| s.current);
        let Some(index) = index else { return };
        let entry = self
            .playlist
            .lock()
            .ok()
            .and_then(|pl| pl.get(index).cloned());
        let Some(entry) = entry else { return };
        self.stream_mark = 0.0;
        self.stream_mark_at = std::time::Instant::now();
        self.stream_wait_secs = (self.stream_wait_secs * 2).min(60);
        self.start_stream_inner(index, &entry, true);
    }

    fn try_stream_start(&mut self, url: &str) -> anyhow::Result<(Sink, u32)> {
        if self.output.is_none() && !self.device_failed {
            match OutputStream::try_default() {
                Ok((stream, handle)) => self.output = Some((stream, handle)),
                Err(err) => {
                    self.device_failed = true;
                    return Err(err.into());
                }
            }
        }
        let Some((_, handle)) = &self.output else {
            anyhow::bail!("没有音频输出设备");
        };

        let source = crate::stream::open(url)?;
        let sample_rate = source.sample_rate();
        let eq_source = EqSource::new(source, self.eq.clone());
        let tapped = TapSource::new(eq_source, self.spectrum.clone());

        let sink = Sink::try_new(handle)?;
        sink.append(tapped);
        sink.set_volume(self.volume);
        sink.play();
        Ok((sink, sample_rate))
    }

    /// 按当前开关选一条解码路径，返回统一包装的解码源。
    ///
    /// 之所以要这一层：`try_device_start_at`（新建 sink）与 `prefetch_next`（往现有 sink 里追）
    /// 必须用完全相同的规则选解码器，否则"第一轨走 ddb、第二轨走 symphonia"这种错配会
    /// 在衔接处炸出采样率/声道不一致。
    fn build_source(
        &self,
        path: &Path,
        range: Option<(f64, Option<f64>)>,
        seek: Option<f64>,
    ) -> anyhow::Result<BuiltSource> {
        // aa/wv 这类格式 vendored 的 ddb 内核（纯 symphonia）解不了，硬试只会白跑一趟
        // 再回退出转码；直接判给 ffmpeg 兜底。
        if std::env::var_os("DDB_ENGINE").is_some() && !needs_ffmpeg(path) {
            let opened = match range {
                Some((start, end)) => auddb::DdbSource::open_range(path, start, end),
                None => auddb::DdbSource::open(path),
            };
            match opened {
                Ok(mut src) => {
                    if let Some(secs) = seek {
                        src.seek_to(secs)?;
                    }
                    DDB_OK.fetch_add(1, Ordering::Relaxed);
                    return Ok(BuiltSource { src: AnySource::Ddb(src), ddb: true, ffmpeg: false });
                }
                Err(err) => {
                    DDB_FALLBACK.fetch_add(1, Ordering::Relaxed);
                    log::warn!("ddb 打不开 {}（{err}），回退 symphonia/ffmpeg", path.display());
                }
            }
        }
        let (src, _wav, used_ffmpeg) = match range {
            Some((start, end)) => match open_range_with_fallback(path, start, end) {
                Ok(parts) => parts,
                Err(err) => {
                    // 连转码后裁区间都失败：宁可整文件放，也不要整轨消失
                    log::warn!("区间解码失败（{err}），改为整文件播放：{}", path.display());
                    open_with_fallback(path)?
                }
            },
            None => open_with_fallback(path)?,
        };
        let mut src = AnySource::Sym(src);
        if let Some(secs) = seek {
            // symphonia：`seek` 是曲目内秒，`SymSource::try_seek` 自己会加上 range.start
            // 换成文件里的绝对时间，所以这里直接往下传。
            if let Err(err) = Source::try_seek(&mut src, Duration::from_secs_f64(secs)) {
                log::warn!("兜底源 seek 到 {secs:.3}s 失败：{err}");
            }
        }
        Ok(BuiltSource { src, ddb: false, ffmpeg: used_ffmpeg })
    }

    /// 同一文件、区间首尾相接时，把下一段提前追到**同一个** sink 上。
    ///
    /// 换轨时"停旧 sink → 建新 sink → 等第一个缓冲填满"这段空档，就是 CUE 专辑里
    /// 每轨之间能听见的那一下；`Sink::append` 是同一混音源内的顺序排队，队列切换是采样连续的。
    /// 只在"上一轨终点 == 下一轨起点（容差 0.02s）且同一文件"时才这么做——别的场景
    /// （乱序、随机、跨文件）保持原来的每轨一个 sink，不给已验证的路径添风险。
    fn prefetch_next(&mut self, seg: usize, in_seg: f64, seg_len: f64) {
        if self.prefetch_tried == Some(seg) {
            return;
        }
        // 已经有下一段排着了，或者还没接近本段尾巴
        if seg + 1 != self.chain.len() || seg_len <= 0.0 || in_seg + 0.45 < seg_len {
            return;
        }
        let Some(cur_idx) = self.chain.get(seg).map(|c| c.0) else { return };
        let (path, cur_end, next_idx, next_path, next_range) = {
            let pl = match self.playlist.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            let Some(cur) = pl.entries.get(cur_idx) else { return };
            let Some(nxt) = pl.entries.get(cur_idx + 1) else { return };
            let Some(cur_range) = cur.range else { return };
            let Some(cur_end) = cur_range.end else { return };
            (cur.path.clone(), cur_end, cur_idx + 1, nxt.path.clone(), nxt.range.map(|r| (r.start, r.end)))
        };
        self.prefetch_tried = Some(seg);
        let Some((next_start, next_end)) = next_range else { return };
        if next_path != path || (cur_end - next_start).abs() > 0.02 {
            return;
        }
        let built = match self.build_source(&next_path, Some((next_start, next_end)), None) {
            Ok(b) => b,
            Err(err) => {
                log::warn!("衔接下一轨失败（{err}），仍按新建 sink 推进：{}", next_path.display());
                return;
            }
        };
        let len = built.src.total_duration().map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let done = Arc::new(AtomicBool::new(false));
        let wrapped = SegSource { inner: built.src, done: done.clone() };
        let Some(sink) = self.sink.take() else { return };
        let tapped = TapSource::new(EqSource::new(wrapped, self.eq.clone()), self.spectrum.clone());
        sink.append(tapped);
        self.sink = Some(sink);
        self.chain.push((next_idx, len, done));
        log::info!("衔接下一轨到同一个 sink：{} @ {next_start:.3}s", next_path.display());
    }

    /// `seek` 只在 ddb 路径下用到：rodio 的 `try_seek` 表达不了 ddb 的错误类型，
    /// 所以跳转 = 重新开一个解码器再 `seek_to`。
    fn try_device_start_at(
        &mut self,
        path: &Path,
        seek: Option<f64>,
        range: Option<(f64, Option<f64>)>,
    ) -> anyhow::Result<(Sink, StreamInfo)> {
        // 无头环境（云主机/CI）没有声卡，但 ALSA 的 null 设备会让 `try_default` 假成功：
        // 拿到 Sink 后没人取样本，立刻 empty，于是"起播→判空→再起播"空转。
        // 设 `AUDACIOUS_NO_AUDIO=1` 直接走静音解码，位置照正常时间轴推进，便于验收。
        if std::env::var_os("AUDACIOUS_NO_AUDIO").is_some() {
            anyhow::bail!("已禁用音频输出（AUDACIOUS_NO_AUDIO）");
        }
        if self.output.is_none() && !self.device_failed {
            match OutputStream::try_default() {
                Ok((stream, handle)) => self.output = Some((stream, handle)),
                Err(err) => {
                    self.device_failed = true;
                    return Err(err.into());
                }
            }
        }
        let Some((_, handle)) = &self.output else {
            anyhow::bail!("没有音频输出设备");
        };

        let built = self.build_source(path, range, seek)?;
        let sample_rate = built.src.sample_rate();
        let length = built.src.total_duration().map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let done = Arc::new(AtomicBool::new(false));
        let seg = SegSource { inner: built.src, done: done.clone() };
        let eq_source = EqSource::new(seg, self.eq.clone());
        let tapped = TapSource::new(eq_source, self.spectrum.clone());
        let sink = Sink::try_new(handle)?;
        sink.append(tapped);
        sink.set_volume(self.volume);
        sink.play();
        if built.ddb {
            self.ddb_path = Some(path.to_path_buf());
            self.ddb_pos_base = seek.unwrap_or(0.0);
            self.ddb_range = range;
        }
        let format = if built.ddb {
            format!("{} · ddb", path_format(path))
        } else if built.ffmpeg {
            format!("{} · FFmpeg", path_format(path))
        } else {
            path_format(path)
        };
        Ok((sink, StreamInfo { sample_rate, length, format, done }))
    }

    fn fail(&mut self, title: &str, message: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.status = Status::Error;
            st.title = title.to_string();
            st.message = message.to_string();
        }
        log::warn!("{message}");
    }

    fn refresh_titles(&self) {
        let entry = {
            let pl = match self.playlist.lock() {
                Ok(p) => p,
                Err(_) => return,
            };
            pl.current().cloned()
        };
        if let (Some(entry), Ok(mut st)) = (entry, self.state.lock()) {
            st.title = entry.display_title();
            st.artist = entry.display_artist();
            st.album = entry.display_album();
        }
    }

    fn tick(&mut self) {
        let (status, device_length) = match self.state.lock() {
            Ok(st) => (st.status, st.length),
            Err(_) => return,
        };
        if status != Status::Playing {
            // 暂停期间位置本来就不该动，别让停滞计时把暂停算进去
            self.stall_raw = -1.0;
            self.stall_mark_at = std::time::Instant::now();
            return;
        }

        // 电台：位置不动就是断流（CDN 会挂住不发数据），到点自动重连同一台
        if self.stream_playing {
            let pos = match &self.sink {
                Some(sink) => sink.get_pos().as_secs_f64(),
                None => 0.0,
            };
            if let Ok(mut st) = self.state.lock() {
                st.position = pos;
            }
            if pos > self.stream_mark + 0.2 {
                self.stream_mark = pos;
                self.stream_mark_at = std::time::Instant::now();
                self.stream_wait_secs = 12;
            } else if self.stream_mark_at.elapsed()
                > std::time::Duration::from_secs(self.stream_wait_secs)
            {
                log::warn!("电台 {} 秒没有前进，重新连接", self.stream_mark_at.elapsed().as_secs());
                if let Ok(mut st) = self.state.lock() {
                    st.message = "电台断流，正在重连…".into();
                }
                self.reconnect_stream();
            }
            return;
        }

        let mut advance = false;
        // 先把 sink 的两个读数取出来（后面 prefetch 要 &mut self，不能再借着 sink 的不可变借用）
        let sink_read = self.sink.as_ref().map(|s| (s.get_pos().as_secs_f64(), s.empty()));
        if let Some((raw, sink_empty)) = sink_read {
            // 设备开着但没人取样本时，sink 不空、位置一动不动（见 `stall_should_fallback`）。
            // 认出来就换静音解码接着放，位置按真实时间轴走，不然界面永远停在 0 秒。
            if stall_should_fallback(raw, self.stall_raw, self.stall_mark_at.elapsed(), STALL_LIMIT) {
                let pos_now = self.ddb_pos_base + raw;
                self.stall_tracks += 1;
                if !SILENT_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log::warn!(
                        "音频输出没有推进（{} 秒停在 {pos_now:.1}s），改用静音解码（同类提示只报一次）",
                        STALL_LIMIT.as_secs()
                    );
                }
                if self.stall_tracks >= 3 {
                    // 连着几轨都这样，就当这台机器没有可用输出，别每轨白等 3 秒
                    self.device_failed = true;
                    log::warn!(
                        "连续 {} 轨输出都没有推进，本次运行改用静音解码",
                        self.stall_tracks
                    );
                }
                if let Some(old) = self.sink.take() {
                    old.stop();
                }
                self.sink = None;
                self.output = None;
                self.chain.clear();
                self.chain_cursor = None;
                self.prefetch_tried = None;
                self.last_raw = 0.0;
                self.ddb_pos_base = 0.0;
                self.ddb_path = None;
                self.ddb_range = None;
                self.force_silent = true;
                self.pending_seek = if pos_now > 0.5 { Some(pos_now) } else { None };
                self.stall_raw = -1.0;
                self.stall_mark_at = std::time::Instant::now();
                let cur = self
                    .playlist
                    .lock()
                    .ok()
                    .and_then(|pl| pl.playing.or(pl.selected));
                match cur {
                    Some(i) => self.start(i),
                    None => self.stop_at_end(),
                }
                return;
            }
            if (raw - self.stall_raw).abs() > 0.001 {
                self.stall_raw = raw;
                self.stall_mark_at = std::time::Instant::now();
                // 真出声超过 5 秒，说明这台的输出恢复正常了，重新给设备机会
                if raw > 5.0 {
                    self.stall_tracks = 0;
                }
            }
            if self.chain.is_empty() {
                // 单段（普通文件，或跳转后重建的 sink）：位置是 sink 从 0 起算的原始值
                let pos = self.ddb_pos_base + raw;
                if let Ok(mut st) = self.state.lock() {
                    st.position = pos;
                }
                advance = sink_empty && (device_length <= 0.0 || pos >= device_length - 0.05);
            } else {
                // 多段（CUE 同文件连续区间）：换段的可靠信号是"这一段的源已经读到 EOF"。
                // rodio 的 `get_pos` 是**当前源**内的位置，队列换到下一段会跳回 0，
                // 位置突变只当兜底用——个体检不出 seek 到段尾那种"位置还没到长度源就完了"。
                let cursor = self.chain_cursor.unwrap_or(0);
                let seg_finished = self
                    .chain
                    .get(cursor)
                    .map(|c| c.2.load(Ordering::SeqCst))
                    .unwrap_or(false);
                if (seg_finished || raw + 0.05 < self.last_raw) && cursor + 1 < self.chain.len() {
                    self.chain_cursor = Some(cursor + 1);
                    // 新的一段在自己的源里又从 0 起算，跳转偏移失效
                    self.ddb_pos_base = 0.0;
                    if let Some(&(idx, len, _)) = self.chain.get(cursor + 1) {
                        if let Ok(mut pl) = self.playlist.lock() {
                            pl.mark_playing(idx);
                        }
                        if let Ok(mut st) = self.state.lock() {
                            st.current = Some(idx);
                            st.length = len;
                        }
                    }
                    // 换了段，曲名/艺人/专辑要跟着换成这一轨的
                    self.refresh_titles();
                    log::info!("链上换段：第 {} 段，剩 {}", cursor + 1, self.chain.len());
                }
                self.last_raw = raw;
                let seg = self.chain_cursor.unwrap_or(0);
                let seg_len = self.chain.get(seg).map(|c| c.1).unwrap_or(0.0);
                // 跳转起播时源可能已经被 seek 到段内某处，sink 位置仍从 0 计；
                // 所以"段内位置"= 跳转基准 + sink 原始位置。
                let in_seg = self.ddb_pos_base + raw;
                let shown = if seg_len > 0.0 && in_seg > seg_len { seg_len } else { in_seg };
                if let Ok(mut st) = self.state.lock() {
                    st.position = shown;
                }
                // 只剩不到 0.45 秒：同文件连续区间就把下一段提前追到同一个 sink
                if seg + 1 == self.chain.len() && seg_len > 0.0 && in_seg + 0.45 >= seg_len {
                    self.prefetch_next(seg, in_seg, seg_len);
                }
                advance = sink_empty && ((seg_len <= 0.0 || in_seg >= seg_len - 0.05) || self.chain.get(seg).map(|c| c.2.load(Ordering::SeqCst)).unwrap_or(false));
            }
        } else if let Some(null) = &self.null {
            let pos = null.position();
            if let Ok(mut st) = self.state.lock() {
                st.position = pos;
            }
            advance = null.finished();
        }

        if advance {
            // 有些环境（容器 / 云主机）的 ALSA 有个"null"默认设备：`try_default` 成功、
            // 但没人取样本，sink 一装东西就立刻空，位置还停在 0。继续这样"起播→判空→
            // 再起播"会一路空转（repeat-all 下直接无限循环），所以认出这种假输出，
            // 关掉它改用静音解码，让位置按真实时间轴走。
            if !self.stream_playing && self.output.is_some() {
                let instant = self
                    .sink
                    .as_ref()
                    .map(|s| s.get_pos().as_secs_f64())
                    .unwrap_or(0.0);
                if instant < 0.05 {
                    log::warn!("音频输出没有真正出声（位置停在 0 就算播完），改用静音解码");
                    self.sink = None;
                    self.output = None;
                    self.device_failed = true;
                    self.chain.clear();
                    self.chain_cursor = None;
                    self.prefetch_tried = None;
                    self.last_raw = 0.0;
                    if let Some(i) = self.playlist.lock().ok().and_then(|pl| pl.playing) {
                        self.start(i);
                    } else {
                        self.stop_at_end();
                    }
                    return;
                }
            }
            // 链上可能排了好几段：从最后一段往后翻，别从头再数一遍
            if let Some(last) = self.chain.last().map(|c| c.0) {
                if let Ok(mut pl) = self.playlist.lock() {
                    pl.mark_playing(last);
                }
            }
            self.chain.clear();
            self.chain_cursor = None;
            self.prefetch_tried = None;
            self.last_raw = 0.0;
            // 没有音频设备、或文件本身解不出声时，一首歌可能"刚开播就算播完"；
            // repeat-all 会立刻再起一遍，既烧 CPU 也会把调用栈一路叠到溢出。
            if self.last_advance.elapsed() > Duration::from_millis(150) {
                self.quick_advances = 0;
            }
            self.last_advance = std::time::Instant::now();
            self.quick_advances += 1;
            if self.quick_advances > 5 {
                log::warn!(
                    "连续 {} 次刚开播就结束，先停下：检查音频设备，或文件是不是解不出声",
                    self.quick_advances
                );
                self.quick_advances = 0;
                self.stop_at_end();
                return;
            }
            self.step(true);
        }
    }
}

struct StreamInfo {
    sample_rate: u32,
    length: f64,
    format: String,
    /// 这一段播到 EOF 就会被置位，换轨判定用它而不是靠位置突变去猜
    done: Arc<AtomicBool>,
}

/// 标签里的时长更可信（rodio 对部分 wav 头会算错）。
/// 本地文件直接用；`http(s)://` 开头的先下载到缓存。
fn local_media_path(path: &Path) -> anyhow::Result<PathBuf> {
    let text = path.to_string_lossy();
    if text.starts_with("http://") || text.starts_with("https://") {
        return audplugins::fetch_to_cache(&text);
    }
    // 插件调用 ffmpeg 转码后常常返回 file:///C:/... 这类本地地址
    if let Some(rest) = text.strip_prefix("file://") {
        let mut p = rest.replace("%20", " ").to_string();
        if cfg!(windows) && p.starts_with('/') {
            p.remove(0);
        }
        return Ok(PathBuf::from(p));
    }
    Ok(path.to_path_buf())
}

fn tagged_length(entry: &audcore::Entry, decoder_len: f64) -> f64 {
    match entry.length {
        Some(v) if v > 0.5 => v,
        _ => decoder_len,
    }
}

// ---------------------------------------------------------------------------
// FFmpeg 解码兜底：symphonia 不支持的格式（APE / WMA / DSD / AC3 …）交给 ffmpeg
// ---------------------------------------------------------------------------

/// 这些扩展名 symphonia 基本解不了，直接走 ffmpeg。
const FFMPEG_EXTS: &[&str] = &[
    "ape", "wv", "wma", "wmv", "asf", "dts", "ac3", "eac3", "dsf", "dff", "tak", "tta", "amr",
    "mka", "mpc", "ofr", "xm", "mod", "s3m", "it", "au", "spx", "caf",
];

/// 程序目录（exe 所在目录）：随包组件与「卸载」标记都放这里。
fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
}

/// 应用内置的 ffmpeg 安装位置：`<程序目录>\\ffmpeg\\ffmpeg.exe`。
pub fn ffmpeg_managed_path() -> Option<PathBuf> {
    exe_dir().map(|d| d.join("ffmpeg").join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" }))
}

/// 「已卸载」标记：设置页点了卸载后写好，避免又去 PATH 里捡到系统的 ffmpeg。
fn ffmpeg_disabled_marker() -> Option<PathBuf> {
    exe_dir().map(|d| d.join("ffmpeg.disabled"))
}

/// 解码插件当前是否被用户在设置页关掉（卸载）。
pub fn ffmpeg_disabled() -> bool {
    ffmpeg_disabled_marker().map(|p| p.is_file()).unwrap_or(false)
}

/// 找 ffmpeg：环境变量 AUDACIOUS_FFMPEG → 程序目录（含 ffmpeg\\ffmpeg.exe）→ PATH。
pub fn ffmpeg_path() -> Option<PathBuf> {
    if ffmpeg_disabled() {
        return None;
    }
    if let Ok(p) = std::env::var("AUDACIOUS_FFMPEG") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
    {
        for rel in [
            "ffmpeg.exe",
            "ffmpeg",
            "ffmpeg/bin/ffmpeg.exe",
            "ffmpeg/ffmpeg.exe",
            "ffmpeg/bin/ffmpeg",
        ] {
            let p = dir.join(rel);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Ok(path) = std::env::var("PATH") {
        for d in std::env::split_paths(&path) {
            let p = d.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 给设置页/插件页显示的一行状态。
pub fn ffmpeg_status() -> (bool, String) {
    match ffmpeg_path() {
        Some(p) => (true, format!("FFmpeg 解码可用 · {}", p.display())),
        None => (
            false,
            "FFmpeg 解码插件未安装：点「安装」下载，或把 ffmpeg.exe 放到程序目录".to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// 解码插件（FFmpeg）的安装 / 卸载
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct FfmpegJob {
    running: bool,
    message: String,
    done: u64,
    total: u64,
}

static FFMPEG_JOB: Mutex<Option<FfmpegJob>> = Mutex::new(None);

fn set_job(f: impl FnOnce(&mut FfmpegJob)) {
    let mut guard = match FFMPEG_JOB.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let job = guard.get_or_insert_with(FfmpegJob::default);
    f(job);
}

/// 设置页轮询：(是否正在安装, 进度 0~1, 提示文字)
pub fn ffmpeg_job_state() -> (bool, f32, String) {
    let guard = match FFMPEG_JOB.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    match guard.as_ref() {
        Some(j) => {
            let p = if j.total > 0 { (j.done as f32 / j.total as f32).clamp(0.0, 1.0) } else { 0.0 };
            (j.running, p, j.message.clone())
        }
        None => (false, 0.0, String::new()),
    }
}

/// 卸载：删掉程序目录里随包的 ffmpeg，并写「已卸载」标记。
/// 只删应用自己的目录，绝不动 PATH 里系统装的 ffmpeg。
pub fn ffmpeg_uninstall() -> String {
    let Some(path) = ffmpeg_path() else {
        return "解码插件本来就没装".to_string();
    };
    let managed = ffmpeg_managed_path().and_then(|m| m.parent().map(|d| d.to_path_buf()));
    let inside = managed.as_ref().map(|d| path.starts_with(d)).unwrap_or(false);
    if inside {
        if let Some(dir) = &managed {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(p) = exe_dir().map(|d| d.join("ffmpeg.exe")) {
            if p.is_file() {
                let _ = std::fs::remove_file(p);
            }
        }
        if let Some(m) = ffmpeg_disabled_marker() {
            let _ = std::fs::write(&m, "disabled");
        }
        "已卸载 FFmpeg 解码插件（文件已删除，可随时重新安装）".to_string()
    } else {
        if let Some(m) = ffmpeg_disabled_marker() {
            let _ = std::fs::write(&m, "disabled");
        }
        format!("已停用 FFmpeg 解码插件；{} 是系统里的文件，没有删除", path.display())
    }
}

/// 安装：从 BtbN 的 FFmpeg-Builds 下载 win64 包，抽出 bin/ffmpeg.exe 放进
/// `<程序目录>\\ffmpeg\\ffmpeg.exe`。后台线程跑，进度写进 FFMPEG_JOB。
pub fn ffmpeg_install_start() {
    {
        let guard = match FFMPEG_JOB.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if guard.as_ref().map(|j| j.running).unwrap_or(false) {
            return;
        }
    }
    set_job(|j| {
        j.running = true;
        j.done = 0;
        j.total = 0;
        j.message = "准备下载…".to_string();
    });
    std::thread::Builder::new()
        .name("ffmpeg-install".into())
        .spawn(|| {
            let result = install_ffmpeg_impl();
            set_job(|j| match result {
                Ok(msg) => {
                    j.running = false;
                    j.message = msg;
                    j.total = 0;
                    j.done = 0;
                }
                Err(e) => {
                    j.running = false;
                    j.message = format!("安装失败：{e}");
                    j.total = 0;
                    j.done = 0;
                }
            });
        })
        .ok();
}

/// 从 BtbN 的 zip 里只抽出 `*/bin/ffmpeg.exe`。
fn extract_ffmpeg(zip_path: &Path, out_path: &Path) -> anyhow::Result<()> {
    let f = std::fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(f)?;
    let mut wanted = None;
    for i in 0..archive.len() {
        let name = archive.by_index(i)?.name().to_string();
        if name.ends_with("/bin/ffmpeg.exe") || name == "bin/ffmpeg.exe" {
            wanted = Some(i);
            break;
        }
    }
    let idx = wanted.ok_or_else(|| anyhow::anyhow!("压缩包里没找到 bin/ffmpeg.exe"))?;
    let mut entry = archive.by_index(idx)?;
    let mut out = std::fs::File::create(out_path)?;
    std::io::copy(&mut entry, &mut out)?;
    Ok(())
}

fn install_ffmpeg_impl() -> anyhow::Result<String> {
    // 先摘掉「已卸载」标记：如果系统里本来就有 ffmpeg，直接重新启用，省得下一百多兆。
    if let Some(m) = ffmpeg_disabled_marker() {
        let _ = std::fs::remove_file(m);
    }
    if let Some(p) = ffmpeg_path() {
        return Ok(format!("已重新启用解码插件 · {}", p.display()));
    }
    if !cfg!(windows) {
        anyhow::bail!("自动安装目前只支持 Windows；Linux/macOS 请用系统包管理器装 ffmpeg");
    }
    let dir = exe_dir().ok_or_else(|| anyhow::anyhow!("找不到程序目录"))?;
    let target_dir = dir.join("ffmpeg");
    std::fs::create_dir_all(&target_dir)?;

    let url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip";
    let zip_path = std::env::temp_dir().join("audacious-rs-ffmpeg-install.zip");

    set_job(|j| j.message = "正在下载 FFmpeg…（约 150 MB）".to_string());
    let mut resp = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?
        .get(url)
        .send()?;
    if !resp.status().is_success() {
        anyhow::bail!("下载返回 {}", resp.status());
    }
    let total = resp.content_length().unwrap_or(0);
    set_job(|j| j.total = total);
    let mut file = std::fs::File::create(&zip_path)?;
    let mut done = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    {
        use std::io::{Read, Write};
        loop {
            let n = resp.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            done += n as u64;
            set_job(|j| {
                j.done = done;
                j.message = format!("正在下载 FFmpeg… {:.1} MB", done as f64 / 1_048_576.0);
            });
        }
    }
    drop(file);

    set_job(|j| j.message = "正在解包…".to_string());
    let out_path = target_dir.join("ffmpeg.exe");
    extract_ffmpeg(&zip_path, &out_path)?;
    let _ = std::fs::remove_file(&zip_path);
    if let Some(p) = exe_dir().map(|d| d.join("ffmpeg.disabled")) {
        let _ = std::fs::remove_file(p);
    }
    Ok(format!("安装完成 · {}", out_path.display()))
}

fn needs_ffmpeg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| FFMPEG_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn transcode_cache_dir() -> PathBuf {
    std::env::temp_dir().join("audacious-rs-ffmpeg")
}

/// 缓存目录容量上限：默认 2 GB，可用 `AUDACIOUS_TRANSCODE_CACHE_MB` 改。
///
/// 为什么要上限：一张 APE 专辑转出来就是 200~300MB，光靠"7 天过期"挡不住——
/// 连着听十几张专辑就能把 `%TEMP%` 撑爆（Windows 上还会拖慢磁盘清理）。
pub fn transcode_cache_limit() -> u64 {
    std::env::var("AUDACIOUS_TRANSCODE_CACHE_MB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|mb| *mb > 0)
        .map(|mb| mb.saturating_mul(1_048_576))
        .unwrap_or(2048 * 1_048_576)
}

/// 挑出该删的：按修改时间从旧到新删，直到总量降到上限以内。
/// 抽成纯函数，单测里直接喂 (路径, 大小, 时间) 验，不碰真实磁盘。
///
/// 永远保留最新的一份——单个文件本身就可能比上限还大（一整张 APE 专辑转出来 300MB），
/// 按上限一路删会把刚转完的那个删掉，预热就白转了。
fn plan_evictions(mut files: Vec<(PathBuf, u64, std::time::SystemTime)>, limit: u64) -> Vec<PathBuf> {
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= limit || files.is_empty() {
        return Vec::new();
    }
    files.sort_by_key(|f| f.2);
    let evictable = files.len() - 1;
    let mut out = Vec::new();
    for (i, (path, size, _)) in files.into_iter().enumerate() {
        if total <= limit || i >= evictable {
            break;
        }
        out.push(path);
        total = total.saturating_sub(size);
    }
    out
}

/// 清缓存目录：先删 7 天前的，再按 LRU 把总量压到上限以内。
pub fn cleanup_transcode_cache() {
    let dir = transcode_cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) == Some("part") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else { continue };
        if matches!(now.duration_since(modified), Ok(age) if age > Duration::from_secs(7 * 24 * 3600)) {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        files.push((entry.path(), meta.len(), modified));
    }
    enforce_cache_limit_with(files, transcode_cache_limit());
}

/// 只看容量上限的那一半（每次转码完成后调一次，单次 read_dir）。
fn enforce_cache_limit() {
    let dir = transcode_cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || entry.path().extension().and_then(|e| e.to_str()) == Some("part") {
            continue;
        }
        let Ok(modified) = meta.modified() else { continue };
        files.push((entry.path(), meta.len(), modified));
    }
    enforce_cache_limit_with(files, transcode_cache_limit());
}

fn enforce_cache_limit_with(files: Vec<(PathBuf, u64, std::time::SystemTime)>, limit: u64) {
    let victims = plan_evictions(files, limit);
    if victims.is_empty() {
        return;
    }
    for path in &victims {
        let _ = std::fs::remove_file(path);
    }
    log::info!(
        "转码缓存超上限（{} MB），按最久未用清掉 {} 个",
        limit / 1_048_576,
        victims.len()
    );
}

/// 加列表后的预热：`.ape/.wv` 这类要先转码的文件在后台先转一遍，
/// 用户点播放时缓存已经好了，不用干等第一次的 4 秒。
///
/// 用队列而不是「忙就丢请求」：导一个大目录时几条入口会连着来一批路径，
/// 丢了就得等用户真去点播放才补转，白等了预热的意义。
#[derive(Clone, Default)]
struct WarmJob {
    running: bool,
    done: usize,
    total: usize,
    current: String,
    /// 还在队列里没开始的
    pending: usize,
    /// 转失败的个数（= 失败清单长度，UI 从 `warm_queue_stats()` 取，这里只为兼容旧日志）
    failed: usize,
}

static WARM_JOB: Mutex<Option<WarmJob>> = Mutex::new(None);
/// 待转队列：先进先出，同一路径只排一次
static WARM_QUEUE: Mutex<VecDeque<PathBuf>> = Mutex::new(VecDeque::new());
/// 是否已有一个 worker 活着（防重复起线程）
static WARM_RUNNING: AtomicBool = AtomicBool::new(false);

fn warm_set(f: impl FnOnce(&mut WarmJob)) {
    let mut guard = match WARM_JOB.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    f(guard.get_or_insert_with(WarmJob::default));
}

fn warm_queue_lock() -> std::sync::MutexGuard<'static, VecDeque<PathBuf>> {
    match WARM_QUEUE.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    }
}

/// 底栏轮询：(是否在转, 已完成, 总数, 当前文件名)
/// 跑完也保留 done/total（底栏靠第一个字段决定显不显示），方便设置页/脚本回看这一轮转了多少。
pub fn warm_transcode_state() -> (bool, usize, usize, String) {
    let guard = match WARM_JOB.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    match guard.as_ref() {
        Some(j) => (j.running, j.done, j.total, j.current.clone()),
        None => (false, 0, 0, String::new()),
    }
}

/// 设置页轮询：还有几个在排队、几个转失败了
pub fn warm_queue_stats() -> (usize, usize) {
    let pending = warm_queue_lock().len();
    let failed = match TRANSCODE_FAILS.lock() {
        Ok(g) => g.len(),
        Err(e) => e.into_inner().len(),
    };
    (pending, failed)
}

/// 挑出真正要排队的：必须是需要 ffmpeg 的真实文件、缓存里还没有、队列里也没排过。
/// 抽成独立的纯函数，好在单测里用临时文件直接验去重与过滤。
fn warm_enqueue(paths: Vec<PathBuf>, queue: &mut VecDeque<PathBuf>) -> Vec<PathBuf> {
    let mut seen: std::collections::HashSet<PathBuf> = queue.iter().cloned().collect();
    let mut added = Vec::new();
    for p in paths {
        if !needs_ffmpeg(&p) || !p.is_file() || transcode_cached(&p) {
            continue;
        }
        if !seen.insert(p.clone()) {
            continue;
        }
        queue.push_back(p.clone());
        added.push(p);
    }
    added
}

/// 清空还没开始的预热，返回被丢掉的数量；正在转的那一个会转完。
/// 用户删了队列 / 换盘 / 嫌吵的时候用。
pub fn warm_transcode_cancel() -> usize {
    let removed = {
        let mut q = warm_queue_lock();
        let n = q.len();
        q.clear();
        n
    };
    warm_set(|j| j.pending = 0);
    if removed > 0 {
        log::info!("预热转码已清空队列：{removed} 个文件");
    }
    removed
}

/// 这个文件还在预热队列里等着吗？（右键菜单据此决定是否给「取消预热」）
pub fn warm_queued(path: &Path) -> bool {
    warm_queue_lock().iter().any(|p| p == path)
}

/// 只取消一个文件（清整队是 `warm_transcode_cancel`）：删错了专辑、单曲嫌吵时用。
/// 返回是否真的从队列里摘掉了一个；正在转的那一个不受影响。
pub fn warm_cancel_path(path: &Path) -> bool {
    let removed = {
        let mut q = warm_queue_lock();
        let before = q.len();
        q.retain(|p| p != path);
        before - q.len()
    };
    if removed == 0 {
        return false;
    }
    let pending = warm_queue_lock().len();
    warm_set(|j| j.pending = pending);
    log::info!(
        "预热转码取消单条：{}（队列剩 {pending}）",
        path.display()
    );
    true
}

/// 从队列里摘掉这些路径（纯函数，单测直接喂 VecDeque），返回摘掉几条。
fn forget_from_queue(q: &mut VecDeque<PathBuf>, paths: &[PathBuf]) -> usize {
    let before = q.len();
    q.retain(|p| !paths.iter().any(|x| x == p));
    before - q.len()
}

/// 播放列表里删掉这些文件时同步撤预热：用户已经不要了，还继续转就是白烧磁盘和 CPU。
/// 返回撤掉几条；正在转的那一个照转完（半途停 ffmpeg 会把缓存写成半截）。
pub fn warm_forget_paths(paths: &[PathBuf]) -> usize {
    if paths.is_empty() {
        return 0;
    }
    let removed = {
        let mut q = warm_queue_lock();
        forget_from_queue(&mut q, paths)
    };
    if removed > 0 {
        let pending = warm_queue_lock().len();
        warm_set(|j| j.pending = pending);
        log::info!("删除曲目：撤掉 {removed} 个预热任务（队列剩 {pending}）");
    }
    removed
}

/// 从失败清单里摘掉某条（重试前先清掉旧记录，转成功就不会再出现）。
pub fn drop_transcode_failure(path: &Path) -> bool {
    let mut guard = match TRANSCODE_FAILS.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let before = guard.len();
    guard.retain(|f| f.path != path.display().to_string());
    before != guard.len()
}

/// 正在前台（用户点的那一首）转码的数量。预热 worker 看到它就停手，
/// 把 CPU / 磁盘留给起播——大目录铺开预热时，用户点哪首不必等后台转完。
static WARM_FOREGROUND: AtomicU64 = AtomicU64::new(0);

/// 前台转码保护：构造时抬旗，析构时落旗，转码失败提前 return 也不会漏。
struct ForegroundGuard;

impl ForegroundGuard {
    fn new() -> Self {
        WARM_FOREGROUND.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        WARM_FOREGROUND.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 起播插队：把这首提到待转队首（已在队列里就挪到队首，没排过就补一个）。
/// 返回是否成功插队（不需要 ffmpeg / 已经有缓存 / 文件不在 → false）。
pub fn warm_transcode_boost(path: &Path) -> bool {
    if !needs_ffmpeg(path) || !path.is_file() || transcode_cached(path) {
        return false;
    }
    let mut inserted = false;
    {
        let mut q = warm_queue_lock();
        if let Some(pos) = q.iter().position(|p| p == path) {
            let p = q.remove(pos).unwrap_or_else(|| path.to_path_buf());
            q.push_front(p);
        } else {
            q.push_front(path.to_path_buf());
            inserted = true;
        }
    }
    if inserted {
        warm_set(|j| j.total += 1);
    }
    warm_set(|j| j.pending = warm_queue_lock().len());
    log::info!("预热插队：{}", path.display());
    warm_arm();
    true
}

/// 正在前台转码时，预热让路（队列为空就直接返回，不会白等）。
fn warm_wait_foreground() {
    while WARM_FOREGROUND.load(Ordering::SeqCst) > 0 {
        if warm_queue_lock().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 起一个 worker 把队列里的转完。已有 worker 时直接返回。
fn warm_arm() {
    if WARM_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    if warm_queue_lock().is_empty() {
        WARM_RUNNING.store(false, Ordering::SeqCst);
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("transcode-warm".into())
        .spawn(|| {
            loop {
                // 用户点了某一首就在前台转，后台先让开
                warm_wait_foreground();
                let next = warm_queue_lock().pop_front();
                let Some(path) = next else { break };
                // 起播抢先转完了 / 别处已经转好：别重复烧一遍 CPU
                if transcode_cached(&path) {
                    warm_set(|j| j.done += 1);
                    continue;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let pending = warm_queue_lock().len();
                warm_set(|j| {
                    j.running = true;
                    j.current = name;
                    j.pending = pending;
                });
                if let Err(err) = transcode(&path) {
                    log::warn!("预热转码失败 {}：{err}", path.display());
                    warm_set(|j| j.failed += 1);
                }
                warm_set(|j| j.done += 1);
            }
            warm_worker_done();
        });
    if spawned.is_err() {
        WARM_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// 把需要 ffmpeg 的文件排进后台队列顺序转码，已经在缓存里的直接跳过。
/// 不再丢请求：忙的时候只是往后排，几条入口连着来也能全部转完。
pub fn warm_transcode_start(paths: Vec<PathBuf>) {
    if ffmpeg_path().is_none() {
        return;
    }
    let added = {
        let mut q = warm_queue_lock();
        warm_enqueue(paths, &mut q)
    };
    if added.is_empty() {
        return;
    }
    let n = added.len();
    let pending = warm_queue_lock().len();
    warm_set(|j| {
        j.running = true;
        j.total += n;
        j.pending = pending;
    });
    log::info!("预热转码入队：{n} 个文件（队列 {}）", pending);
    warm_arm();
}

/// worker 线程退出时调用（包一层方便测试/复用）：标空闲，并把可能又进来的请求接上。
fn warm_worker_done() {
    WARM_RUNNING.store(false, Ordering::SeqCst);
    let pending = warm_queue_lock().len();
    if pending == 0 {
        warm_set(|j| {
            j.running = false;
            j.current.clear();
            j.pending = 0;
        });
        log::info!("预热转码队列已清空");
    } else {
        // 收尾瞬间又来了新文件：接着转
        warm_arm();
    }
}

/// ddb 内核本次运行的解码计数：(成功, 打不开回退)
static DDB_OK: AtomicU64 = AtomicU64::new(0);
static DDB_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// 外部（audtool / 脚本）请求打开设置页的开关
static OPEN_SETTINGS: AtomicBool = AtomicBool::new(false);

/// 请求打开设置窗口；下一帧 UI 消费后自动复位。
pub fn request_open_settings() {
    OPEN_SETTINGS.store(true, Ordering::SeqCst);
}

/// UI 每帧问一次：有没有外部请求要打开设置页。
pub fn take_open_settings_request() -> bool {
    OPEN_SETTINGS.swap(false, Ordering::SeqCst)
}

/// 外部请求打开「转码失败」窗口（脚本截图/验收用）
static OPEN_FAILURES: AtomicBool = AtomicBool::new(false);

pub fn request_open_failures() {
    OPEN_FAILURES.store(true, Ordering::SeqCst);
}

pub fn take_open_failures_request() -> bool {
    OPEN_FAILURES.swap(false, Ordering::SeqCst)
}

/// 设置页显示：ddb 内核（成功解码次数, 回退次数）
pub fn ddb_decode_stats() -> (u64, u64) {
    (DDB_OK.load(Ordering::Relaxed), DDB_FALLBACK.load(Ordering::Relaxed))
}

/// 设置页显示：转码缓存（文件数, 字节数）
pub fn transcode_cache_stats() -> (usize, u64) {
    let dir = transcode_cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                files += 1;
                bytes += meta.len();
            }
        }
    }
    (files, bytes)
}

/// 清空转码缓存（设置页「清理」按钮）。
pub fn clear_transcode_cache() -> usize {
    let dir = transcode_cache_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    log::info!("转码缓存已清理：{removed} 个文件");
    removed
}

/// 每个缓存 key 一把锁：起播、兜底重试、时长兜底可能同时要同一份缓存，
/// 不能让它俩同时跑 ffmpeg 往一个文件里写。
fn transcode_slot(key: &str) -> Arc<Mutex<()>> {
    type Slots = Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>;
    static SLOTS: std::sync::OnceLock<Slots> = std::sync::OnceLock::new();
    let map = SLOTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 缓存 key：路径 + 大小 + 修改时间。同一文件内容变了就换一份缓存。
fn transcode_key(path: &Path) -> anyhow::Result<String> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(path)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    if let Ok(m) = meta.modified() {
        if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
            d.as_secs().hash(&mut hasher);
        }
    }
    Ok(format!("{:016x}", hasher.finish()))
}

/// 这个文件是不是已经有转好的缓存（预热、时长探测都先问它，别白转一遍）。
fn transcode_cached(path: &Path) -> bool {
    let Ok(key) = transcode_key(path) else {
        return false;
    };
    let out = transcode_cache_dir().join(format!("{key}.flac"));
    std::fs::metadata(&out).map(|m| m.len() > 1024).unwrap_or(false)
}

/// 一次转码失败：给 UI 看的，只留最近 20 条，不落盘（重启清空）。
#[derive(Clone, Debug)]
pub struct TranscodeFailure {
    /// 文件名（列表里显示这个，路径太长）
    pub file: String,
    /// 完整路径
    pub path: String,
    /// ffmpeg 的退出码；进程被杀/没启动起来时是 None
    pub exit: Option<i32>,
    /// stderr 尾三行（原始报错，别加工）
    pub reason: String,
    /// 发生时刻（unix 秒），UI 自己换算成「几秒前」
    pub at: u64,
}

static TRANSCODE_FAILS: Mutex<Vec<TranscodeFailure>> = Mutex::new(Vec::new());
const TRANSCODE_FAIL_CAP: usize = 20;

/// 新的插最前面、老的挤出去。抽出来是为了单测能直接验顺序和容量。
fn push_failure(list: &mut Vec<TranscodeFailure>, item: TranscodeFailure, cap: usize) {
    list.insert(0, item);
    list.truncate(cap);
}

fn record_transcode_failure(path: &Path, exit: Option<i32>, reason: &str) {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let item = TranscodeFailure {
        file: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string()),
        path: path.display().to_string(),
        exit,
        reason: reason.to_string(),
        at,
    };
    {
        let mut guard = match TRANSCODE_FAILS.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        push_failure(&mut guard, item, TRANSCODE_FAIL_CAP);
    }
}

/// 设置页 / 底栏弹窗看：最近的转码失败（新的在前）
pub fn transcode_failures() -> Vec<TranscodeFailure> {
    let guard = match TRANSCODE_FAILS.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    guard.clone()
}

/// 清空失败记录（设置页「清空记录」）
pub fn clear_transcode_failures() -> usize {
    let mut guard = match TRANSCODE_FAILS.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let n = guard.len();
    guard.clear();
    n
}

/// 用 ffmpeg 把任意格式转成无损 FLAC，返回缓存文件路径（同一文件只转一次）。
///
/// 为什么不是 PCM WAV：一张 4 分半的立体声专辑转成 WAV 是 45MB，FLAC 只要三分之一；
/// symphonia 解 FLAC 和 WAV 一样按样本裁区间，seek 也是采样精确的，听感没有任何差别。
fn transcode(path: &Path) -> anyhow::Result<PathBuf> {
    let bin = ffmpeg_path().ok_or_else(|| anyhow::anyhow!("没有找到 ffmpeg"))?;
    let key = transcode_key(path)?;

    let dir = transcode_cache_dir();
    std::fs::create_dir_all(&dir)?;
    let out = dir.join(format!("{key}.flac"));
    // 同一个 key 同时可能被好几条线程要（起播、兜底重试、时长探测），
    // 两个 ffmpeg 往同一个文件里写会互相截断，所以按 key 串行。
    let slot = transcode_slot(&key);
    let _busy = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok(m) = std::fs::metadata(&out) {
        if m.len() > 1024 {
            return Ok(out);
        }
    }

    // 先写 .part 再换名：中途崩溃或被杀只留一个垃圾 .part，不会留下半截 flac
    // 被后面当成「转好了」直接播放（那会得到 0.3 秒就断的音频）。
    let tmp = dir.join(format!("{key}.flac.part"));
    let _ = std::fs::remove_file(&tmp);
    log::info!("FFmpeg 转码：{} → {}", path.display(), out.display());
    let started = std::time::Instant::now();
    let output = std::process::Command::new(&bin)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(path)
        .arg("-vn")
        .arg("-map")
        .arg("0:a:0")
        .arg("-c:a")
        .arg("flac")
        // `.part` 这种临时后缀 ffmpeg 认不出容器，必须显式点名 flac，
        // 否则报 `Error initializing the muxer ... Invalid argument`。
        .arg("-f")
        .arg("flac")
        .arg(&tmp)
        .output()?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let tail = err
            .trim()
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        let reason = if tail.is_empty() {
            "stderr 为空（进程被杀或写盘被拒）".to_string()
        } else {
            tail
        };
        log::warn!(
            "FFmpeg 转码失败（exit={:?}，输出 {} B）：{}",
            output.status.code(),
            std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0),
            reason
        );
        let _ = std::fs::remove_file(&tmp);
        record_transcode_failure(path, output.status.code(), &reason);
        anyhow::bail!("ffmpeg 转码失败：{reason}");
    }
    std::fs::rename(&tmp, &out)?;
    let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
    log::info!(
        "FFmpeg 转码完成：{}（{:.1}s，缓存 {:.1} MB）",
        path.display(),
        started.elapsed().as_secs_f64(),
        size as f64 / 1_048_576.0
    );
    // 每转完一个就压一次上限：大目录一路转下去不会先把盘塞满再说
    enforce_cache_limit();
    Ok(out)
}

/// 区间 + 兜底：symphonia 直接能解就按原文件裁；解不了（ape/wv/tta 这类）先把整文件
/// 转成无损 FLAC（同一文件只转一次），再在 flac 上裁区间。
///
/// 为什么不在 ffmpeg 上直接 `-ss/-t` 裁：那会给每一条 CUE 轨都生成一个转码文件，
/// 一张 20 轨的专辑就是 20 份整轨大小的缓存；而在 flac 上 seek 是采样精确的，
/// 一份缓存能服务整张专辑，切点也不会因为 ffmpeg 的 fast-seek 落到帧边界上。
fn open_range_with_fallback(
    path: &Path,
    start: f64,
    end: Option<f64>,
) -> anyhow::Result<(SymSource, PathBuf, bool)> {
    if !needs_ffmpeg(path) {
        match SymSource::open_range(path, start, end) {
            Ok(src) => return Ok((src, path.to_path_buf(), false)),
            Err(err) => {
                log::warn!("symphonia 区间打不开 {}（{err}），试试 ffmpeg 转码", path.display());
            }
        }
    }
    // 用户点到的这一首要马上出声：先在预热队列里插队，再让后台预热让开 CPU
    warm_transcode_boost(path);
    let _foreground = ForegroundGuard::new();
    let wav = transcode(path)?;
    let src = SymSource::open_range(&wav, start, end)?;
    Ok((src, wav, true))
}

/// 探时长：symphonia 能解就用它，解不了（ape/wv/tta…）读 `ffmpeg -i` 的 `Duration:` 头。
///
/// 为什么需要这条：CUE 的最后一轨没有下一轨起点可当终点，只能取"文件总时长"。
/// ape/wv 上 symphonia 探不出来时 `end` 会是 None，列表就把**整张专辑**的长度
/// 当成最后一首的时长（3 秒的专辑里最后一轨显示 3.0 秒而不是 1.0 秒）。
pub fn media_duration_any(path: &Path) -> Option<f64> {
    // ape/wv/tta 这类 symphonia 认识不了的格式别让它硬试：symphonia 的 mp3 解复用器
    // 会把整个 APE 文件当成 mpeg 帧一帧帧扫过去（28MB 的专辑能刷出 40 万行 warn，
    // 还要卡住 IPC 好几秒）。
    if !needs_ffmpeg(path) {
        if let Some(d) = auddb::media_duration(path) {
            return Some(d);
        }
    } else if let Some(d) = ffmpeg_probe_duration(path) {
        // APE/MPC 的文件头里就写着总样本数，ffmpeg 只读头就能给出 `Duration:`，0.1 秒的事。
        // 这条一定要在转码之前——否则加一张 CUE 专辑就要整盘转码一次，IPC 直接等到超时。
        return Some(d);
    }
    // 兜底：读不出（或者 ffmpeg 不认）就真转一遍再看头
    let cache = transcode(path).ok()?;
    SymSource::open(&cache)
        .ok()
        .and_then(|s| s.total_duration())
        .map(|d| d.as_secs_f64())
}

/// 用 `ffmpeg -i` 打在 stderr 上的那行 `Duration: hh:mm:ss.ss` 探时长。
///
/// 没有输出参数时 ffmpeg 会报「至少要给一个输出文件」并以非 0 退出，但头信息已经打完了，
/// 所以这里**不看退出码**，只解析 stderr。
fn ffmpeg_probe_duration(path: &Path) -> Option<f64> {
    let bin = ffmpeg_path()?;
    let out = std::process::Command::new(bin)
        .arg("-hide_banner")
        .arg("-i")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_ffmpeg_duration(&String::from_utf8_lossy(&out.stderr))
}

/// 从 ffmpeg 输出里抠 `Duration: 00:04:18.33, start: ...`，转成秒。
fn parse_ffmpeg_duration(text: &str) -> Option<f64> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("Duration:"))?;
    // `Duration: N/A` 表示读不出总长（流式输入常见）
    let stamp = line.split_whitespace().nth(1)?.trim_end_matches(',');
    let mut parts = stamp.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

/// 两条解码路径产出的源类型不同（ddb / symphonia），但都要能塞进同一个 `Sink`。
/// CUE 同一文件的多条轨"衔接播放"就靠它：只有同一种 `Source` 类型才能前后 `append` 到同一队列。
enum AnySource {
    Ddb(auddb::DdbSource),
    Sym(SymSource),
}

impl Iterator for AnySource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        match self {
            Self::Ddb(s) => s.next(),
            Self::Sym(s) => s.next(),
        }
    }
}

impl Source for AnySource {
    fn current_frame_len(&self) -> Option<usize> {
        match self {
            Self::Ddb(s) => <auddb::DdbSource as Source>::current_frame_len(s),
            Self::Sym(s) => <SymSource as Source>::current_frame_len(s),
        }
    }

    fn channels(&self) -> u16 {
        match self {
            Self::Ddb(s) => <auddb::DdbSource as Source>::channels(s),
            Self::Sym(s) => <SymSource as Source>::channels(s),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            Self::Ddb(s) => <auddb::DdbSource as Source>::sample_rate(s),
            Self::Sym(s) => <SymSource as Source>::sample_rate(s),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        match self {
            Self::Ddb(s) => <auddb::DdbSource as Source>::total_duration(s),
            Self::Sym(s) => <SymSource as Source>::total_duration(s),
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        match self {
            Self::Ddb(s) => <auddb::DdbSource as Source>::try_seek(s, pos),
            Self::Sym(s) => <SymSource as Source>::try_seek(s, pos),
        }
    }
}

/// 排进 sink 队列的一段源：读到 EOF 时把 `done` 置位。
///
/// rodio 的 `Sink::get_pos` 是"当前源内"的位置，队列切到下一段才归零，
/// 只在 tick 里靠"位置突然变小"去推换段，会在 seek 到段尾这类边界上漏判。
/// 直接让源自己报告"我播完了"，换段判定就变成确定事件。
struct SegSource {
    inner: AnySource,
    done: Arc<AtomicBool>,
}

impl Iterator for SegSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        let item = self.inner.next();
        if item.is_none() {
            self.done.store(true, Ordering::SeqCst);
        }
        item
    }
}

impl Source for SegSource {
    fn current_frame_len(&self) -> Option<usize> {
        self.inner.current_frame_len()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

/// `build_source` 的产物：源本身 + 走了哪条路径（决定 `format` 标记与 seek 方式）。
struct BuiltSource {
    src: AnySource,
    ddb: bool,
    ffmpeg: bool,
}

/// 先按原文件开，失败（或格式明显 symphonia 不支持）再用 ffmpeg 转码后开。
/// 返回（解码源、实际播放路径、是否用了 ffmpeg）
fn open_with_fallback(path: &Path) -> anyhow::Result<(SymSource, PathBuf, bool)> {
    if !needs_ffmpeg(path) {
        match SymSource::open(path) {
            Ok(src) => return Ok((src, path.to_path_buf(), false)),
            Err(err) => {
                log::warn!("symphonia 打不开 {}（{err}），试试 ffmpeg", path.display());
            }
        }
    }
    let wav = transcode(path)?;
    let src = SymSource::open(&wav)?;
    Ok((src, wav, true))
}

/// 这条目是不是在线曲目（带 http(s) 地址、且记着插件出处）。
fn is_online_entry(entry: &audcore::Entry) -> bool {
    if entry.plugin.is_none() || entry.item.is_none() {
        return false;
    }
    let p = entry.path.to_string_lossy();
    p.starts_with("http://") || p.starts_with("https://")
}

fn path_format(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_uppercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ffmpeg 的 `Duration:` 行要能直接转成秒，读不出时要老实给 None。
    #[test]
    fn parses_ffmpeg_duration_line() {
        let sample = "\
[ape @ 000001f0] Input #0, ape, from 'zhang.ape':
  Duration: 00:04:18.33, start: 0.000000, bitrate: 877 kb/s
";
        let d = parse_ffmpeg_duration(sample).expect("应该能解析");
        assert!((d - 258.33).abs() < 0.01, "实际 {d}");

        // 超过一小时的整轨
        let long = "  Duration: 01:02:03.50, start: 0.000000, bitrate: 320 kb/s\n";
        assert!((parse_ffmpeg_duration(long).unwrap() - 3723.5).abs() < 0.01);

        // 流式输入常见 N/A
        assert!(parse_ffmpeg_duration("  Duration: N/A, start: 0.000000, bitrate: 128 kb/s\n").is_none());
        // 没有 Duration 行
        assert!(parse_ffmpeg_duration("Stream #0:0: Audio: ape\n").is_none());
        // 0 秒文件不算有效时长
        assert!(parse_ffmpeg_duration("  Duration: 00:00:00.00, start: 0.0\n").is_none());
    }

    /// 只有「http(s) 地址 + 记着插件出处」的条目才需要回插件重解析。
    #[test]
    fn online_entry_detection() {
        let mut e = audcore::Entry {
            path: PathBuf::from("https://cdn.example.com/a.m4a"),
            ..Default::default()
        };
        assert!(!is_online_entry(&e), "没有出处不算在线条目");

        e.plugin = Some("85听书网".into());
        e.item = Some(serde_json::json!({"id": "1"}));
        assert!(is_online_entry(&e));

        e.path = PathBuf::from("/music/a.mp3");
        assert!(!is_online_entry(&e), "本地文件不需要重解析");
    }

    fn bare_engine(resolver: Arc<Mutex<Option<MediaResolver>>>) -> Engine {
        let (_tx, rx) = channel();
        Engine::new(
            rx,
            Arc::new(Mutex::new(Playlist::default())),
            Arc::new(Mutex::new(PlaybackState::default())),
            Arc::new(EqSettings::new(vec![0.0; 10], false)),
            Arc::new(Mutex::new(SpectrumBuffer::default())),
            resolver,
        )
    }

    /// 装了 resolver 之后，在线条目能换到新地址；解析失败沿用旧地址。
    #[test]
    fn resolver_refreshes_online_url() {
        let slot: Arc<Mutex<Option<MediaResolver>>> = Arc::new(Mutex::new(None));
        let engine = bare_engine(slot.clone());

        let mut e = audcore::Entry {
            path: PathBuf::from("https://cdn.example.com/old.m4a"),
            plugin: Some("测试插件".into()),
            item: Some(serde_json::json!({"id": "1"})),
            ..Default::default()
        };
        // 还没注入 resolver：不刷新
        assert!(engine.fresh_online_url(&e).is_none());

        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(|entry: &audcore::Entry| {
            assert_eq!(entry.plugin.as_deref(), Some("测试插件"));
            Some("https://cdn.example.com/new.m4a".to_string())
        }));
        assert_eq!(
            engine.fresh_online_url(&e).as_deref(),
            Some("https://cdn.example.com/new.m4a")
        );

        // 插件给空串 = 解析失败，返回 None 让调用方沿用旧地址
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(|_: &audcore::Entry| Some(String::new())));
        assert!(engine.fresh_online_url(&e).is_none());

        // 本地文件根本不会去问插件
        e.path = PathBuf::from("/music/a.mp3");
        assert!(engine.fresh_online_url(&e).is_none());
    }

    /// 安装流程里「只抽出 bin/ffmpeg.exe」这一步要能正确解包。
    #[test]
    fn extracts_ffmpeg_from_zip() {
        use std::io::Write;
        let dir = std::env::temp_dir().join("audacious-rs-ziptest");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("a.zip");
        {
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            w.start_file("ffmpeg-master-latest-win64-gpl/bin/ffmpeg.exe", opts).unwrap();
            w.write_all(b"fake-ffmpeg").unwrap();
            w.start_file("ffmpeg-master-latest-win64-gpl/bin/ffprobe.exe", opts).unwrap();
            w.write_all(b"fake-probe").unwrap();
            w.finish().unwrap();
        }
        let out = dir.join("ffmpeg.exe");
        extract_ffmpeg(&zip_path, &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"fake-ffmpeg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 造一个 2 秒的 44.1k 立体声正弦 wav 到临时目录。
    fn make_wav(dir: &Path, name: &str, seconds: u32) -> PathBuf {
        let path = dir.join(name);
        let rate = 44100u32;
        let channels = 2u16;
        let frames = rate * seconds;
        let mut bytes = Vec::new();
        // RIFF header
        bytes.extend_from_slice(b"RIFF");
        let data_len = frames * channels as u32 * 2;
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&channels.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        bytes.extend_from_slice(&(channels * 2).to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for _ in 0..frames {
            let s = 8000i16;
            bytes.extend_from_slice(&s.to_le_bytes());
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(&path, bytes).expect("写测试 wav");
        path
    }

    #[test]
    fn null_player_advances_and_finishes() {
        let dir = std::env::temp_dir().join("audacious-null-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_wav(&dir, "tone.wav", 1);
        let spectrum = Arc::new(Mutex::new(SpectrumBuffer::default()));
        let mut player = NullPlayer::start(path, None, spectrum).expect("null player");
        std::thread::sleep(Duration::from_millis(300));
        let pos = player.position();
        assert!(pos > 0.05, "position should advance, got {pos}");
        assert!(!player.finished());
        player.stop();
    }

    #[test]
    fn null_player_honours_range_and_finishes_at_end() {
        // 2 秒素材里取 [0.2, 0.6)：位置从 0 附近起，0.6 秒之内必须放完，
        // 而且不能放到 2 秒（否则说明区间没生效，整文件被当一轨）。
        let dir = std::env::temp_dir().join("audacious-null-range");
        std::fs::create_dir_all(&dir).unwrap();
        let path = make_wav(&dir, "range.wav", 2);
        let spectrum = Arc::new(Mutex::new(SpectrumBuffer::default()));
        let mut player = NullPlayer::start(path, Some((0.2, Some(0.6))), spectrum).expect("null player");
        std::thread::sleep(Duration::from_millis(200));
        let pos = player.position();
        assert!(pos < 0.5, "0.2 秒内不该超过区间长度 0.4，实际 {pos}");
        assert!(pos > 0.05, "位置应该在动，实际 {pos}");
        player.stop();
    }

    /// 预热队列不丢请求：同一路径排两次只留一个，已有缓存和不需要 ffmpeg 的跳过。
    #[test]
    fn warm_enqueue_dedups_and_filters() {
        let dir = std::env::temp_dir().join("audacious-warm-enqueue");
        std::fs::create_dir_all(&dir).unwrap();
        let ape = dir.join("a.ape");
        let wv = dir.join("b.wv");
        let flac = dir.join("c.flac");
        std::fs::write(&ape, b"x").unwrap();
        std::fs::write(&wv, b"x").unwrap();
        std::fs::write(&flac, b"x").unwrap();

        let mut q: VecDeque<PathBuf> = VecDeque::new();
        // 第一条入口先排一批
        let first = warm_enqueue(vec![ape.clone(), flac.clone()], &mut q);
        assert_eq!(first.len(), 1, "flac 不需要 ffmpeg，应该被过滤");
        assert_eq!(first[0], ape);
        // 第二条入口又带同一批（大目录两条入口连着来）：不能重复排队
        let second = warm_enqueue(vec![ape.clone(), wv.clone(), dir.join("nope.ape")], &mut q);
        assert_eq!(second, vec![wv.clone()], "只该新增 wv，ape 已排队，缺失文件丢掉");
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop_front().unwrap(), ape);
        assert_eq!(q.pop_front().unwrap(), wv);
    }

    /// 容量上限按 LRU 淘汰：先删最久没用的，删到够用就停，不超额删。
    #[test]
    fn plan_evictions_drops_oldest_until_under_limit() {
        use std::time::{Duration, UNIX_EPOCH};
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let f = |name: &str, mb: u64, age: u64| {
            (
                PathBuf::from(format!("/cache/{name}.flac")),
                mb * 1_048_576,
                t0 + Duration::from_secs(age * 60),
            )
        };
        // 4 个各 10MB，上限 25MB：删最旧的 2 个正好 20MB
        let files = vec![f("b", 10, 2), f("a", 10, 0), f("d", 10, 9), f("c", 10, 5)];
        let victims = plan_evictions(files.clone(), 25 * 1_048_576);
        assert_eq!(
            victims,
            vec![PathBuf::from("/cache/a.flac"), PathBuf::from("/cache/b.flac")],
            "只该删最旧的两个"
        );
        // 总量刚好等于上限：不删
        assert!(plan_evictions(files.clone(), 40 * 1_048_576).is_empty());
        // 上限够大：不删
        assert!(plan_evictions(files.clone(), 1_024 * 1_048_576).is_empty());
        // 单个文件就超上限：也要留着（最新的那份是刚转完的）
        let solo = vec![f("only", 300, 0)];
        assert!(plan_evictions(solo, 8 * 1_048_576).is_empty());
    }

    /// 删曲目时撤预热：只摘列表里删掉的那些，别的照留。
    #[test]
    fn forget_from_queue_drops_only_given_paths() {
        let mk = |n: &str| PathBuf::from(format!("/m/{n}.wv"));
        let mut q: VecDeque<PathBuf> = [mk("a"), mk("b"), mk("c")]
            .into_iter()
            .collect();
        // b 在、z 不在：只算摘掉 1 条
        assert_eq!(forget_from_queue(&mut q, &[mk("b"), mk("z")]), 1);
        assert_eq!(q.iter().cloned().collect::<Vec<_>>(), vec![mk("a"), mk("c")]);
        // 都没排队：返回 0，不动队列
        assert_eq!(forget_from_queue(&mut q, &[mk("b")]), 0);
        assert_eq!(q.len(), 2);
        // 空输入：快速返回
        assert_eq!(forget_from_queue(&mut q, &[]), 0);
        assert_eq!(q.len(), 2);
    }

    /// 失败记录：新的排最前，超过上限把最老的挤掉（UI 只留最近 20 条）。
    #[test]
    fn push_failure_keeps_newest_and_caps() {
        let mk = |n: u64| TranscodeFailure {
            file: format!("f{n}.ape"),
            path: format!("/x/f{n}.ape"),
            exit: Some(-22),
            reason: "Invalid argument".into(),
            at: n,
        };
        let mut list: Vec<TranscodeFailure> = Vec::new();
        for n in 1..=5 {
            push_failure(&mut list, mk(n), 3);
        }
        assert_eq!(list.len(), 3, "上限 3 条");
        assert_eq!(list[0].file, "f5.ape", "最新的在最前");
        assert_eq!(list[2].file, "f3.ape", "最老的被挤掉");
        assert!(list.iter().all(|f| f.file != "f1.ape" && f.file != "f2.ape"));
    }

    /// 输出停滞：位置 3 秒没动才算，走了 1 毫秒都不算；真在推进就永远不触发。
    #[test]
    fn stall_detects_frozen_position() {
        let limit = Duration::from_secs(3);
        // 真机实测卡住的读数：0.004988662 秒，反复读都一样
        assert!(stall_should_fallback(
            0.004988662,
            0.004988662,
            Duration::from_millis(3100),
            limit
        ));
        assert!(!stall_should_fallback(
            0.004988662,
            0.004988662,
            Duration::from_millis(500),
            limit
        ));
        // 正常播放：位置在往前爬，不触发
        assert!(!stall_should_fallback(12.5, 12.4, Duration::from_secs(30), limit));
        // 刚起播的哨兵值（-1.0）不算停滞
        assert!(!stall_should_fallback(0.0, -1.0, Duration::from_secs(30), limit));
    }
}
