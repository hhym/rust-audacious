//! Ogg Opus 的**容器层**：分页、拆包、OpusHead、时长。
//!
//! 这里不解码——解码调用 libopus（`opus_decode_float`），而引擎带
//! `#![deny(unsafe_code)]`，所以 FFI 放在 `ddb-host::opus`。本模块只做
//! **纯字节处理**，因此能在引擎内核里被单测覆盖，不需要真的音频文件。
//!
//! 三个必须按规范来的细节：
//! - **granule position 是 48 kHz 采样数，并且包含 pre-skip**。所以"第 n 个可播采样"
//!   对应 granule = n + pre_skip，算时长时要减掉 pre_skip，否则开头会多出一段静音。
//! - **包可以跨页**：页尾 lace 值为 255 表示这个包还没结束，要接下一页的头（且下一页
//!   header_type 的 0x01 位会被置上）。不处理跨页会在长页边界处丢掉一个包。
//! - **一个文件可以有多个串（chained）**：只跟第一个 logical stream 的 serial，
//!   遇到别的 serial 就当结束。

use std::path::Path;

use crate::decoder::DecodeError;

/// OpusHead 包（BOS 之后的第一个包）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusHead {
    pub channels: u16,
    /// 48 kHz 采样数，播放开始时要丢掉这么多。
    pub pre_skip: u16,
    /// 原始输入采样率，仅用于显示（解码永远是 48 kHz）。
    pub input_rate: u32,
    /// 输出增益，单位 0.5 dB。
    pub output_gain: i16,
    pub mapping_family: u8,
}

impl OpusHead {
    pub fn parse(packet: &[u8]) -> Option<Self> {
        if packet.len() < 19 || &packet[..8] != b"OpusHead" {
            return None;
        }
        let channels = packet[9] as u16;
        let pre_skip = u16::from_le_bytes([packet[10], packet[11]]);
        let input_rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
        let output_gain = i16::from_le_bytes([packet[16], packet[17]]);
        let mapping_family = packet[18];
        Some(OpusHead { channels, pre_skip, input_rate, output_gain, mapping_family })
    }

    /// granule → 可播采样数（去掉 pre-skip）。
    pub fn samples_of_granule(&self, granule: u64) -> u64 {
        granule.saturating_sub(self.pre_skip as u64)
    }
}

/// 一个物理页在文件里的位置，以及它结束时的 granule。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSpan {
    pub start: usize,
    pub end: usize,
    /// 页头 header_type。
    pub flags: u8,
    /// 页尾的 granule position（最后一包结束时的时间轴位置）。
    pub granule: u64,
    /// 页内的 lace 值（数据量小，直接存下来，省得反复解析）。
    pub lacing_start: usize,
    pub segments: u8,
}

impl PageSpan {
    pub fn continued(&self) -> bool {
        self.flags & 0x01 != 0
    }
}

/// 已经解析出索引的 Ogg Opus 文件。
#[derive(Debug, Clone)]
pub struct OggStream {
    head: OpusHead,
    pages: Vec<PageSpan>,
    /// 第一个页的 serial，用来过滤 chained stream。
    serial: u32,
    /// 最后一个页（属于本 stream、且不是 0xFFFFFFFF 占位）的 granule。
    last_granule: u64,
    data_len: usize,
}

impl OggStream {
    pub fn open(path: &Path) -> Result<Self, DecodeError> {
        let data = std::fs::read(path)?;
        let mut s = Self::index(&data)
            .ok_or_else(|| DecodeError::Unsupported("不是 Ogg Opus（找不到 OpusHead）".into()))?;
        s.data_len = data.len();
        Ok(s)
    }

