//! 电台/直播流播放。
//!
//! 普通在线曲目是「整首下载到缓存再解码」，电台是无限长的流，下载永远下不完。
//! 这里改成：后台线程用 reqwest 拉流 + symphonia 解码，把 PCM 通过通道喂给
//! rodio 的 Source，边下边放；拖到缓冲空的时候 Source 就自动结束。

use rodio::source::SeekError;
use rodio::Source;
use std::io::{Read, Seek, SeekFrom};
use std::sync::mpsc::{sync_channel, Receiver};
use std::time::Duration;

/// 电台条目的出处标记：`Entry.plugin` 等于它就按直播流处理。
pub const RADIO_PLUGIN: &str = "电台";

/// rodio 的 Source：从通道里取 PCM 块，取完（流断了/解码结束）就结束。
pub struct StreamSource {
    rx: Receiver<Vec<i16>>,
    pending: std::vec::IntoIter<i16>,
    rate: u32,
    channels: u16,
}

impl Iterator for StreamSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        loop {
            if let Some(sample) = self.pending.next() {
                return Some(sample);
            }
            match self.rx.recv() {
                Ok(chunk) => self.pending = chunk.into_iter(),
                Err(_) => return None,
            }
        }
    }
}

impl Source for StreamSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }

    fn try_seek(&mut self, _pos: Duration) -> Result<(), SeekError> {
        Err(SeekError::NotSupported {
            underlying_source: "radio stream",
        })
    }
}

/// 把 HTTP 响应体包成 symphonia 能认的媒体源（不可 seek）。
struct HttpSource {
    inner: reqwest::blocking::Response,
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, _pos: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "直播流不支持跳转",
        ))
    }
}

impl symphonia::core::io::MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// 打开一个直播流：先连上、探测出采样率/声道（这段时间是同步的），
/// 之后的后台线程负责持续解码。
pub fn open(url: &str) -> anyhow::Result<StreamSource> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let resp = audplugins::open_stream(url)?;
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let mss = MediaSourceStream::new(Box::new(HttpSource { inner: resp }), Default::default());
    let mut hint = Hint::new();
    if content_type.contains("mpeg") {
        hint.with_extension("mp3");
    } else if content_type.contains("aac") {
        hint.with_extension("aac");
    } else if content_type.contains("ogg") {
        hint.with_extension("ogg");
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|e| anyhow::anyhow!("流格式识别失败：{e}"))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| anyhow::anyhow!("流里没有音频轨道"))?;
    let params = track.codec_params.clone();
    let rate = params
        .sample_rate
        .ok_or_else(|| anyhow::anyhow!("流里没有声明采样率"))?;
    let channels = params
        .channels
        .map(|c| c.count() as u16)
        .unwrap_or(2)
        .max(1);

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|e| anyhow::anyhow!("流解码器初始化失败：{e}"))?;

    // 缓冲两三秒就够，太大会让切台变慢
    let (tx, rx) = sync_channel::<Vec<i16>>((rate as usize / 1024).max(4) * 3);

    let _ = std::thread::Builder::new()
        .name("radio-stream".into())
        .spawn(move || loop {
            let started = std::time::Instant::now();
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(err) => {
                    log::warn!("电台流读取结束：{err}");
                    break;
                }
            };
            if started.elapsed().as_millis() > 5_000 {
                log::warn!("电台流取包卡了 {}ms", started.elapsed().as_millis());
            }
            let audio = match decoder.decode(&packet) {
                Ok(audio) => audio,
                // 坏帧跳过，直播流里很常见
                Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
                Err(err) => {
                    log::warn!("电台流解码结束：{err}");
                    break;
                }
            };
            let spec = *audio.spec();
            let frames = audio.frames() as u64;
            let mut buffer = SampleBuffer::<f32>::new(frames * spec.channels.count() as u64, spec);
            buffer.copy_interleaved_ref(audio);
            // 引擎里的 EQ / 频谱链路都是 i16，这里就手性转换好再送过去
            let pcm: Vec<i16> = buffer
                .samples()
                .iter()
                .map(|v| (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                .collect();
            if tx.send(pcm).is_err() {
                break;
            }
        });

    Ok(StreamSource {
        rx,
        pending: Vec::new().into_iter(),
        rate,
        channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 通道关掉后 Source 必须结束，不然界面会一直显示「正在播放」。
    #[test]
    fn source_ends_when_channel_closes() {
        let (tx, rx) = sync_channel::<Vec<i16>>(4);
        tx.send(vec![100, -100]).unwrap();
        drop(tx);
        let mut source = StreamSource {
            rx,
            pending: Vec::new().into_iter(),
            rate: 44_100,
            channels: 2,
        };
        let mut count = 0;
        while source.next().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
        assert_eq!(source.sample_rate(), 44_100);
        assert_eq!(source.channels(), 2);
        assert!(source.total_duration().is_none());
    }

    /// 本地起一个 HTTP 服务喂一段 WAV，验证「拉流 → 探测 → 解码 → PCM」整条链。
    #[test]
    fn stream_decodes_wav_over_http() {
        use std::io::Write;
        use std::net::TcpListener;

        // 1 秒 8kHz 单声道 16bit 正弦波
        let rate = 8_000u32;
        let samples: Vec<i16> = (0..rate)
            .map(|i| {
                let t = i as f32 / rate as f32;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16
            })
            .collect();
        let mut wav = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // 单声道
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            wav.extend_from_slice(&s.to_le_bytes());
        }

        let listener = TcpListener::bind("127.0.0.1:0").expect("监听失败");
        let port = listener.local_addr().unwrap().port();
        let body = wav.clone();
        std::thread::spawn(move || {
            if let Ok((mut socket, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                use std::io::Read as _;
                let _ = socket.read(&mut buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(&body);
                let _ = socket.flush();
            }
        });

        let source = open(&format!("http://127.0.0.1:{port}/live.wav")).expect("打开本地流失败");
        assert_eq!(source.sample_rate(), rate);
        assert_eq!(source.channels(), 1);
        let got: Vec<i16> = source.take(rate as usize).collect();
        assert_eq!(got.len(), rate as usize, "只解出 {} 个采样", got.len());
        assert!(got.iter().any(|s| *s != 0), "解出来全是静音");
    }

    /// 真网络：解 5 秒 PCM，看是不是接近实时在流（默认跳过）。
    #[test]
    #[ignore]
    fn live_station_streams_realtime() {
        let url = std::env::var("RADIO_URL")
            .unwrap_or_else(|_| "https://lhttp.qtfm.cn/live/20500172/64k.mp3".into());
        let source = open(&url).expect("打开直播流失败");
        let secs: usize = std::env::var("RADIO_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
        let want = (source.sample_rate() as usize * source.channels() as usize) * secs;
        let started = std::time::Instant::now();
        let got = source.take(want).count();
        println!(
            "{} 采样 {got}/{want}，用时 {:.1}s",
            url,
            started.elapsed().as_secs_f64()
        );
        assert!(got > want / 2, "5 秒只拿到 {got} 个采样");
        assert!(started.elapsed().as_secs_f64() < 20.0, "拉流过慢");
    }
}
