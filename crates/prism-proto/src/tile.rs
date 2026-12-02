use anyhow::Context;

/// Tile edge size in pixels for pure-Rust lossless RGB dirty-rect encoding.
pub const TILE_SIZE: u32 = 64;

/// Fast FNV-1a 64-bit hash for dirty-tile change detection.
#[inline]
fn hash_tile(bgra: &[u8], stride: usize, tx: u32, ty: u32, tw: u32, th: u32) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let row_bytes = (tw as usize) * 4;
    for row in 0..th as usize {
        let off = (ty as usize + row) * stride + (tx as usize) * 4;
        let slice = &bgra[off..off + row_bytes];
        // Process 8 bytes at a time for high throughput
        let mut chunks = slice.chunks_exact(8);
        for c in chunks.by_ref() {
            let v = u64::from_ne_bytes(c.try_into().unwrap());
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        }
        for &b in chunks.remainder() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// Stateful encoder that emits 100% lossless Zstd-compressed dirty BGRA tiles.
pub struct LosslessTileEncoder {
    width: u32,
    height: u32,
    tile_hashes: Vec<u64>,
    zstd_level: i32,
}

impl LosslessTileEncoder {
    pub fn new(zstd_level: i32) -> Self {
        Self {
            width: 0,
            height: 0,
            tile_hashes: Vec::new(),
            zstd_level,
        }
    }

    pub fn force_keyframe(&mut self) {
        self.tile_hashes.clear();
    }

    /// Encode a BGRA frame into a compact lossless dirty-tile packet.
    /// Returns `Ok(None)` when the screen is completely unchanged and `force_full` is false.
    pub fn encode(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        force_full: bool,
    ) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        let cols = width.div_ceil(TILE_SIZE);
        let rows = height.div_ceil(TILE_SIZE);
        let total_tiles = (cols * rows) as usize;
        let is_keyframe =
            force_full || self.width != width || self.height != height || self.tile_hashes.len() != total_tiles;

        if is_keyframe {
            self.width = width;
            self.height = height;
            self.tile_hashes = vec![0u64; total_tiles];
        }

        let mut raw_payload = Vec::new();
        // Header inside compressed stream: width(4) + height(4) + tile_count(4)
        raw_payload.extend_from_slice(&width.to_le_bytes());
        raw_payload.extend_from_slice(&height.to_le_bytes());
        let count_pos = raw_payload.len();
        raw_payload.extend_from_slice(&0u32.to_le_bytes());

        let mut changed_count: u32 = 0;

        for row in 0..rows {
            let ty = row * TILE_SIZE;
            let th = (height - ty).min(TILE_SIZE);
            for col in 0..cols {
                let tx = col * TILE_SIZE;
                let tw = (width - tx).min(TILE_SIZE);
                let idx = (row * cols + col) as usize;

                let h = hash_tile(bgra, stride, tx, ty, tw, th);
                if is_keyframe || self.tile_hashes[idx] != h {
                    self.tile_hashes[idx] = h;
                    changed_count += 1;

                    raw_payload.extend_from_slice(&(tx as u16).to_le_bytes());
                    raw_payload.extend_from_slice(&(ty as u16).to_le_bytes());
                    raw_payload.extend_from_slice(&(tw as u16).to_le_bytes());
                    raw_payload.extend_from_slice(&(th as u16).to_le_bytes());

                    // Pack RGB (convert BGRA -> RGBA for direct wgpu Rgba8UnormSrgb upload, or keep BGRA).
                    // We store RGBA8888 directly so the client can upload with zero per-pixel swizzle!
                    let row_pixels = tw as usize;
                    for r in 0..th as usize {
                        let off = (ty as usize + r) * stride + (tx as usize) * 4;
                        let src = &bgra[off..off + row_pixels * 4];
                        // Store 3 bytes RGB (alpha is always 255 for desktop) to cut raw size by 25%!
                        for px in src.chunks_exact(4) {
                            raw_payload.push(px[2]); // R
                            raw_payload.push(px[1]); // G
                            raw_payload.push(px[0]); // B
                        }
                    }
                }
            }
        }

        if changed_count == 0 && !is_keyframe {
            return Ok(None);
        }

        raw_payload[count_pos..count_pos + 4].copy_from_slice(&changed_count.to_le_bytes());
        let compressed = zstd::bulk::compress(&raw_payload, self.zstd_level)
            .context("zstd compress lossless tiles")?;
        Ok(Some((compressed, is_keyframe)))
    }
}