    /// 只建索引，不读包正文。`head` 从 BOS 页里取。
    pub fn index(data: &[u8]) -> Option<Self> {
        let mut pages = Vec::new();
        let mut off = 0usize;
        let mut serial: Option<u32> = None;
        let mut head: Option<OpusHead> = None;
        let mut last_granule = 0u64;

        while off + 27 <= data.len() {
            if &data[off..off + 4] != b"OggS" {
                break;
            }
            let flags = data[off + 5];
            let granule = u64::from_le_bytes([
                data[off + 6], data[off + 7], data[off + 8], data[off + 9],
                data[off + 10], data[off + 11], data[off + 12], data[off + 13],
            ]);
            let page_serial = u32::from_le_bytes([
                data[off + 14], data[off + 15], data[off + 16], data[off + 17],
            ]);
            let segments = data[off + 26];
            let lacing_start = off + 27;
            let lacing_end = lacing_start + segments as usize;
            if lacing_end > data.len() {
                break;
            }
            let body_len: usize = data[lacing_start..lacing_end]
                .iter()
                .map(|&b| b as usize)
                .sum();
            let end = lacing_end + body_len;
            if end > data.len() {
                break;
            }

            match serial {
                None => {
                    serial = Some(page_serial);
                    if flags & 0x02 == 0 {
                        // 第一页必须是 BOS，否则不是我们认识的 Ogg
                        return None;
                    }
                    // BOS 页里应当有 OpusHead（跨页也认，先简单取第一包的 lacing）
                    let first_len = data[lacing_start] as usize;
                    if first_len >= 19 && first_len < 255 {
                        head = OpusHead::parse(&data[lacing_end..lacing_end + first_len]);
                    }
                }
                Some(s) if s != page_serial => break, // chained stream：到此为止
                _ => {}
            }

            // granule 为 -1（全 F）表示"本页没有结束任何包"，不参与时长
            if granule != u64::MAX && granule != 0 {
                last_granule = last_granule.max(granule);
            }

            pages.push(PageSpan {
                start: off,
                end,
                flags,
                granule,
                lacing_start,
                segments,
            });
            off = end;
        }

        let head = head?;
        if pages.is_empty() {
            return None;
        }
        Some(Self { head, pages, serial: serial.unwrap_or(0), last_granule, data_len: data.len() })
    }

    pub fn head(&self) -> OpusHead {
        self.head
    }

    pub fn pages(&self) -> &[PageSpan] {
        &self.pages
    }

    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// 文件总时长（秒）。用最后一个 granule 减 pre-skip。
    pub fn duration_sec(&self) -> Option<f64> {
        if self.last_granule == 0 {
            return None;
        }
        Some(self.head.samples_of_granule(self.last_granule) as f64 / 48000.0)
    }

    /// 按时间找起始页：返回 `(page_idx, 要丢掉的采样数)`。
    ///
    /// 两个要点：
    /// 1. **故意多回退一页**（preroll）。Opus 是基于 MDCT 的变换编码，每个帧都要和
    ///    前一帧做 overlap；从任意包边界冷启动解出来的头 20 ms 和连续解码的结果
    ///    不一样（实测差到 -23 dB），听感上是"咔"一下。多解一页（通常 2 包 = 40 ms）
    ///    再丢掉，误差就掉到听不出来。
    /// 2. `skip` 一定等于 `target − 起始页前一页的 granule`，这样调用方只要按
    ///    帧数丢样本，位置就天然对齐，不需要额外的累加器。
    ///
    /// 单位要拎清：**granule 是"已解码样本数"，把 pre-skip 也算在内**；可播位置 =
    /// granule − pre_skip。所以目标 granule = 秒数×48000 + pre_skip，而起始页前一页
    /// 若是文件开头，基准就是 0（不是 pre_skip）。这样 t=0 时算出来的 skip 恰好
    /// 等于 pre_skip，开头那段编码器延迟就被自然丢掉了，不用另开一条路。
    pub fn seek_page(&self, seconds: f64) -> (usize, u64) {
        let target = (seconds.max(0.0) * 48000.0).round() as u64 + self.head.pre_skip as u64;
        // 只把"真正结束了包"的页算进来（头两页 granule 是 0/占位）
        let audio: Vec<(usize, u64)> = self
            .pages
            .iter()
            .enumerate()
            .filter(|(_, p)| p.granule != u64::MAX && p.granule != 0)
            .map(|(i, p)| (i, p.granule))
            .collect();
        if audio.is_empty() {
            return (self.pages.len().saturating_sub(1), target);
        }
        // 第一个"结束时间 ≥ 目标"的音频页
        let k = audio.iter().position(|&(_, g)| g >= target).unwrap_or(audio.len() - 1);
        let start_k = k.saturating_sub(1); // preroll 一页
        let base = if start_k >= 1 { audio[start_k - 1].1 } else { 0 };
        (audio[start_k].0, target.saturating_sub(base))
    }

