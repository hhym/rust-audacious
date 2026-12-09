//! 无缝（gapless）验收：两首之间**不允许 flush**，也不允许丢/补样本。
//!
//! 为什么单独测：`WavSink` 的 flush 只是刷文件缓冲，加不加都不会改变字节，
//! 所以"拼接 wav 逐字节相等"证明不了无缝。真正会漏的是
//! `CpalSink::flush`——它会等设备把缓冲抽干，抽干那一刻设备只能输出静音。
//! 这里用记账 Sink 直接数 flush 次数，把"引擎有没有在两首之间抽干缓冲"变成可断言的事实。

use ddb_abi::WaveFormat;
use ddb_engine::{DecodeError, Decoder, Engine, Event, Sink};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Sine {
    fmt: WaveFormat,
    total: u64,
    pos: u64,
}

impl Sine {
    fn new(rate: u32, frames: u64) -> Self {
        let fmt = WaveFormat { bps: 32, channels: 2, samplerate: rate as i32, channelmask: 3, is_float: 1, flags: 0 };
        Self { fmt, total: frames, pos: 0 }
    }
}

impl Decoder for Sine {
    fn format(&self) -> WaveFormat {
        self.fmt
    }
    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let ch = self.fmt.channels as usize;
        let frames = (out.len() / ch).min((self.total - self.pos) as usize);
        for i in 0..frames * ch {
            out[i] = 0.25;
        }
        self.pos += frames as u64;
        Ok(frames)
    }
    fn seek(&mut self, s: f64) -> Result<(), DecodeError> {
        self.pos = ((s * self.fmt.samplerate as f64) as u64).min(self.total);
        Ok(())
    }
    fn position(&self) -> f64 {
        self.pos as f64 / self.fmt.samplerate as f64
    }
    fn title(&self) -> String {
        format!("sine{}", self.fmt.samplerate)
    }
}

struct Recorder {
    fmt: WaveFormat,
    samples: Arc<AtomicUsize>,
    flushes: Arc<AtomicUsize>,
}

impl Sink for Recorder {
    fn format(&self) -> WaveFormat {
        self.fmt
    }
    fn write(&mut self, s: &[f32]) -> std::io::Result<()> {
        self.samples.fetch_add(s.len(), Ordering::Relaxed);
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

fn drive(mut engine: Engine, want_finished: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut done = 0;
    while std::time::Instant::now() < deadline && done < want_finished {
        match engine.poll_event() {
            Some(Event::Finished { .. }) => done += 1,
            Some(Event::Error { message }) => panic!("引擎报错: {message}"),
            Some(_) => {}
            None => std::thread::sleep(std::time::Duration::from_millis(2)),
        }
    }
    assert_eq!(done, want_finished, "没有播完全部曲目");
    engine.shutdown();
}

const FMT: WaveFormat = WaveFormat { bps: 32, channels: 2, samplerate: 48000, channelmask: 3, is_float: 1, flags: 0 };

/// 手工管链（`spawn`）时，引擎每首结束都会 flush —— 这是旧行为，也是空隙的来源。
#[test]
fn manual_engine_flushes_between_tracks() {
    let samples = Arc::new(AtomicUsize::new(0));
    let flushes = Arc::new(AtomicUsize::new(0));
    let sink = Recorder { fmt: FMT, samples: samples.clone(), flushes: flushes.clone() };
    let engine = Engine::spawn(Box::new(sink));
    engine.enqueue(Box::new(Sine::new(48000, 2400)));
    engine.enqueue(Box::new(Sine::new(48000, 2400)));
    drive(engine, 2);
    // 曲1结束 1 次 + 曲2结束 1 次 + shutdown 1 次 = 3
    assert_eq!(flushes.load(Ordering::Relaxed), 3, "旧路径应当每首结束都 flush");
    assert_eq!(samples.load(Ordering::Relaxed), 2 * 2400 * 2);
}

/// `spawn_adapted`：队列里还有下一首时不 flush，只有整条队列播完才抽干。
#[test]
fn adapted_engine_does_not_flush_between_tracks() {
    let samples = Arc::new(AtomicUsize::new(0));
    let flushes = Arc::new(AtomicUsize::new(0));
    let vol = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
    let sink = Recorder { fmt: FMT, samples: samples.clone(), flushes: flushes.clone() };
    let engine = Engine::spawn_adapted(Box::new(sink), vol);
    engine.enqueue(Box::new(Sine::new(48000, 2400)));
    engine.enqueue(Box::new(Sine::new(48000, 2400)));
    drive(engine, 2);
    // 队列结束 1 次 + shutdown 1 次；如果实现退化成每首 flush 就会是 3
    assert_eq!(flushes.load(Ordering::Relaxed), 2, "两首之间不应 flush（会听成空隙）");
    assert_eq!(samples.load(Ordering::Relaxed), 2 * 2400 * 2, "样本数必须正好等于两首之和");
}

/// 需要重采样时也不许丢样本：链在曲目交界处不变，重采样器的固有延迟只丢一次。
#[test]
fn adapted_engine_keeps_resampler_state_across_tracks() {
    let samples = Arc::new(AtomicUsize::new(0));
    let flushes = Arc::new(AtomicUsize::new(0));
    let vol = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
    let sink = Recorder { fmt: FMT, samples: samples.clone(), flushes: flushes.clone() };
    let engine = Engine::spawn_adapted(Box::new(sink), vol);
    // 两首 44100 Hz 各 22050 帧（0.5 秒）→ 输出 48000 Hz 应正好 48000 帧
    engine.enqueue(Box::new(Sine::new(44100, 22050)));
    engine.enqueue(Box::new(Sine::new(44100, 22050)));
    drive(engine, 2);
    let got = samples.load(Ordering::Relaxed) / 2;
    assert_eq!(got, 48000, "重采样后总帧数应精确等于 1.0 秒 × 48000，不得因切曲丢掉群延迟");
}

/// 格式变了（采样率不同）就必须重建链，不能让旧链继续跑错的采样率。
#[test]
fn adapted_engine_rebuilds_chain_on_format_change() {
    let samples = Arc::new(AtomicUsize::new(0));
    let flushes = Arc::new(AtomicUsize::new(0));
    let vol = Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
    let sink = Recorder { fmt: FMT, samples: samples.clone(), flushes: flushes.clone() };
    let engine = Engine::spawn_adapted(Box::new(sink), vol);
    engine.enqueue(Box::new(Sine::new(48000, 4800)));
    engine.enqueue(Box::new(Sine::new(44100, 4410))); // 0.1 秒，需要重采样
    drive(engine, 2);
    let got = samples.load(Ordering::Relaxed) / 2;
    assert_eq!(got, 4800 + 4800, "第二首是 0.1 秒 44.1k，重采样后应正好 4800 帧");
    // 交界 1 次（格式不兼容，必须抽干旧链）+ 队列结束 1 次 + shutdown 1 次
    assert_eq!(flushes.load(Ordering::Relaxed), 3, "格式不兼容时允许在交界处 flush 一次");
}
