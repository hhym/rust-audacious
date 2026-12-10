//! 引擎主循环：单线程调度 + 命令通道 + 事件回流。
//!
//! 与 DeaDBeeF 的 `streamer` 线程对应，但不再有全局锁：
//! 播放列表、当前解码器、音量全部是 worker 线程独占的状态，
//! 外部只能通过 [`Engine`] 发命令。
//!
//! 两种装配方式：
//! - [`Engine::spawn`]：调用方自己 `set_chain` 管 DSP，引擎只当执行器（离线验证用）；
//! - [`Engine::spawn_adapted`]：引擎**自己**按输出设备格式为每首建链
//!   （需要时补重采样 + 共享音量），并在**队列里还有下一首且格式相容时不 flush**，
//!   于是两首之间是零样本缝隙的真正无缝（gapless）。
//!
//! 无缝为什么必须写在引擎里：`CpalSink::flush` 会等设备把缓冲抽干，
//! 抽干的瞬间设备只能输出静音——一首歌结束到下一首开始之间就有一声空隙。
//! 只在"队列空了"的时候才 flush，缝隙就没了。

use crate::decoder::{DecodeError, Decoder};
use crate::dsp::{DspChain, ResampleStage, VolumeStage};
use crate::sink::Sink;
use crate::BLOCK_FRAMES;
use ddb_abi::WaveFormat;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 最终样本回调：DSP 之后、写设备之前的每一块。
///
/// 参数是 `(交错样本, 帧数, 输出格式)`。可视化（波形/频谱）就走这条路，
/// 好处是它看到的就是"用户听到的那一版"——音量、重采样、DSP 效果全算过了。
/// 回调在引擎线程上同步执行，所以要快；慢回调会拖慢播放。
pub type TapFn = Box<dyn FnMut(&[f32], usize, &WaveFormat) + Send>;

/// 引擎向外报的事件。UI 只需要轮询 [`Engine::poll_event`]。
#[derive(Debug, Clone)]
pub enum Event {
    Started { title: String, duration: Option<f64> },
    Progress { position: f64 },
    Finished { title: String },
    Paused(bool),
    Stopped,
    Error { message: String },
}

enum Command {
    Enqueue(Box<dyn Decoder>),
    PlayNow(Box<dyn Decoder>),
    Pause(bool),
    Stop,
    /// 丢掉队列里预装的那几首（但仍继续播当前这首）。
    /// 用户在播放中途改了播放模式时要用：旧模式排的"下一首"已经不适用了。
    ClearQueue,
    Seek(f64),
    SetVolume(f32),
    SetChain(Box<DspChain>),
    SetTap(Option<TapFn>),
    Shutdown,
}

pub struct Engine {
    cmd: Sender<Command>,
    ev: Receiver<Event>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// 两个解码器的格式是否可以让同一个 DSP 链继续用。
///
/// 只看采样率与声道数：位深在引擎里统一是 f32，channelmask 不影响重采样/音量。
fn chain_compatible(a: WaveFormat, b: WaveFormat) -> bool {
    a.samplerate == b.samplerate && a.channels == b.channels
}

/// 按"源格式 → 设备格式"建一条链：需要时插入重采样，末尾挂共享音量。
fn build_chain(src: WaveFormat, out: WaveFormat, vol: &Arc<AtomicU32>) -> DspChain {
    let mut chain = DspChain::new();
    if out.samplerate != src.samplerate {
        if let Some(st) = ResampleStage::new(
            src.samplerate.max(1) as u32,
            out.samplerate.max(1) as u32,
            src.channels.max(1) as usize,
            1024,
        ) {
            chain.push(Box::new(st));
        }
    }
    let mut vs = VolumeStage::with_handle(vol.clone());
    vs.set_ramp_ms(20.0, out.samplerate.max(1) as u32);
    chain.push(Box::new(vs));
    chain
}

impl Engine {
    /// 不接管 DSP 链：调用方用 [`Engine::set_chain`] 自己装配。
    pub fn spawn(sink: Box<dyn Sink>) -> Self {
        Self::spawn_inner(sink, None)
    }

    /// 引擎自己按设备格式建链，音量走共享句柄（切曲不丢）。
    pub fn spawn_adapted(sink: Box<dyn Sink>, volume: Arc<AtomicU32>) -> Self {
        Self::spawn_inner(sink, Some(volume))
    }