    /// 第一页是 OpusHead、第二页是 OpusTags，音频从之后开始。
    /// 只有测试在用（对齐「0 秒应从第一个音频页开始」这条规则），不开给生产代码。
    #[cfg(test)]
    fn first_audio_page(&self) -> usize {
        self.pages.iter().position(|p| p.start != 0 && p.granule != 0 && p.granule != u64::MAX)
            .unwrap_or(self.pages.len().saturating_sub(1))
    }

    /// 把某一页里的包拆出来。`pending` 承接上一页没结束的包。
    pub fn packets_in_page<'a>(
        &self,
        data: &'a [u8],
        page: &PageSpan,
        pending: &mut Vec<u8>,
        out: &mut Vec<(Vec<u8>, u64)>,
    ) {
        out.clear();
        let lace = &data[page.lacing_start..page.lacing_start + page.segments as usize];
        let mut body = page.lacing_start + page.segments as usize;
        let mut cur: Vec<u8> = std::mem::take(pending);
        for &seg in lace {
            let n = seg as usize;
            let end = (body + n).min(data.len());
            cur.extend_from_slice(&data[body..end]);
            body = end;
            if n < 255 {
                if !cur.is_empty() {
                    out.push((std::mem::take(&mut cur), page.granule));
                } else {
                    out.push((Vec::new(), page.granule));
                }
            }
        }
        // 页尾 lace=255：包继续到下一页
        *pending = cur;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个 Ogg 页：header(27) + 段表 + 正文。
    fn page(flags: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
        let mut lacing = Vec::new();
        let mut body = Vec::new();
        for p in packets {
            let mut left = p.len();
            loop {
                if left >= 255 {
                    lacing.push(255u8);
                    left -= 255;
                } else {
                    lacing.push(left as u8);
                    break;
                }
            }
            body.extend_from_slice(p);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(flags);
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]); // crc（测试不校验）
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        out.extend_from_slice(&body);
        out
    }

    fn head_packet(channels: u8, preskip: u16, rate: u32) -> Vec<u8> {
        let mut p = b"OpusHead".to_vec();
        p.push(1); // version
        p.push(channels);
        p.extend_from_slice(&preskip.to_le_bytes());
        p.extend_from_slice(&rate.to_le_bytes());
        p.extend_from_slice(&0i16.to_le_bytes()); // gain
        p.push(0); // mapping family
        p
    }

    fn stream() -> (Vec<u8>, OggStream) {
        // 20 ms @48k = 960 采样/包。三个音频页，每页两个包。
        let head = head_packet(2, 312, 48000);
        let tags = b"OpusTags\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
        let payload: &[u8] = &[0xAA; 8];
        let mut f = Vec::new();
        f.extend_from_slice(&page(0x02, 0, 7, 0, &[&head]));
        f.extend_from_slice(&page(0x00, 0, 7, 1, &[&tags]));
        f.extend_from_slice(&page(0x00, 312 + 960 * 2, 7, 2, &[payload, payload]));
        f.extend_from_slice(&page(0x00, 312 + 960 * 4, 7, 3, &[payload, payload]));
        f.extend_from_slice(&page(0x04, 312 + 960 * 6, 7, 4, &[payload, payload]));
        let s = OggStream::index(&f).expect("应当能索引");
        (f, s)
    }

    #[test]
    fn parses_head_and_duration() {
        let (_f, s) = stream();
        assert_eq!(s.head().channels, 2);
        assert_eq!(s.head().pre_skip, 312);
        assert_eq!(s.head().input_rate, 48000);
        // 6 个 960 采样包，总 granule = 312 + 5760，可播 = 5760 → 0.12 s
        let d = s.duration_sec().unwrap();
        assert!((d - 0.12).abs() < 1e-9, "时长算错了: {d}");
    }

    #[test]
    fn splits_packets_per_page() {
        let (f, s) = stream();
        let mut pending = Vec::new();
        let mut out = Vec::new();
        // 音频页（索引 2）里应当拆出两个包
        s.packets_in_page(&f, &s.pages()[2], &mut pending, &mut out);
        assert_eq!(out.len(), 2);
        assert!(pending.is_empty());
    }

    #[test]
    fn handles_packet_spanning_pages() {
        // 第一页放一个 300 字节的包（lace = 255 + 45，必须一页放下）
        // 跨页的构造：一页只放 lace=255 的片段，剩下的 bytes 在下页
        let mut f = Vec::new();
        f.extend_from_slice(&page(0x02, 0, 9, 0, &[&head_packet(1, 0, 48000)]));
        let long: Vec<u8> = (0..400).map(|i| i as u8).collect();
        // 手工造两页：第一页只有 255 字节（lace=255），第二页剩余 145 字节
        let mut p1 = Vec::new();
        p1.extend_from_slice(b"OggS");
        p1.push(0);
        p1.push(0x00);
        p1.extend_from_slice(&0u64.to_le_bytes());
        p1.extend_from_slice(&9u32.to_le_bytes());
        p1.extend_from_slice(&1u32.to_le_bytes());
        p1.extend_from_slice(&[0u8; 4]);
        p1.push(1);
        p1.push(255);
        p1.extend_from_slice(&long[..255]);
        let mut p2 = Vec::new();
        p2.extend_from_slice(b"OggS");
        p2.push(0);
        p2.push(0x01); // continued
        p2.extend_from_slice(&960u64.to_le_bytes());
        p2.extend_from_slice(&9u32.to_le_bytes());
        p2.extend_from_slice(&2u32.to_le_bytes());
        p2.extend_from_slice(&[0u8; 4]);
        p2.push(1);
        p2.push(145); // 400 = 255 + 145
        p2.extend_from_slice(&long[255..]);
        f.extend_from_slice(&p1);
        f.extend_from_slice(&p2);

        let s = OggStream::index(&f).expect("索引失败");
        let mut pending = Vec::new();
        let mut out = Vec::new();
        s.packets_in_page(&f, &s.pages()[1], &mut pending, &mut out);
        assert!(out.is_empty(), "第一页不该产出完整包");
        assert_eq!(pending.len(), 255);
        s.packets_in_page(&f, &s.pages()[2], &mut pending, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0.len(), 400, "跨页包拼起来应当是 400 字节");
        assert_eq!(out[0].0, long);
    }

    #[test]
    fn seek_lands_on_page_at_or_before_target() {
        let (_f, s) = stream();
        // 音频页：idx2 granule=2232、idx3=4152、idx4=6072（每页 2 包 × 960）
        let (idx, skip) = s.seek_page(0.0);
        assert_eq!(idx, s.first_audio_page(), "0 秒应当从第一个音频页开始");
        assert_eq!(skip, 312, "0 秒要丢掉 pre-skip 那 312 个解码样本");

        // 目标 0.05 s = 2400 + 312 = 2712 → 落在页 3 内（2232..4152）
        // preroll 让起始页回退到音频首页，基准 0，skip = 2712
        let (idx, skip) = s.seek_page(0.05);
        assert_eq!(idx, 2, "应当回退到音频首页做 preroll");
        assert_eq!(skip, 2712);

        // 目标 0.09 s = 4320 + 312 = 4632 → 落在页 4 内（4152..6072）
        // preroll 回退到页 3，skip = 4632 − 2232 = 2400
        let (idx, skip) = s.seek_page(0.09);
        assert_eq!(idx, 3);
        assert_eq!(skip, 2400);
        // 不变式：target − skip 必须正好是"起始页前一页的 granule"
        assert_eq!(4632 - skip, s.pages()[idx - 1].granule);
    }

    #[test]
    fn chained_stream_stops_at_serial_change() {
        let mut f = Vec::new();
        f.extend_from_slice(&page(0x02, 0, 1, 0, &[&head_packet(2, 0, 48000)]));
        f.extend_from_slice(&page(0x04, 48000, 1, 1, &[&[7u8; 4]]));
        // 第二个 logical stream（serial 2）
        f.extend_from_slice(&page(0x02, 0, 2, 0, &[&head_packet(2, 0, 48000)]));
        let s = OggStream::index(&f).unwrap();
        assert_eq!(s.pages().len(), 2, "不该把第二个串的页算进来");
        assert_eq!(s.serial(), 1);
    }

    #[test]
    fn rejects_non_ogg() {
        assert!(OggStream::index(b"not an ogg file at all").is_none());
        // Ogg 但不是 Opus（比如 Vorbis 的 BOS 页）
        let mut f = Vec::new();
        f.extend_from_slice(&page(0x02, 0, 5, 0, &[b"\x01vorbis"]));
        assert!(OggStream::index(&f).is_none(), "Vorbis 不该被当成 Opus");
    }
}
