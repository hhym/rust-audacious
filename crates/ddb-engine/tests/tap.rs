//! M40：最终样本回调（`Engine::set_tap`）的验收。
//!
//! 界面上的频谱条全靠这根管子，所以它必须证明三件事：
//!
//! 1. **位置对**：在 DSP 之后、写设备之前。证据是"tap 收到的块"与"sink 收到的块"
//!    逐样本相等——若在 DSP 之前取，音量变化时两边就会不一致；
//! 2. **看到的是用户听到的那一版**：音量调到 0.5，tap 里的峰值也必须是 0.5；
//! 3. **能卸掉**：`set_tap(None)` 之后不再被调（否则界面关掉频谱还在白烧 CPU）。

use ddb_abi::WaveFormat;
use ddb_engine::{DecodeError, Decoder, Engine, Event, Sink};
use std::sync::{Arc, Mutex};

/// 一段 1 kHz 正弦，幅度可调。48 kHz / 立体声。
struct Tone {
    fmt: WaveFormat,
    amp: f32,
    total: usize,
    pos: usize,
}

impl Tone {
    fn new(amp: f32, frames: usize) -> Self {
        Self {
            fmt: WaveFormat {
                bps: 32,
                channels: 2,
                samplerate: 48_000,
                channelmask: 3,
                is_float: 1,
                flags: 0,
            },
            amp,
            total: frames,
            pos: 0,
        }
    }
}

impl Decoder for Tone {
    fn format(&self) -> WaveFormat {
        self.fmt
    }
    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let ch = self.fmt.channels as usize;
        let frames = (out.len() / ch).min(self.total - self.pos);
        for i in 0..frames {
            let t = (self.pos + i) as f32 / 48_000.0;
            let s = self.amp * (2.0 * std::f32::consts::PI * 1000.0 * t).sin();
            out[i * ch] = s;
            out[i * ch + 1] = s;
        }
        self.pos += frames;
        Ok(frames)
    }
    fn seek(&mut self, s: f64) -> Result<(), DecodeError> {
        self.pos = ((s * 48_000.0) as usize).min(self.total);
        Ok(())
    }
    fn position(&self) -> f64 {
        self.pos as f64 / 48_000.0
    }
    fn title(&self) -> String {
        "tone".into()
    }
}

#[derive(Default)]
struct SinkLog {
    blocks: Vec<Vec<f32>>,
    flushes: usize,
}

struct LogSink {
    fmt: WaveFormat,
    log: Arc<Mutex<SinkLog>>,
}

impl Sink for LogSink {
    fn format(&self) -> WaveFormat {
        self.fmt
    }
    fn write(&mut self, s: &[f32]) -> std::io::Result<()> {
        self.log.lock().unwrap().blocks.push(s.to_vec());
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.log.lock().unwrap().flushes += 1;
        Ok(())
    }
}

fn out_fmt() -> WaveFormat {
    WaveFormat {
        bps: 32,
        channels: 2,
        samplerate: 48_000,
        channelmask: 3,
        is_float: 1,
        flags: 0,
    }
}

