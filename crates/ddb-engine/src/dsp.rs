//! DSP 链：解码之后、输出之前的一段可插拔处理。
//!
//! 与 DeaDBeeF 的 `DB_dsp_t` 保持同样的语义：
//! - 样本是**交错 f32**，范围约定 [-1, 1]；
//! - 处理函数返回输出的帧数，允许与输入不同（升降采样）；
//! - 插件可以改 `fmt`（声道数、采样率、channelmask）；
//! - `ratio` 用于告知下游"处理前后时长比"，默认 1.0。
//!
//! 区别在于 Rust 侧把它拆成 trait，C 插件由 `ddb-host` 包一层适配器，
//! 引擎本身不认识 `DB_dsp_t`，也就不会有 `deny(unsafe_code)` 的例外。

use ddb_abi::WaveFormat;
use rubato::Resampler as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// 一级 DSP。`process` 就地处理 `buf[..frames * ch]`，返回输出帧数。
pub trait DspStage: Send {
    fn name(&self) -> String;

    fn process(&mut self, buf: &mut Vec<f32>, frames: usize, fmt: &mut WaveFormat) -> usize;

    /// 当前参数下是否等价于直通（对应 C 的 `can_bypass`）。用于跳过整条链。
    fn can_bypass(&mut self, _fmt: &WaveFormat) -> bool {
        false
    }

    fn reset(&mut self) {}

    /// 流结束时把内部残留（重采样器的尾巴）吐出来。
    ///
    /// 默认实现是**原样放过**（返回 `buf` 里现有的帧数），而不是清空：
    /// 链是先 flush 第一级、再把结果喂给第二级，像 VolumeStage 这种没有残留的级
    /// 如果把上游的尾巴吞成 0，重采样器辛苦抽出来的最后几百帧就白丢了
    /// ——每首歌结尾少 10 ms 就是这么来的。
    fn flush(&mut self, buf: &mut Vec<f32>, fmt: &mut WaveFormat) -> usize {
        buf.len() / fmt.channels.max(1) as usize
    }
}

/// 顺序执行的 DSP 链。
#[derive(Default)]
pub struct DspChain {
    stages: Vec<Box<dyn DspStage>>,
}

impl DspChain {
    pub fn new() -> Self {
        Self { stages: Vec::new() }
    }

    pub fn push(&mut self, s: Box<dyn DspStage>) {
        self.stages.push(s);
    }

    pub fn len(&self) -> usize {
        self.stages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.stages.iter().map(|s| s.name()).collect()
    }

    /// 依次过每一级。任何一级不可旁路就必须真的跑一遍。
    pub fn process(&mut self, buf: &mut Vec<f32>, mut frames: usize, fmt: &mut WaveFormat) -> usize {
        for s in self.stages.iter_mut() {
            if s.can_bypass(fmt) {
                continue;
            }
            frames = s.process(buf, frames, fmt);
            if frames == 0 {
                break;
            }
        }
        frames
    }

    pub fn reset(&mut self) {
        for s in self.stages.iter_mut() {
            s.reset();
        }
    }

    /// 依次 flush：前一级吐出来的数据要喂给后一级，所以只能一级一级传。
    pub fn flush(&mut self, fmt: &mut WaveFormat) -> Vec<f32> {
        let mut out = Vec::new();
        for s in self.stages.iter_mut() {
            let mut buf = out;
            let n = s.flush(&mut buf, fmt);
            out = buf;
            out.truncate(n * fmt.channels.max(1) as usize);
        }
        out
    }
}

// ------------------------------------------------------------------ 音量

/// 音量控制。增益变化做**线性斜坡**（默认 20ms），避免拖动音量条时的咔哒声。
///
/// C 版是在 streamer 里对整块样本乘一个系数，改音量瞬间跳到新值——块边界上就是
/// 一个台阶，听感是"啪"的一下。这里把台阶摊到若干帧里。
pub struct VolumeStage {
    target: Arc<AtomicU32>,
    current: f32,
    /// 每帧的变化量上限（1.0 表示 0→1 需要 1/sample_rate 秒）
    ramp_per_frame: f32,
}

impl VolumeStage {
    pub fn new(initial: f32) -> Self {
        Self { target: Arc::new(AtomicU32::new(initial.to_bits())), current: initial, ramp_per_frame: 0.0 }
    }

