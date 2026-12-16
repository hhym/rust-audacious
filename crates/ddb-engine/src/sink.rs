//! 输出抽象。
//!
//! `Sink` 是引擎唯一的出口。默认实现两个：
//! - [`WavSink`]：离线渲染到 wav，用于无头验证与"Rust 引擎 vs C 引擎 PCM 逐字节对比"；
//! - [`CpalSink`]：真实声卡输出（WASAPI / CoreAudio / ALSA），内部自带 ring 缓冲。
//!
//! 背压语义：`write` 在缓冲满时阻塞，引擎线程因此自然限速，不需要
//! `streamer_ok_to_read` 那种查表式轮询。

use ddb_abi::WaveFormat;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};

pub trait Sink: Send {
    /// 引擎在开始写之前会用它决定解码器的目标格式。
    fn format(&self) -> WaveFormat;
    fn write(&mut self, samples: &[f32]) -> std::io::Result<()>;
    fn flush(&mut self) -> std::io::Result<()>;
}

// ------------------------------------------------------------------ NULL（验收用）

/// 空输出：样本丢掉，但**按真实时长走**（每块睡够时间）。
///
/// 为什么要有它：真实 deadbeef 也有一个 `null` 输出插件，作用是把
/// "解码 → DSP → 输出"整条链跑起来而不需要声卡。这台云主机没有 ALSA 设备，
/// 界面的频谱验收只能靠它——否则引擎连启动都启动不了，频谱永远是 0。
///
/// 它照样走 `Sink` 的全部约定（`format` / `write` / `flush`），所以引擎那条
/// "DSP → tap → write" 的顺序一点没变，只是最后一步把数据扔了。
pub struct NullSink {
    fmt: WaveFormat,
    start: std::time::Instant,
    frames: u64,
}

impl NullSink {
    /// 用调用方给的探针格式建（不重采样、不改声道，避免把重采样器掺进验收）。
    pub fn open(fmt: WaveFormat) -> Self {
        Self { fmt, start: std::time::Instant::now(), frames: 0 }
    }
}

impl Sink for NullSink {
    fn format(&self) -> WaveFormat {
        self.fmt
    }

    fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        let ch = self.fmt.channels.max(1) as usize;
        let rate = self.fmt.samplerate.max(1) as f64;
        self.frames += (samples.len() / ch) as u64;
        // 按"这些样本本该播多久"睡掉差额——不这样引擎会一瞬间把整首歌解码完，
        // 界面上只剩一帧频谱。
        let target = self.frames as f64 / rate;
        let elapsed = self.start.elapsed().as_secs_f64();
        if target > elapsed {
            std::thread::sleep(std::time::Duration::from_secs_f64(target - elapsed));
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------------ WAV 离线

pub struct WavSink {
    out: BufWriter<File>,
    fmt: WaveFormat,
    data_bytes: u32,
    finalized: bool,
}

impl WavSink {
    pub fn create(path: impl AsRef<Path>, fmt: WaveFormat) -> std::io::Result<Self> {
        let file = File::create(path)?;
        let mut out = BufWriter::new(file);
        // 占位头，Drop 时回填真实长度
        out.write_all(&[0u8; 44])?;
        Ok(Self { out, fmt, data_bytes: 0, finalized: false })
    }

    fn write_header(&mut self) -> std::io::Result<()> {
        self.out.flush()?;
        let mut f = self.out.get_ref();
        use std::io::{Seek, SeekFrom};
        f.seek(SeekFrom::Start(0))?;
        let byte_rate = self.fmt.samplerate as u32 * self.fmt.channels as u32 * 2;
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(36 + self.data_bytes).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&(self.fmt.channels as u16).to_le_bytes());
        h.extend_from_slice(&(self.fmt.samplerate as u32).to_le_bytes());
        h.extend_from_slice(&byte_rate.to_le_bytes());
        h.extend_from_slice(&((self.fmt.channels as u16) * 2).to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&self.data_bytes.to_le_bytes());
        f.write_all(&h)?;
        f.seek(SeekFrom::End(0))?;
        Ok(())
    }
}

impl Sink for WavSink {
    fn format(&self) -> WaveFormat {
        WaveFormat { bps: 16, is_float: 0, ..self.fmt }
    }

    fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
        let mut buf = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        self.out.write_all(&buf)?;
        self.data_bytes += buf.len() as u32;
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

impl Drop for WavSink {
    fn drop(&mut self) {
        if !self.finalized {
            self.finalized = true;
            let _ = self.write_header();
            let _ = self.out.flush();
        }
    }
}

// ------------------------------------------------------------------ 声卡输出

#[cfg(feature = "device-output")]
pub use cpal_impl::CpalSink;

#[cfg(feature = "device-output")]
mod cpal_impl {
    use super::*;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    /// 真实设备输出。
    ///
    /// cpal 的 `Stream` 在多数平台不是 `Send`，所以这里把 stream 关在一个专属线程里，
    /// 主侧只持有命令通道；音频回调从共享队列取数，取空时输出静音（避免 xrun 爆音）。
    pub struct CpalSink {
        tx: Option<SyncSender<Vec<f32>>>,
        shared: Arc<Mutex<VecDeque<f32>>>,
        fmt: WaveFormat,
        join: Option<std::thread::JoinHandle<()>>,
        stop: Arc<Mutex<bool>>,
    }

    impl CpalSink {
        /// 打开默认输出设备；`requested` 目前只用于日志，实际格式以设备默认配置为准。
        pub fn open(requested: WaveFormat) -> Result<Self, String> {
            let _ = requested;
            let host = cpal::default_host();
            let device = host.default_output_device().ok_or("没有可用的输出设备")?;
            let config = device.default_output_config().map_err(|e| e.to_string())?;
            let sample_format = config.sample_format();
            let device_config: cpal::StreamConfig = config.into();

            let channels = device_config.channels as usize;
            let samplerate = device_config.sample_rate.0;
            let shared: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::with_capacity(samplerate as usize * channels)));
            let stop = Arc::new(Mutex::new(false));
            let (tx, rx) = sync_channel::<Vec<f32>>(32);
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

            let shared_cb = shared.clone();
            let stop_cb = stop.clone();
            let join = std::thread::spawn(move || {
                let fill = {
                    let shared = shared_cb.clone();
                    let stop = stop_cb.clone();
                    move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                        if *stop.lock().unwrap_or_else(|e| e.into_inner()) {
                            data.fill(0.0);
                            return;
                        }
                        let mut q = shared.lock().unwrap_or_else(|e| e.into_inner());
                        for s in data.iter_mut() {
                            *s = q.pop_front().unwrap_or(0.0);
                        }
                    }
                };
                let err_fn = |e| eprintln!("[cpal] stream error: {e}");
                let stream = match sample_format {
                    cpal::SampleFormat::F32 => device.build_output_stream(&device_config, fill, err_fn, None),
                    cpal::SampleFormat::I16 => device.build_output_stream(
                        &device_config,
                        {
                            let shared = shared_cb.clone();
                            let stop = stop_cb.clone();
                            move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                                if *stop.lock().unwrap_or_else(|e| e.into_inner()) {
                                    data.fill(0);
                                    return;
                                }
                                let mut q = shared.lock().unwrap_or_else(|e| e.into_inner());
                                for s in data.iter_mut() {
                                    *s = (q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 32767.0) as i16;
                                }
                            }
                        },
                        err_fn,
                        None,
                    ),
                    other => {
                        let _ = ready_tx.send(Err(format!("不支持的设备采样格式: {other:?}")));
                        return;
                    }
                };
                let stream = match stream {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                if let Err(e) = stream.play() {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                while rx.recv().is_ok() {
                    // 数据由主侧 push 进 shared，这里只维持 stream 存活
                }
                drop(stream);
            });

            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err("输出线程启动失败".into()),
            }

            Ok(Self {
                tx: Some(tx),
                shared,
                fmt: WaveFormat { bps: 32, channels: channels as i32, samplerate: samplerate as i32, channelmask: 0, is_float: 1, flags: 0 },
                join: Some(join),
                stop,
            })
        }
    }

    impl Sink for CpalSink {
        fn format(&self) -> WaveFormat {
            self.fmt
        }

        fn write(&mut self, samples: &[f32]) -> std::io::Result<()> {
            // 先塞进共享队列，再由设备自己取；队列超过 500ms 时阻塞等待消费
            let cap = (self.fmt.samplerate as usize * self.fmt.channels as usize) / 2;
            loop {
                let mut q = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() < cap {
                    q.extend(samples.iter().copied());
                    return Ok(());
                }
                drop(q);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// 等设备把队列里的样本取完。
        ///
        /// 引擎在 EOF 时会先 `flush` 再关 sink；如果这里直接返回，`Drop` 立刻停 stream，
        /// 队列里还没播出去的几十毫秒就被截掉了 —— 表现是每首歌结尾"缺一口气"。
        fn flush(&mut self) -> std::io::Result<()> {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if self.shared.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                    // 队列空不等于已经播完：设备回调还有一整个 buffer 在路上
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(())
        }
    }

    impl Drop for CpalSink {
        fn drop(&mut self) {
            let _ = self.flush();
            *self.stop.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.tx.take(); // 关闭通道，线程退出
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }
}