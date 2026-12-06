use anyhow::Context;

/// Tile edge size in pixels for pure-Rust lossless RGB dirty-rect encoding.
pub const TILE_SIZE: u32 = 64;

/// Pixel rectangle in frame coordinates `[0..width, 0..height)` marking a changed region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Decoded lossless tile update metadata returned by `LosslessTileDecoder::decode`.
#[derive(Debug, Clone)]
pub struct DecodedTileUpdate {
    pub width: u32,
    pub height: u32,
    pub dirty_rects: Vec<DirtyRect>,
    pub is_full_frame: bool,
}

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
        self.encode_with_dirty_rects(bgra, width, height, stride, None, force_full)
    }

    /// Encode a BGRA frame using optional OS capture dirty rects (`dirty_rects`) to skip hashing
    /// untouched tiles. Falls back to full-frame scan when `force_full` is true, dimensions change,
    /// or `dirty_rects` is `None`.
    pub fn encode_with_dirty_rects(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        dirty_rects: Option<&[DirtyRect]>,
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

        // Build candidate tile mask from OS capture dirty rects when available
        let candidate_mask: Option<Vec<bool>> = if !is_keyframe {
            if let Some(rects) = dirty_rects {
                if rects.is_empty() {
                    return Ok(None);
                }
                let mut mask = vec![false; total_tiles];
                let mut any = false;
                for r in rects {
                    let rx0 = r.x.min(width);
                    let ry0 = r.y.min(height);
                    let rx1 = r.x.saturating_add(r.width).min(width);
                    let ry1 = r.y.saturating_add(r.height).min(height);
                    if rx1 <= rx0 || ry1 <= ry0 {
                        continue;
                    }
                    let c0 = rx0 / TILE_SIZE;
                    let c1 = (rx1 - 1) / TILE_SIZE;
                    let r0 = ry0 / TILE_SIZE;
                    let r1 = (ry1 - 1) / TILE_SIZE;
                    for row in r0..=r1.min(rows.saturating_sub(1)) {
                        for col in c0..=c1.min(cols.saturating_sub(1)) {
                            mask[(row * cols + col) as usize] = true;
                            any = true;
                        }
                    }
                }
                if !any {
                    return Ok(None);
                }
                Some(mask)
            } else {
                None
            }
        } else {
            None
        };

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
                let idx = (row * cols + col) as usize;
                if let Some(ref mask) = candidate_mask {
                    if !mask[idx] {
                        continue;
                    }
                }
                let tx = col * TILE_SIZE;
                let tw = (width - tx).min(TILE_SIZE);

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
    /// Returns dimensions, changed dirty rects, and whether a full-frame upload is required.
    pub fn decode(&mut self, compressed: &[u8]) -> anyhow::Result<DecodedTileUpdate> {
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
        let resized = self.width != width || self.height != height || self.rgba.len() != needed;
        if resized {
            self.width = width;
            self.height = height;
            self.rgba.resize(needed, 255);
        }

        let mut cursor = 12usize;
        let dst_stride = (width as usize) * 4;
        let mut dirty_rects = Vec::with_capacity(tile_count as usize);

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

            dirty_rects.push(DirtyRect {
                x: tx as u32,
                y: ty as u32,
                width: tw as u32,
                height: th as u32,
            });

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

        let total_tiles = (width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE)) as usize;
        let is_full_frame = resized || dirty_rects.len().saturating_mul(2) >= total_tiles;

        Ok(DecodedTileUpdate {
            width,
            height,
            dirty_rects,
            is_full_frame,
        })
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
        let u1 = dec.decode(&pkt1).unwrap();
        assert_eq!((u1.width, u1.height), (w, h));
        assert!(u1.is_full_frame);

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
        let u2 = dec.decode(&pkt2).unwrap();
        assert!(!u2.is_full_frame);
        assert_eq!(u2.dirty_rects.len(), 1);
        assert_eq!(u2.dirty_rects[0], DirtyRect { x: 0, y: 0, width: 64, height: 64 });

        // Dirty-rect constrained encode skips untouched regions and updates dirty region bit-exactly
        let target2 = ((66 * w + 70) * 4) as usize;
        bgra[target2] = 99;
        bgra[target2 + 1] = 88;
        bgra[target2 + 2] = 77;
        let hint = [DirtyRect { x: 64, y: 64, width: 64, height: 6 }];
        let (pkt3, is_kf3) = enc
            .encode_with_dirty_rects(&bgra, w, h, (w * 4) as usize, Some(&hint), false)
            .unwrap()
            .unwrap();
        assert!(!is_kf3);
        let u3 = dec.decode(&pkt3).unwrap();
        assert_eq!(u3.dirty_rects.len(), 1);
        assert_eq!(u3.dirty_rects[0].x, 64);
        assert_eq!(u3.dirty_rects[0].y, 64);
        assert_eq!(dec.rgba[target2], 77);
        assert_eq!(dec.rgba[target2 + 1], 88);
        assert_eq!(dec.rgba[target2 + 2], 99);
        dec.decode(&pkt2).unwrap();
        assert_eq!(&dec.rgba[target..target + 4], &[33, 22, 11, 255]);
    }

    #[test]
    fn lossless_dirty_rect_scan_bench_and_colored_1px_table_bit_exact() {
        use std::time::Instant;

        // 2560x1440 synthetic screen with 1px colored table grid & colored small text strokes
        let w = 2560u32;
        let h = 1440u32;
        let stride = (w * 4) as usize;
        let mut bgra = vec![24u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = (y as usize) * stride + (x as usize) * 4;
                let (r, g, b) = if x % 32 == 0 {
                    (255, 60, 60)
                } else if y % 24 == 0 {
                    (60, 220, 255)
                } else if (y % 24 == 10 || y % 24 == 12) && (x & 1 == 0) {
                    (255, 220, 40)
                } else {
                    (18, 22, 28)
                };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }

        let mut enc_full = LosslessTileEncoder::new(1);
        let mut enc_dirty = LosslessTileEncoder::new(1);
        let mut dec = LosslessTileDecoder::new();

        // Prime keyframe on both encoders and verify bit-exact 1px colored grid
        let (kf, _) = enc_full.encode(&bgra, w, h, stride, true).unwrap().unwrap();
        let _ = enc_dirty.encode(&bgra, w, h, stride, true).unwrap().unwrap();
        let u0 = dec.decode(&kf).unwrap();
        assert!(u0.is_full_frame);
        let off_v = (1 * stride) + 32 * 4;
        assert_eq!(&dec.rgba[off_v..off_v + 3], &[255, 60, 60]);
        let off_h = (24 * stride) + 1 * 4;
        assert_eq!(&dec.rgba[off_h..off_h + 3], &[60, 220, 255]);

        // Mutate a 128x64 region (typing a line of colored code = ~0.2% of 2560x1440)
        let dirty = [DirtyRect { x: 200, y: 200, width: 128, height: 64 }];
        let mut full_us = 0u128;
        let mut dirty_us = 0u128;
        for iter in 0..10u8 {
            for y in 200..264u32 {
                for x in 200..328u32 {
                    let off = (y as usize) * stride + (x as usize) * 4;
                    bgra[off] = iter.wrapping_mul(23);
                    bgra[off + 1] = 200;
                    bgra[off + 2] = 255u8.wrapping_sub(iter.wrapping_mul(17));
                }
            }
            let t0 = Instant::now();
            let (p_full, _) = enc_full.encode(&bgra, w, h, stride, false).unwrap().unwrap();
            full_us += t0.elapsed().as_micros();

            let t1 = Instant::now();
            let (p_dirty, _) = enc_dirty
                .encode_with_dirty_rects(&bgra, w, h, stride, Some(&dirty), false)
                .unwrap()
                .unwrap();
            dirty_us += t1.elapsed().as_micros();

            let u = dec.decode(&p_dirty).unwrap();
            assert!(!u.is_full_frame);
            assert!(u.dirty_rects.len() <= 6);
            assert_eq!(p_full.len(), p_dirty.len());
        }
        eprintln!(
            "[PHASE2_LOSSLESS_BENCH] 2560x1440 128x64-change avg: full_scan={:.2}ms dirty_rect={:.2}ms speedup={:.1}x",
            full_us as f64 / 10_000.0,
            dirty_us as f64 / 10_000.0,
            (full_us as f64) / (dirty_us.max(1) as f64)
        );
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