/// 起一个引擎，播一段 tone，等 `Finished`，返回 (tap 收到的块, sink 收到的块)。
fn run(amp: f32, frames: usize, volume: Option<f32>) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let log = Arc::new(Mutex::new(SinkLog::default()));
    let sink = LogSink { fmt: out_fmt(), log: log.clone() };
    let vol = Arc::new(std::sync::atomic::AtomicU32::new(
        volume.unwrap_or(1.0).to_bits(),
    ));
    let mut engine = Engine::spawn_adapted(Box::new(sink), vol);

    let taps: Arc<Mutex<Vec<Vec<f32>>>> = Arc::new(Mutex::new(Vec::new()));
    let t = taps.clone();
    engine.set_tap(Some(Box::new(move |s: &[f32], _frames: usize, _fmt: &WaveFormat| {
        t.lock().unwrap().push(s.to_vec());
    })));
    engine.play_now(Box::new(Tone::new(amp, frames)));

    // 等播放结束（事件里一定有 Finished；上限 5 秒防挂死）
    let mut finished = false;
    let start = std::time::Instant::now();
    while !finished && start.elapsed() < std::time::Duration::from_secs(5) {
        while let Some(ev) = engine.poll_event() {
            if matches!(ev, Event::Finished { .. } | Event::Error { .. }) {
                finished = true;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    engine.shutdown();

    let blocks = log.lock().unwrap().blocks.clone();
    let tapped = taps.lock().unwrap().clone();
    (tapped, blocks)
}

#[test]
fn t1_tap_sees_exactly_what_the_sink_gets() {
    let (tapped, written) = run(1.0, 48_000, None);
    assert!(!written.is_empty(), "sink 一块都没收到");
    assert_eq!(
        tapped.len(),
        written.len(),
        "tap 块数 {} 与写设备块数 {} 不等——回调位置不在写设备之前",
        tapped.len(),
        written.len()
    );
    for (i, (a, b)) in tapped.iter().zip(written.iter()).enumerate() {
        assert_eq!(a.len(), b.len(), "第 {i} 块长度不一致");
        assert_eq!(a, b, "第 {i} 块内容不一致——tap 看到的不是被写出去的样本");
    }
}

#[test]
fn t2_tap_is_after_volume() {
    // 幅度 1.0，音量 0.5 → tap 里的峰值应当 ~0.5（前 20ms 有渐入，取后半段）
    let (tapped, written) = run(1.0, 48_000, Some(0.5));
    assert!(!tapped.is_empty());
    let tail: Vec<f32> = tapped
        .iter()
        .skip(tapped.len() / 2)
        .flat_map(|b| b.iter().cloned())
        .collect();
    let peak = tail.iter().cloned().fold(0.0f32, |a, b| a.max(b.abs()));
    assert!(
        (peak - 0.5).abs() < 0.02,
        "后半段峰值 {peak}，期望约 0.5（说明 tap 在音量之前，或音量没生效）"
    );
    // 并且与写出去的完全一致
    assert_eq!(tapped, written);
}

#[test]
fn t3_tap_can_be_removed() {
    let log = Arc::new(Mutex::new(SinkLog::default()));
    let sink = LogSink { fmt: out_fmt(), log: log.clone() };
    let mut engine = Engine::spawn(Box::new(sink));

    let taps = Arc::new(Mutex::new(0usize));
    let t = taps.clone();
    engine.set_tap(Some(Box::new(move |_: &[f32], _: usize, _: &WaveFormat| {
        *t.lock().unwrap() += 1;
    })));
    engine.play_now(Box::new(Tone::new(0.2, 24_000)));
    std::thread::sleep(std::time::Duration::from_millis(120));
    let during = *taps.lock().unwrap();
    assert!(during > 0, "播放期间 tap 一次都没被调");

    engine.set_tap(None);
    // 等命令过通道 + 再播一小段
    std::thread::sleep(std::time::Duration::from_millis(60));
    let after_removal = *taps.lock().unwrap();
    engine.play_now(Box::new(Tone::new(0.2, 24_000)));
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert_eq!(
        *taps.lock().unwrap(),
        after_removal,
        "卸掉之后还在被调"
    );
    engine.shutdown();
}

#[test]
fn t4_tap_blocks_are_never_empty() {
    let (tapped, _) = run(0.3, 9_000, None);
    assert!(tapped.iter().all(|b| !b.is_empty()));
    // 9k 帧 / 1024 = 8 个整块 + 1 个尾块
    assert_eq!(tapped.len(), 9);
}

#[test]
fn t5_paused_engine_does_not_tap() {
    let log = Arc::new(Mutex::new(SinkLog::default()));
    let sink = LogSink { fmt: out_fmt(), log: log.clone() };
    let mut engine = Engine::spawn(Box::new(sink));
    let taps = Arc::new(Mutex::new(0usize));
    let t = taps.clone();
    engine.set_tap(Some(Box::new(move |_: &[f32], _: usize, _: &WaveFormat| {
        *t.lock().unwrap() += 1;
    })));
    engine.play_now(Box::new(Tone::new(0.2, 48_000)));
    std::thread::sleep(std::time::Duration::from_millis(100));
    engine.pause(true);
    std::thread::sleep(std::time::Duration::from_millis(80));
    let a = *taps.lock().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    let b = *taps.lock().unwrap();
    assert_eq!(a, b, "暂停之后 tap 仍在被调（界面频谱条会一直跳）");
    engine.shutdown();
}