    /// 电平不变、瞬时生效的音量级（测试与离线渲染用）。
    pub fn fixed(gain: f32) -> Self {
        Self { target: Arc::new(AtomicU32::new(gain.to_bits())), current: gain, ramp_per_frame: 1.0 }
    }

    /// 用一个外部句柄构造。
    ///
    /// 连续播放多首时，每首都要往链里塞一个新的 `VolumeStage`；如果每个都自带句柄，
    /// UI 调整的音量只会对当前这首生效，切到下一首又回到初值。复用同一个 `Arc` 才不会。
    pub fn with_handle(target: Arc<AtomicU32>) -> Self {
        let cur = f32::from_bits(target.load(Ordering::Relaxed));
        Self { target, current: cur, ramp_per_frame: 0.0 }
    }

    /// 共享句柄：UI 线程写入，音频线程读取。
    pub fn handle(&self) -> Arc<AtomicU32> {
        self.target.clone()
    }

    /// 设置斜坡时长；`0` 表示瞬时生效。
    pub fn set_ramp_ms(&mut self, ms: f32, sample_rate: u32) {
        self.ramp_per_frame = if ms <= 0.0 { 1.0 } else { 1.0 / (ms * 0.001 * sample_rate as f32) };
    }
}

impl DspStage for VolumeStage {
    fn name(&self) -> String {
        "volume".into()
    }

    fn can_bypass(&mut self, _fmt: &WaveFormat) -> bool {
        let t = f32::from_bits(self.target.load(Ordering::Relaxed));
        (t - 1.0).abs() < f32::EPSILON && (self.current - 1.0).abs() < f32::EPSILON
    }

    fn process(&mut self, buf: &mut Vec<f32>, frames: usize, fmt: &mut WaveFormat) -> usize {
        let ch = fmt.channels.max(1) as usize;
        let n = (frames * ch).min(buf.len());
        let target = f32::from_bits(self.target.load(Ordering::Relaxed)).clamp(0.0, 4.0);

        if self.ramp_per_frame >= 1.0 {
            // 瞬时：整块一个系数
            self.current = target;
            if (target - 1.0).abs() > f32::EPSILON {
                for s in &mut buf[..n] {
                    *s *= target;
                }
            }
            return frames;
        }

        let step = self.ramp_per_frame;
        let mut g = self.current;
        for frame in buf[..n].chunks_mut(ch) {
            if (g - target).abs() <= step {
                g = target;
            } else {
                g += step * (target - g).signum();
            }
            for s in frame.iter_mut() {
                *s *= g;
            }
        }
        self.current = g;
        frames
    }

    fn reset(&mut self) {
        self.current = f32::from_bits(self.target.load(Ordering::Relaxed));
    }
}

// --------------------------------------------------------------- ReplayGain

/// ReplayGain：把 dB 增益换成线性系数后乘上去。
///
/// 真实播放器还要处理 peak 限制（避免削波），这里保留最简单的形式：
/// 超过 `limit` 的增益被夹住，并把"被夹过"这件事记下来供上层提示。
pub struct ReplayGainStage {
    gain_db: f32,
    preamp_db: f32,
    limit: f32,
}

impl ReplayGainStage {
    pub fn new(gain_db: f32) -> Self {
        Self { gain_db, preamp_db: 0.0, limit: 4.0 }
    }

    pub fn with_preamp(mut self, preamp_db: f32) -> Self {
        self.preamp_db = preamp_db;
        self
    }

    pub fn linear(&self) -> f32 {
        let db = self.gain_db + self.preamp_db;
        10f32.powf(db / 20.0).clamp(0.0, self.limit)
    }
}

impl DspStage for ReplayGainStage {
    fn name(&self) -> String {
        format!("replaygain({:+.1} dB)", self.gain_db + self.preamp_db)
    }

    fn can_bypass(&mut self, _fmt: &WaveFormat) -> bool {
        (self.linear() - 1.0).abs() < 1e-6
    }