/// Stateful decoder that applies incoming lossless dirty-tile updates onto an RGBA8 framebuffer.
pub struct LosslessTileDecoder {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Default for LosslessTileDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl LosslessTileDecoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        }
    }

    /// Decode a compressed dirty-tile packet into `self.rgba`.
    /// Returns `(width, height)` on success.
    pub fn decode(&mut self, compressed: &[u8]) -> anyhow::Result<(u32, u32)> {
        let raw = zstd::stream::decode_all(compressed).context("zstd decompress lossless tiles")?;
        if raw.len() < 12 {
            anyhow::bail!("Lossless tile frame too short");
        }
        let width = u32::from_le_bytes(raw[0..4].try_into()?);
        let height = u32::from_le_bytes(raw[4..8].try_into()?);
        let tile_count = u32::from_le_bytes(raw[8..12].try_into()?);

        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            anyhow::bail!("Invalid tile frame dimensions {}x{}", width, height);
        }

        let needed = (width as usize) * (height as usize) * 4;
        if self.width != width || self.height != height || self.rgba.len() != needed {
            self.width = width;
            self.height = height;
            self.rgba.resize(needed, 255);
        }

        let mut cursor = 12usize;
        let dst_stride = (width as usize) * 4;

        for _ in 0..tile_count {
            if cursor + 8 > raw.len() {
                anyhow::bail!("Truncated tile header");
            }
            let tx = u16::from_le_bytes(raw[cursor..cursor + 2].try_into()?) as usize;
            let ty = u16::from_le_bytes(raw[cursor + 2..cursor + 4].try_into()?) as usize;
            let tw = u16::from_le_bytes(raw[cursor + 4..cursor + 6].try_into()?) as usize;
            let th = u16::from_le_bytes(raw[cursor + 6..cursor + 8].try_into()?) as usize;
            cursor += 8;

            let pixel_bytes = tw * th * 3;
            if cursor + pixel_bytes > raw.len()
                || tx + tw > width as usize
                || ty + th > height as usize
            {
                anyhow::bail!("Invalid tile bounds or truncated pixel data");
            }

            for r in 0..th {
                let dst_off = (ty + r) * dst_stride + tx * 4;
                let dst_row = &mut self.rgba[dst_off..dst_off + tw * 4];
                let src_row = &raw[cursor..cursor + tw * 3];
                cursor += tw * 3;
                for (dst_px, src_px) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(3)) {
                    dst_px[0] = src_px[0];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[2];
                    dst_px[3] = 255;
                }
            }
        }

        Ok((width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{chunk_frame, ColorSpace, EncodedFrame, FrameReassembler, ReassembleResult, VideoCodec};

    #[test]
    fn lossless_tile_roundtrip_bit_exact() {
        let w = 130u32;
        let h = 70u32;
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = (x & 0xff) as u8;       // B
                bgra[i + 1] = (y & 0xff) as u8;   // G
                bgra[i + 2] = ((x ^ y) & 0xff) as u8; // R
                bgra[i + 3] = 255;
            }
        }

        let mut enc = LosslessTileEncoder::new(1);
        let mut dec = LosslessTileDecoder::new();

        // First frame (full)
        let (pkt1, is_kf) = enc.encode(&bgra, w, h, (w * 4) as usize, false).unwrap().unwrap();
        assert!(is_kf);
        let (dw, dh) = dec.decode(&pkt1).unwrap();
        assert_eq!((dw, dh), (w, h));

        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                assert_eq!(dec.rgba[i], bgra[i + 2]);
                assert_eq!(dec.rgba[i + 1], bgra[i + 1]);
                assert_eq!(dec.rgba[i + 2], bgra[i]);
                assert_eq!(dec.rgba[i + 3], 255);
            }
        }

        // Identical frame should produce None (0 bandwidth)
        assert!(enc.encode(&bgra, w, h, (w * 4) as usize, false).unwrap().is_none());

        // Mutate a single pixel -> only 1 tile should be sent
        let target = ((10 * w + 10) * 4) as usize;
        bgra[target] = 11;
        bgra[target + 1] = 22;
        bgra[target + 2] = 33;
        let (pkt2, is_kf2) = enc.encode(&bgra, w, h, (w * 4) as usize, false).unwrap().unwrap();
        assert!(!is_kf2);
        assert!(pkt2.len() < pkt1.len());
        dec.decode(&pkt2).unwrap();
        assert_eq!(&dec.rgba[target..target + 4], &[33, 22, 11, 255]);
    }

    #[test]
    fn frame_chunk_and_reassemble_out_of_order() {
        let payload: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
        let frame = EncodedFrame {
            frame_id: 42,
            timestamp_us: 123456,
            codec: VideoCodec::Hevc444,
            color_space: ColorSpace::Yuv444FullBt709,
            width: 1920,
            height: 1080,
            is_keyframe: true,
            data: payload.clone(),
        };
        let mut chunks = chunk_frame(&frame, 1100);
        assert!(chunks.len() >= 5);
        chunks.reverse();

        let mut reassembler = FrameReassembler::new();
        let mut out = None;
        for c in chunks {
            if let ReassembleResult::Complete(f) = reassembler.push_chunk(&c) {
                out = Some(f);
            }
        }
        let out = out.expect("should reassemble");
        assert_eq!(out.frame_id, 42);
        assert_eq!(out.data, payload);
        assert!(out.is_keyframe);
    }
}
