//! 引擎冒烟测试：不依赖任何音频文件与声卡，用合成解码器跑完整链路。

use ddb_abi::WaveFormat;
use ddb_engine::{Decoder, DecodeError, Engine, Event, Sink, WavSink};
use std::sync::Arc;

struct SineDecoder {
    fmt: WaveFormat,
    total: u64,
    pos: u64,
    freq: f32,
    title: String,
}

impl SineDecoder {
    fn new(seconds: f64, freq: f32) -> Self {
        let fmt = WaveFormat { bps: 32, channels: 2, samplerate: 48000, channelmask: 3, is_float: 1, flags: 0 };
        Self { fmt, total: (48000.0 * seconds) as u64, pos: 0, freq, title: format!("sine {freq}Hz") }
    }
}

impl Decoder for SineDecoder {
    fn format(&self) -> WaveFormat {
        self.fmt
    }

    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let ch = self.fmt.channels as usize;
        let frames = (out.len() / ch).min((self.total - self.pos) as usize);
        for f in 0..frames {
            let t = (self.pos + f as u64) as f32 / 48000.0;
            let s = 0.5 * (2.0 * std::f32::consts::PI * self.freq * t).sin();
            out[f * ch] = s;
            out[f * ch + 1] = s;
        }
        self.pos += frames as u64;
        Ok(frames)
    }

    fn seek(&mut self, seconds: f64) -> Result<(), DecodeError> {
        self.pos = ((seconds * 48000.0) as u64).min(self.total);
        Ok(())
    }

    fn position(&self) -> f64 {
        self.pos as f64 / 48000.0
    }

    fn title(&self) -> String {
        self.title.clone()
    }
}

/// 记录写入量的假 Sink，用来断言引擎真的把样本推到了出口。
struct CountingSink {
    fmt: WaveFormat,
    samples: Arc<std::sync::atomic::AtomicUsize>,
}

impl Sink for CountingSink {
    fn format(&self) -> WaveFormat {
        self.fmt
    }
    fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        self.samples.fetch_add(samples.len(), std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn drive(mut engine: Engine, expect_finished: usize) -> Vec<Event> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut events = Vec::new();
    let mut finished = 0;
    while std::time::Instant::now() < deadline {
        match engine.poll_event() {
            Some(e) => {
                if matches!(e, Event::Finished { .. }) {
                    finished += 1;
                    if finished >= expect_finished {
                        events.push(e);
                        break;
                    }
                }
                events.push(e);
            }
            None => std::thread::sleep(std::time::Duration::from_millis(2)),
        }
    }
    engine.shutdown();
    events
}

#[test]
fn plays_through_to_the_end() {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fmt = WaveFormat { bps: 32, channels: 2, samplerate: 48000, channelmask: 3, is_float: 1, flags: 0 };
    let sink = CountingSink { fmt, samples: counter.clone() };
    let engine = Engine::spawn(Box::new(sink));
    engine.play_now(Box::new(SineDecoder::new(0.25, 440.0)));

    let events = drive(engine, 1);
    // 0.25s * 48000 * 2ch = 24000 采样
    assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 24000);
    assert!(events.iter().any(|e| matches!(e, Event::Started { .. })), "缺少 Started 事件");
    assert!(events.iter().any(|e| matches!(e, Event::Finished { .. })), "缺少 Finished 事件");
}

#[test]
fn queues_two_tracks_in_order() {
    let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fmt = WaveFormat { bps: 32, channels: 2, samplerate: 48000, channelmask: 3, is_float: 1, flags: 0 };
    let sink = CountingSink { fmt, samples: counter.clone() };
    let engine = Engine::spawn(Box::new(sink));
    engine.enqueue(Box::new(SineDecoder::new(0.1, 440.0)));
    engine.enqueue(Box::new(SineDecoder::new(0.1, 880.0)));

    let events = drive(engine, 2);
    let titles: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            Event::Finished { title } => Some(title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(titles, vec!["sine 440Hz".to_string(), "sine 880Hz".to_string()]);
    assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 2 * 9600);
}

#[test]
fn seek_repositions_decoder() {
    let fmt = WaveFormat { bps: 32, channels: 2, samplerate: 48000, channelmask: 3, is_float: 1, flags: 0 };
    let mut d = SineDecoder { fmt, total: 48000, pos: 0, freq: 440.0, title: "t".into() };
    d.seek(0.5).unwrap();
    assert!((d.position() - 0.5).abs() < 1e-6);
    let mut buf = vec![0f32; 2048];
    let n = d.read(&mut buf).unwrap();
    assert_eq!(n, 1024);
}

#[test]
fn wav_sink_writes_valid_header() {
    let dir = std::env::temp_dir().join("ddb_engine_test.wav");
    let fmt = WaveFormat { bps: 32, channels: 2, samplerate: 44100, channelmask: 3, is_float: 1, flags: 0 };
    {
        let mut sink = WavSink::create(&dir, fmt).unwrap();
        sink.write(&vec![0.0f32; 882]).unwrap();
        sink.flush().unwrap();
    }
    let bytes = std::fs::read(&dir).unwrap();
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(bytes.len(), 44 + 882 * 2);
    let _ = std::fs::remove_file(&dir);
}