    fn process(&mut self, buf: &mut Vec<f32>, frames: usize, fmt: &mut WaveFormat) -> usize {
        let ch = fmt.channels.max(1) as usize;
        let n = (frames * ch).min(buf.len());
        let g = self.linear();
        for s in &mut buf[..n] {
            *s *= g;
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_handle_is_shared_across_stages() {
        // 连续播放时每首新建一个 stage，但必须共用同一个句柄：
        // 调音量后下一首不能回到 100%。
        let h = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let mut a = VolumeStage::with_handle(h.clone());
        let mut b = VolumeStage::with_handle(h.clone());
        a.set_ramp_ms(0.0, 44100);
        b.set_ramp_ms(0.0, 44100);
        h.store(0.5f32.to_bits(), Ordering::Relaxed);
        let f = fmt(1);
        let mut buf = vec![1.0f32; 4];
        a.process(&mut buf, 4, &mut f.clone());
        assert!((buf[0] - 0.5).abs() < 1e-6, "第一个 stage 应读到新音量");
        let mut buf2 = vec![1.0f32; 4];
        b.process(&mut buf2, 4, &mut f.clone());
        assert!((buf2[0] - 0.5).abs() < 1e-6, "新建的 stage 应沿用同一个音量");
    }

    fn fmt(ch: i32) -> WaveFormat {
        WaveFormat { bps: 32, channels: ch, samplerate: 44100, channelmask: 0, is_float: 1, flags: 0 }
    }

    #[test]
    fn fixed_gain_scales_every_sample() {
        let mut chain = DspChain::new();
        chain.push(Box::new(VolumeStage::fixed(0.5)));
        let mut buf: Vec<f32> = (0..200).map(|i| (i as f32 / 100.0) - 1.0).collect();
        let mut f = fmt(2);
        let n = chain.process(&mut buf, 100, &mut f);
        assert_eq!(n, 100);
        assert!((buf[0] + 0.5).abs() < 1e-6);
        assert!((buf[150] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn volume_ramp_reaches_target_without_jump() {
        let mut stage = VolumeStage::new(1.0);
        stage.handle().store(0.0f32.to_bits(), Ordering::Relaxed); // 目标：静音
        stage.set_ramp_ms(10.0, 1000); // 每帧 0.1
        let mut f = fmt(1);
        let mut buf = vec![1.0f32; 5];
        stage.process(&mut buf, 5, &mut f);
        // 1.0 → 0.9 → 0.8 → ...，而不是直接 0
        assert!((buf[0] - 0.9).abs() < 1e-5);
        assert!((buf[4] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn replaygain_db_to_linear() {
        let g = ReplayGainStage::new(-6.0206);
        assert!((g.linear() - 0.5).abs() < 1e-3);
        let mut g = ReplayGainStage::new(0.0);
        assert!(g.can_bypass(&fmt(2)));
    }

    #[test]
    fn resample_preserves_length_and_level() {
        // 44.1k → 48k 的 440Hz 正弦，1 秒
        let in_rate = 44100u32;
        let frames_in = in_rate as usize;
        let mut src: Vec<f32> = (0..frames_in)
            .flat_map(|i| {
                let v = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / in_rate as f32).sin();
                [v, v]
            })
            .collect();
        let mut f = fmt(2);
        let mut stage = ResampleStage::new(in_rate, 48000, 2, 1024).expect("resampler");
        let mut out = Vec::new();
        // 按 1024 帧一块喂
        let mut i = 0;
        while i < frames_in {
            let n = 1024.min(frames_in - i);
            let mut blk: Vec<f32> = src[i * 2..(i + n) * 2].to_vec();
            let got = stage.process(&mut blk, n, &mut f);
            out.extend_from_slice(&blk[..got * 2]);
            i += n;
        }
        let mut tail = Vec::new();
        let got = stage.flush(&mut tail, &mut f);
        out.extend_from_slice(&tail[..got * 2]);

        assert_eq!(f.samplerate, 48000);
        let expect = (frames_in as f64 * 48000.0 / in_rate as f64).round() as usize;
        assert_eq!(out.len() / 2, expect, "输出帧数必须精确等于 in×48000/44100");

        // 丢掉两端各 1% 的边界（含滤波器起振），检查峰值与 RMS
        let mono: Vec<f32> = out.chunks(2).map(|c| c[0]).collect();
        let edge = mono.len() / 100;
        let body = &mono[edge..mono.len() - edge];
        let peak = body.iter().fold(0f32, |a, b| a.max(b.abs()));
        let rms = (body.iter().map(|x| x * x).sum::<f32>() / body.len() as f32).sqrt();
        assert!((peak - 0.5).abs() < 0.01, "峰值被改变: {peak}");
        assert!((rms - 0.3536).abs() < 0.01, "RMS 被改变: {rms}");
        src.clear();
    }

    #[test]
    fn chain_stops_when_a_stage_emits_nothing() {
        struct Mute;
        impl DspStage for Mute {
            fn name(&self) -> String {
                "mute".into()
            }
            fn process(&mut self, _b: &mut Vec<f32>, _f: usize, _fmt: &mut WaveFormat) -> usize {
                0
            }
        }
        let mut chain = DspChain::new();
        chain.push(Box::new(Mute));
        chain.push(Box::new(VolumeStage::fixed(0.5)));
        let mut buf = vec![1.0f32; 8];
        let mut f = fmt(2);
        assert_eq!(chain.process(&mut buf, 4, &mut f), 0);
    }
}
// ------------------------------------------------------------------ 重采样

/// 采样率转换：解码器给什么采样率都行，输出端要求固定采样率时由它兜底。
///
/// 用 rubato 的同步 FFT 重采样器（固定输入块），质量等同 sinc 但快得多。
/// 注意它**有启动延迟**：前几个块输出会少一点，`flush()` 会在流结束时把尾巴补齐。
pub struct ResampleStage {
    resampler: rubato::Fft<f32>,
    channels: usize,
    out_rate: u32,
    /// 还没凑够一个输入块的样本（交错）
    in_acc: Vec<f32>,
    /// 已经重采样、还没交给下游的样本（交错）
    out_acc: Vec<f32>,
    scratch_in: Vec<f32>,
    scratch_out: Vec<f32>,
    in_rate: u32,
    /// 累计喂进来的帧数 / 累计吐出去的帧数，用来把输出长度精确截到
    /// `in_frames × out_rate / in_rate`，否则重采样器补零的尾巴会多出十几毫秒静音。
    in_frames: u64,
    out_frames: u64,
    /// 同步重采样器的固有延迟（输出帧）。必须在开头丢掉，否则整条链比输入晚若干毫秒。
    skip_delay: usize,
}

impl ResampleStage {
    pub fn new(in_rate: u32, out_rate: u32, channels: usize, chunk: usize) -> Option<Self> {
        if in_rate == out_rate || channels == 0 {
            return None;
        }
        let resampler = rubato::Fft::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            chunk.max(64),
            channels,
            rubato::FixedSync::Input,
        )
        .ok()?;
        let resampler_delay = resampler.output_delay();
        Some(Self {
            resampler,
            channels,
            out_rate,
            in_acc: Vec::new(),
            out_acc: Vec::new(),
            scratch_in: Vec::new(),
            scratch_out: Vec::new(),
            in_rate,
            in_frames: 0,
            out_frames: 0,
            skip_delay: resampler_delay,
        })
    }
}

impl DspStage for ResampleStage {
    fn name(&self) -> String {
        format!("resample(→{} Hz)", self.out_rate)
    }

    fn can_bypass(&mut self, fmt: &WaveFormat) -> bool {
        fmt.samplerate as u32 == self.out_rate
    }

    fn process(&mut self, buf: &mut Vec<f32>, frames: usize, fmt: &mut WaveFormat) -> usize {
        use rubato::audioadapter_buffers::direct::InterleavedSlice;

        let ch = fmt.channels.max(1) as usize;
        if ch != self.channels {
            // 声道数在运行中变了：重建重采样器代价高，这里直接放弃转换（上游应当避免）
            return frames;
        }
        let n = (frames * ch).min(buf.len());
        self.in_acc.extend_from_slice(&buf[..n]);
        self.in_frames += (n / ch) as u64;

        loop {
            let need = self.resampler.input_frames_next();
            if self.in_acc.len() < need * ch {
                break;
            }
            self.scratch_in.clear();
            self.scratch_in.extend_from_slice(&self.in_acc[..need * ch]);
            self.in_acc.drain(..need * ch);

            let cap = self.resampler.output_frames_max();
            self.scratch_out.resize(cap * ch, 0.0);
            let inp = match InterleavedSlice::new(&self.scratch_in, ch, need) {
                Ok(a) => a,
                Err(_) => break,
            };
            let mut out = match InterleavedSlice::new_mut(&mut self.scratch_out, ch, cap) {
                Ok(a) => a,
                Err(_) => break,
            };
            match self.resampler.process_into_buffer(&inp, &mut out, None) {
                Ok((_, written)) => self.out_acc.extend_from_slice(&self.scratch_out[..written * ch]),
                Err(_) => break,
            }
        }

        buf.clear();
        buf.extend_from_slice(&self.out_acc);
        self.out_acc.clear();
        self.drop_delay(buf, ch);
        self.trim(buf, ch);
        fmt.samplerate = self.out_rate as i32;
        buf.len() / ch
    }

    fn flush(&mut self, buf: &mut Vec<f32>, fmt: &mut WaveFormat) -> usize {
        use rubato::audioadapter_buffers::direct::InterleavedSlice;
        let ch = self.channels;
        let target = (self.in_frames as f64 * self.out_rate as f64 / self.in_rate as f64).round() as u64;
        // 喂零块把内部缓冲抽干。**必须循环**：FixedSync::Input 每吃一块才吐一块，
        // 而 rubato 自己还有 `output_delay` 帧的延迟，只喂一块的话尾巴会短几百帧
        // ——听感上就是每首歌最后 10 ms 被切掉。
        let mut guard = 0;
        loop {
            // 注意：`out_acc` 里前 `skip_delay` 帧是重采样器的群延迟，稍后会被丢掉，
            // 不能算进"已经拿到多少"。算错的话抽干会提前停下，尾巴短一截。
            let buffered = (self.out_acc.len() / ch) as u64;
            let have = self.out_frames + buffered.saturating_sub(self.skip_delay as u64);
            if have >= target || guard >= 64 {
                break;
            }
            guard += 1;
            let need = self.resampler.input_frames_next();
            self.scratch_in.clear();
            if !self.in_acc.is_empty() {
                let take = self.in_acc.len().min(need * ch);
                self.scratch_in.extend_from_slice(&self.in_acc[..take]);
                self.in_acc.drain(..take);
            }
            // 不足的部分补零：这些零不记进 `in_frames`，所以不会被 trim 放行。
            self.scratch_in.resize(need * ch, 0.0);
            let cap = self.resampler.output_frames_max();
            self.scratch_out.resize(cap * ch, 0.0);
            let processed = match (
                InterleavedSlice::new(&self.scratch_in, ch, need),
                InterleavedSlice::new_mut(&mut self.scratch_out, ch, cap),
            ) {
                (Ok(inp), Ok(mut out)) => self.resampler.process_into_buffer(&inp, &mut out, None).ok(),
                _ => None,
            };
            match processed {
                Some((_, written)) if written > 0 => {
                    self.out_acc.extend_from_slice(&self.scratch_out[..written * ch]);
                }
                _ => break,
            }
        }
        buf.clear();
        buf.extend_from_slice(&self.out_acc);
        self.out_acc.clear();
        self.drop_delay(buf, ch);
        self.trim(buf, ch);
        fmt.samplerate = self.out_rate as i32;
        buf.len() / ch
    }
}

impl ResampleStage {
    /// 丢掉重采样器开头的固有延迟（只丢一次），让输出与输入在时间上对齐。
    fn drop_delay(&mut self, buf: &mut Vec<f32>, ch: usize) {
        if self.skip_delay == 0 {
            return;
        }
        let drop = self.skip_delay.min(buf.len() / ch);
        buf.drain(..drop * ch);
        self.skip_delay -= drop;
    }

    /// 把输出截到理论总长度，并记录已输出帧数。
    fn trim(&mut self, buf: &mut Vec<f32>, ch: usize) {
        let target = (self.in_frames as f64 * self.out_rate as f64 / self.in_rate as f64).round() as u64;
        let avail = (buf.len() / ch) as u64;
        let keep = avail.min(target.saturating_sub(self.out_frames));
        buf.truncate(keep as usize * ch);
        self.out_frames += keep;
    }
}
