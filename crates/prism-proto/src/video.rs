use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    /// HEVC (H.265) YUV 4:4:4 Full-Range BT.709 (RTX NVENC / libx265)
    Hevc444 = 1,
    /// H.264 High 4:4:4 Predictive Full-Range BT.709 (NVENC / libx264)
    H264_444 = 2,
    /// Pure-Rust 100% lossless RGB dirty-rect tile compression (Zstd)
    LosslessRgbTile = 3,
    /// HEVC Main (4:2:0) Ultra-Low-Latency hardware decode (100% native Apple VideoToolbox on ALL Macs)
    HevcHardware = 4,
}

impl VideoCodec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Hevc444),
            2 => Some(Self::H264_444),
            3 => Some(Self::LosslessRgbTile),
            4 => Some(Self::HevcHardware),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Hevc444 => "HEVC 4:4:4 (原画硬编)",
            Self::HevcHardware => "HEVC 极速硬解 (Mac 免FFmpeg)",
            Self::H264_444 => "H.264 4:4:4 (兼容原画)",
            Self::LosslessRgbTile => "Lossless RGB (100%无损)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ColorSpace {
    Yuv444FullBt709 = 1,
    Bgra8 = 2,
}

/// Maximum payload for one frame on a reliable video stream.
pub const MAX_VIDEO_FRAME_SIZE: usize = 32 * 1024 * 1024;

pub const FLAG_KEYFRAME: u8 = 1 << 0;
pub const FLAG_FULL_REFRESH: u8 = 1 << 1;

/// Fixed 26-byte binary header prepended to each video chunk datagram.
pub const VIDEO_CHUNK_HEADER_LEN: usize = 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoChunkHeader {
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub codec: VideoCodec,
    pub flags: u8,
    pub chunk_index: u16,
    pub total_chunks: u16,
    pub width: u16,
    pub height: u16,
    pub payload_len: u16,
    pub color_space: ColorSpace,
    pub reserved: u8,
}

impl VideoChunkHeader {
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame_id.to_be_bytes());
        out.extend_from_slice(&self.timestamp_us.to_be_bytes());
        out.push(self.codec as u8);
        out.push(self.flags);
        out.extend_from_slice(&self.chunk_index.to_be_bytes());
        out.extend_from_slice(&self.total_chunks.to_be_bytes());
        out.extend_from_slice(&self.width.to_be_bytes());
        out.extend_from_slice(&self.height.to_be_bytes());
        out.extend_from_slice(&self.payload_len.to_be_bytes());
        out.push(self.color_space as u8);
        out.push(self.reserved);
    }

    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < VIDEO_CHUNK_HEADER_LEN {
            return None;
        }
        let frame_id = u32::from_be_bytes(buf[0..4].try_into().ok()?);
        let timestamp_us = u64::from_be_bytes(buf[4..12].try_into().ok()?);
        let codec = VideoCodec::from_u8(buf[12])?;
        let flags = buf[13];
        let chunk_index = u16::from_be_bytes(buf[14..16].try_into().ok()?);
        let total_chunks = u16::from_be_bytes(buf[16..18].try_into().ok()?);
        let width = u16::from_be_bytes(buf[18..20].try_into().ok()?);
        let height = u16::from_be_bytes(buf[20..22].try_into().ok()?);
        let payload_len = u16::from_be_bytes(buf[22..24].try_into().ok()?);
        let color_space = match buf[24] {
            1 => ColorSpace::Yuv444FullBt709,
            2 => ColorSpace::Bgra8,
            _ => return None,
        };
        let reserved = buf[25];
        Some(Self {
            frame_id,
            timestamp_us,
            codec,
            flags,
            chunk_index,
            total_chunks,
            width,
            height,
            payload_len,
            color_space,
            reserved,
        })
    }
}

/// A complete reassembled encoded video frame ready for decoding.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub frame_id: u32,
    pub timestamp_us: u64,
    pub codec: VideoCodec,
    pub color_space: ColorSpace,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Split an encoded frame into QUIC datagram-sized chunks.