    fn spawn_inner(mut sink: Box<dyn Sink>, auto_vol: Option<Arc<AtomicU32>>) -> Self {
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let (ev_tx, ev_rx) = channel::<Event>();
        let out_fmt = sink.format();

        let join = std::thread::Builder::new()
            .name("ddb-engine".into())
            .spawn(move || {
                let ev_panic = ev_tx.clone();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut queue: VecDeque<Box<dyn Decoder>> = VecDeque::new();
                    let mut current: Option<Box<dyn Decoder>> = None;
                    let mut paused = false;
                    let mut volume: f32 = 1.0;
                    let mut chain: Option<Box<DspChain>> = None;
                    // 当前链是按哪个源格式建的；`None` 表示链不是引擎建的
                    let mut chain_src: Option<WaveFormat> = None;
                    let mut last_report = Instant::now();
                    let mut buf: Vec<f32> = Vec::new();
                    let mut tap: Option<TapFn> = None;

                    // 取一首新曲子：自动模式下按格式决定"沿用还是重建"链。
                    // 沿用（而不是每首重建）是无缝的关键：重采样器里未凑满一块的
                    // 样本、开头固有延迟都已经处理过，重建会把它们丢掉。
                    macro_rules! adopt {
                        ($d:expr) => {{
                            let d: &Box<dyn Decoder> = &$d;
                            if let Some(vol) = auto_vol.as_ref() {
                                let src = d.format();
                                let keep = chain.is_some()
                                    && chain_src
                                        .map(|s| chain_compatible(s, src))
                                        .unwrap_or(false);
                                if !keep {
                                    chain = Some(Box::new(build_chain(src, out_fmt, vol)));
                                }
                                chain_src = Some(src);
                            }
                            let _ = ev_tx.send(Event::Started {
                                title: d.title(),
                                duration: d.duration(),
                            });
                        }};
                    }

                    'outer: loop {
                        // 1. 处理命令
                        loop {
                            let c = if current.is_some() && !paused {
                                cmd_rx.try_recv().ok()
                            } else {
                                match cmd_rx.recv_timeout(Duration::from_millis(20)) {
                                    Ok(c) => Some(c),
                                    Err(_) => None,
                                }
                            };
                            let Some(c) = c else { break };
                            match c {
                                Command::Enqueue(d) => queue.push_back(d),
                                Command::PlayNow(d) => {
                                    queue.clear();
                                    current = Some(d);
                                    paused = false;
                                    chain_src = None;
                                    adopt!(current.as_ref().unwrap());
                                }
                                Command::Pause(p) => {
                                    paused = p;
                                    let _ = ev_tx.send(Event::Paused(p));
                                }
                                Command::Stop => {
                                    current = None;
                                    queue.clear();
                                    let _ = sink.flush();
                                    let _ = ev_tx.send(Event::Stopped);
                                }
                                Command::ClearQueue => queue.clear(),
                                Command::Seek(sec) => {
                                    if let Some(d) = current.as_mut() {
                                        if let Err(e) = d.seek(sec) {
                                            let _ = ev_tx.send(Event::Error { message: e.to_string() });
                                        }
                                    }
                                }
                                Command::SetVolume(v) => {
                                    volume = v.clamp(0.0, 4.0);
                                    if let Some(vol) = auto_vol.as_ref() {
                                        vol.store(volume.to_bits(), Ordering::Relaxed);
                                    }
                                }
                                Command::SetChain(c) => chain = Some(c),
                                Command::SetTap(t) => tap = t,
                                Command::Shutdown => {
                                    let _ = sink.flush();
                                    break 'outer;
                                }
                            }
                        }

                        // 2. 没有当前曲目：尝试从队列取
                        if current.is_none() {
                            if let Some(d) = queue.pop_front() {
                                current = Some(d);
                                paused = false;
                                adopt!(current.as_ref().unwrap());
                            }
                            continue;
                        }

                        if paused {
                            continue;
                        }

                        // 3. 解码一块 → 音量 → 输出
                        let d = current.as_mut().unwrap();
                        let ch = d.format().channels.max(1) as usize;
                        buf.resize(BLOCK_FRAMES * ch, 0.0);
                        match d.read(&mut buf) {
                            Ok(0) => {
                                let title = d.title();
                                let src = d.format();
                                // 队列里下一首如果格式相容，链整体沿用：不 flush、不丢
                                // 重采样器状态，两首之间一个样本都不多不少。
                                let seamless = auto_vol.is_some()
                                    && queue.front().map_or(false, |n| {
                                        chain_src
                                            .map(|s| chain_compatible(s, n.format()))
                                            .unwrap_or(false)
                                    });
                                if !seamless {
                                    // 流结束：DSP 链里可能还压着数据（重采样器的尾巴），
                                    // 先抽干再收尾。
                                    if let Some(c) = chain.as_mut() {
                                        let mut f = src;
                                        let tail = c.flush(&mut f);
                                        if !tail.is_empty() {
                                            let _ = sink.write(&tail);
                                        }
                                    }
                                    let _ = sink.flush();
                                }
                                let _ = ev_tx.send(Event::Finished { title });
                                current = None;
                            }
                            Ok(frames) => {
                                // 解码 → DSP 链 → 输出。音量默认由链里的 VolumeStage 负责，
                                // 没有链时退回主循环里那个简单乘法（保持旧行为）。
                                let mut fmt = d.format();
                                buf.truncate(frames * ch);
                                let out_frames = match chain.as_mut() {
                                    Some(c) => c.process(&mut buf, frames, &mut fmt),
                                    None => {
                                        if (volume - 1.0).abs() > f32::EPSILON {
                                            for s in buf.iter_mut() {
                                                *s *= volume;
                                            }
                                        }
                                        frames
                                    }
                                };
                                if out_frames == 0 {
                                    continue;
                                }
                                let out_ch = fmt.channels.max(1) as usize;
                                if out_ch != ch {
                                    // 本里程碑不支持运行中改声道数：WavSink/CpalSink 的格式是建流时定死的。
                                    // 真实 deadbeef 在这里会重建输出流，留作后续。
                                    let _ = ev_tx.send(Event::Error { message: format!("DSP 改了声道数 {ch} → {out_ch}，暂不支持") });
                                    current = None;
                                    continue;
                                }
                                // 可视化取样点：**写设备之前**。放在这里而不是写之后，
                                // 是为了"听到的"和"看到的"是同一块；写失败时也就不给假数据。
                                if let Some(t) = tap.as_mut() {
                                    t(&buf[..out_frames * out_ch], out_frames, &fmt);
                                }
                                if let Err(e) = sink.write(&buf[..out_frames * out_ch]) {
                                    let _ = ev_tx.send(Event::Error { message: e.to_string() });
                                    current = None;
                                    continue;
                                }
                                if last_report.elapsed() >= Duration::from_millis(200) {
                                    last_report = Instant::now();
                                    let _ = ev_tx.send(Event::Progress { position: d.position() });
                                }
                            }
                            Err(DecodeError::EndOfStream) => {
                                let title = d.title();
                                let _ = ev_tx.send(Event::Finished { title });
                                current = None;
                            }
                            Err(e) => {
                                let _ = ev_tx.send(Event::Error { message: e.to_string() });
                                current = None;
                            }
                        }
                    }
                }));
                if r.is_err() {
                    // 解码器是最容易 panic 的地方（第三方容器/插件），
                    // 让引擎线程崩掉时必须把错误报出去，而不是让调用方永远等事件。
                    let _ = ev_panic.send(Event::Error { message: "引擎线程 panic".into() });
                }
            })
            .expect("engine thread");

        Self { cmd: cmd_tx, ev: ev_rx, join: Some(join) }
    }

    pub fn enqueue(&self, d: Box<dyn Decoder>) {
        let _ = self.cmd.send(Command::Enqueue(d));
    }

    pub fn play_now(&self, d: Box<dyn Decoder>) {
        let _ = self.cmd.send(Command::PlayNow(d));
    }

    pub fn pause(&self, p: bool) {
        let _ = self.cmd.send(Command::Pause(p));
    }

    pub fn stop(&self) {
        let _ = self.cmd.send(Command::Stop);
    }

    /// 清掉预装的队列，当前曲目照播。改播放模式后重新排"下一首"之前调一次。
    pub fn clear_queue(&self) {
        let _ = self.cmd.send(Command::ClearQueue);
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.cmd.send(Command::Seek(seconds));
    }

    pub fn set_volume(&self, v: f32) {
        let _ = self.cmd.send(Command::SetVolume(v));
    }

    /// 装/卸最终样本回调（可视化用）。传 `None` 卸掉。
    ///
    /// 回调不随切曲重置：它是"输出总线上的一只耳朵"，与当前播哪首无关。
    pub fn set_tap(&self, tap: Option<TapFn>) {
        let _ = self.cmd.send(Command::SetTap(tap));
    }

    /// 装载 DSP 链（替换现有链）。
    pub fn set_chain(&self, chain: DspChain) {
        let _ = self.cmd.send(Command::SetChain(Box::new(chain)));
    }

    pub fn poll_event(&self) -> Option<Event> {
        self.ev.try_recv().ok()
    }

    /// 阻塞等待引擎结束（播放到尾部 + shutdown 之后）。
    pub fn shutdown(&mut self) {
        let _ = self.cmd.send(Command::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.shutdown();
        }
    }
}
