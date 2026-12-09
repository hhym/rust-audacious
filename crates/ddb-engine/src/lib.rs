//! 播放引擎：解码器抽象 + 输出抽象 + 单线程调度。
//!
//! 设计要点（相对 DeaDBeeF 的 C 实现做的三处改变）：
//! 1. 解码与输出不再共享全局状态，用命令通道 + 所有权移动；
//! 2. 输出侧背压用有界 channel 表达，替代 `streamer_ok_to_read` 那套轮询；
//! 3. 解码器统一吐 f32 交错帧，重采样/位深转换不进引擎主循环。

#![deny(unsafe_code)]

pub mod cover;
pub mod cue;
pub mod decoder;
pub mod dsp;
pub mod scan;
pub mod opus;
pub mod order;
pub mod queue;
pub mod sink;
pub mod tags;
pub mod tf;

mod engine;

pub use cue::CueSheet;
pub use decoder::{DecodeError, Decoder, RangeDecoder, SymphoniaDecoder, Track};
pub use dsp::{DspChain, DspStage, ReplayGainStage, ResampleStage, VolumeStage};
pub use engine::{Engine, Event, TapFn};
pub use scan::{is_supported, scan};
pub use cover::Picture;
pub use opus::{OggStream, OpusHead};
pub use order::{group_of, sort_by_album};
pub use queue::{expand, QueueItem};
pub use tags::Tags;
pub use sink::{NullSink, Sink, WavSink};

#[cfg(feature = "device-output")]
pub use sink::CpalSink;

use ddb_abi::WaveFormat;

/// 引擎内部处理块大小（帧）。与 DeaDBeeF 的 decodedblock 类似，但固定大小、
/// 不参与 seek 精度计算——seek 由解码器自己保证。
pub const BLOCK_FRAMES: usize = 1024;

/// 把任意位深的交错 PCM 转成 f32（[-1, 1]）。
pub fn pcm_to_f32(bytes: &[u8], fmt: &WaveFormat, out: &mut Vec<f32>) {
    out.clear();
    match (fmt.bps, fmt.is_float) {
        (32, 1) => {
            for c in bytes.chunks_exact(4) {
                out.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
        }
        (16, 0) => {
            for c in bytes.chunks_exact(2) {
                out.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
            }
        }
        (24, 0) => {
            for c in bytes.chunks_exact(3) {
                let v = ((c[2] as i32) << 24 | (c[1] as i32) << 16 | (c[0] as i32) << 8) >> 8;
                out.push(v as f32 / 8388608.0);
            }
        }
        (32, 0) => {
            for c in bytes.chunks_exact(4) {
                out.push(i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f32 / 2147483648.0);
            }
        }
        (8, 0) => {
            for &b in bytes {
                out.push((b as f32 - 128.0) / 128.0);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_s16_to_f32() {
        let fmt = WaveFormat::default();
        let bytes: Vec<u8> = [0i16, 16384, -16384, -32768].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = Vec::new();
        pcm_to_f32(&bytes, &fmt, &mut out);
        assert_eq!(out.len(), 4);
        assert!((out[0]).abs() < 1e-6);
        assert!((out[1] - 0.5).abs() < 1e-4);
        assert!((out[3] + 1.0).abs() < 1e-6);
    }
}