pub fn chunk_frame(frame: &EncodedFrame, max_datagram_payload: usize) -> Vec<Vec<u8>> {
    let max_chunk = max_datagram_payload
        .saturating_sub(VIDEO_CHUNK_HEADER_LEN)
        .max(256);
    if frame.data.is_empty() {
        return Vec::new();
    }
    let total_chunks = frame.data.len().div_ceil(max_chunk);
    let mut chunks = Vec::with_capacity(total_chunks);
    let flags = if frame.is_keyframe { FLAG_KEYFRAME } else { 0 };

    for (idx, slice) in frame.data.chunks(max_chunk).enumerate() {
        let header = VideoChunkHeader {
            frame_id: frame.frame_id,
            timestamp_us: frame.timestamp_us,
            codec: frame.codec,
            flags,
            chunk_index: idx as u16,
            total_chunks: total_chunks as u16,
            width: frame.width as u16,
            height: frame.height as u16,
            payload_len: slice.len() as u16,
            color_space: frame.color_space,
            reserved: 0,
        };
        let mut pkt = Vec::with_capacity(VIDEO_CHUNK_HEADER_LEN + slice.len());
        header.write_to(&mut pkt);
        pkt.extend_from_slice(slice);
        chunks.push(pkt);
    }
    chunks
}

struct PartialFrame {
    chunks: Vec<Option<Vec<u8>>>,
    received: usize,
}

#[derive(Debug)]
pub enum ReassembleResult {
    Incomplete,
    Complete(EncodedFrame),
    /// A frame was dropped due to packet loss; caller should request an IDR keyframe for inter-frame codecs.
    FrameDropped { dropped_frame_id: u32, completed: Option<EncodedFrame> },
}

/// Reassembles out-of-order UDP/QUIC video chunks with bounded memory and low latency.
pub struct FrameReassembler {
    pending: BTreeMap<u32, PartialFrame>,
    last_completed_id: Option<u32>,
    max_pending_frames: usize,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReassembler {
    pub fn new() -> Self {
        Self {
            pending: BTreeMap::new(),
            last_completed_id: None,
            max_pending_frames: 4,
        }
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.last_completed_id = None;
    }

    pub fn push_chunk(&mut self, packet: &[u8]) -> ReassembleResult {
        let Some(header) = VideoChunkHeader::parse(packet) else {
            return ReassembleResult::Incomplete;
        };
        let payload = &packet[VIDEO_CHUNK_HEADER_LEN..];
        if payload.len() < header.payload_len as usize
            || header.total_chunks == 0
            || header.chunk_index >= header.total_chunks
        {
            return ReassembleResult::Incomplete;
        }
        let payload = &payload[..header.payload_len as usize];

        if let Some(last) = self.last_completed_id {
            if header.frame_id <= last {
                return ReassembleResult::Incomplete;
            }
        }

        let entry = self.pending.entry(header.frame_id).or_insert_with(|| PartialFrame {
            chunks: vec![None; header.total_chunks as usize],
            received: 0,
        });

        let idx = header.chunk_index as usize;
        if idx < entry.chunks.len() && entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload.to_vec());
            entry.received += 1;
        }

        let is_complete = entry.received == entry.chunks.len();
        let mut dropped_id = None;

        let completed = if is_complete {
            let pf = self.pending.remove(&header.frame_id).unwrap();
            let total_len: usize = pf
                .chunks
                .iter()
                .map(|c| c.as_ref().map_or(0, Vec::len))
                .sum();
            let mut data = Vec::with_capacity(total_len);
            for chunk in pf.chunks.into_iter().flatten() {
                data.extend_from_slice(&chunk);
            }

            // Drop any older incomplete frames
            let stale_keys: Vec<u32> = self
                .pending
                .keys()
                .copied()
                .filter(|&k| k < header.frame_id)
                .collect();
            if let Some(&first_stale) = stale_keys.first() {
                dropped_id = Some(first_stale);
            }
            for k in stale_keys {
                self.pending.remove(&k);
            }

            if let Some(last) = self.last_completed_id {
                if header.frame_id > last + 1 && dropped_id.is_none() {
                    dropped_id = Some(last + 1);
                }
            }
            self.last_completed_id = Some(header.frame_id);

            Some(EncodedFrame {
                frame_id: header.frame_id,
                timestamp_us: header.timestamp_us,
                codec: header.codec,
                color_space: header.color_space,
                width: header.width as u32,
                height: header.height as u32,
                is_keyframe: (header.flags & FLAG_KEYFRAME) != 0,
                data,
            })
        } else {
            // Evict oldest incomplete frames if queue grows too deep
            while self.pending.len() > self.max_pending_frames {
                if let Some((&oldest_id, _)) = self.pending.iter().next() {
                    self.pending.remove(&oldest_id);
                    dropped_id = Some(oldest_id);
                }
            }
            None
        };

        match (dropped_id, completed) {
            (Some(dropped_frame_id), completed) => ReassembleResult::FrameDropped {
                dropped_frame_id,
                completed,
            },
            (None, Some(frame)) => ReassembleResult::Complete(frame),
            (None, None) => ReassembleResult::Incomplete,
        }
    }
}
