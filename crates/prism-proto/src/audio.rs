use anyhow::Context;

/// Magic header identifying low-bandwidth Stereo IMA-ADPCM + Zstd payload (~260 kbps, <0.2ms latency).
/// Payloads without this header are decoded as legacy/lossless Zstd-compressed i16 PCM (~900 kbps).
const ADPCM_MAGIC: [u8; 4] = *b"PAD1";

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Audio frame carried over QUIC (48kHz stereo interleaved, ~10-20ms per packet).
/// Automatically supports studio-lossless Zstd PCM on LAN and low-bandwidth IMA-ADPCM+Zstd on WAN.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub sample_rate: u32,
    pub channels: u16,
    pub timestamp_us: u64,
    /// Compressed audio payload (either raw Zstd PCM or `PAD1` + Zstd IMA-ADPCM).
    pub compressed_pcm: Vec<u8>,
}

/// Compress interleaved `i16` PCM samples with Zstd level 1 (~0.1ms latency, studio lossless for LAN).
pub fn compress_pcm_i16(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        raw.extend_from_slice(&s.to_le_bytes());
    }
    zstd::bulk::compress(&raw, 1).context("zstd compress audio pcm")
}

/// Compress interleaved `i16` PCM samples using 4-bit IMA-ADPCM + Zstd (~3.5x-4x smaller for WAN/hotspot).
pub fn compress_pcm_low_bandwidth_i16(samples: &[i16], channels: u16) -> anyhow::Result<Vec<u8>> {
    let ch = (channels as usize).clamp(1, 2);
    if samples.len() < ch * 2 {
        return compress_pcm_i16(samples);
    }
    let frames = samples.len() / ch;
    let mut adpcm = Vec::with_capacity(8 + ch * 4 + frames * ch / 2);
    adpcm.extend_from_slice(&(ch as u16).to_le_bytes());
    adpcm.extend_from_slice(&(frames as u32).to_le_bytes());

    let mut pred = [0i32; 2];
    let mut idx = [0i32; 2];
    for c in 0..ch {
        pred[c] = samples[c] as i32;
        adpcm.extend_from_slice(&samples[c].to_le_bytes());
        adpcm.push(0u8); // initial step index
    }

    let mut pending_nibble: Option<u8> = None;
    for f in 1..frames {
        for c in 0..ch {
            let sample = samples[f * ch + c] as i32;
            let step = IMA_STEP_TABLE[idx[c] as usize];
            let mut diff = sample - pred[c];
            let mut nibble = 0u8;
            if diff < 0 {
                nibble |= 8;
                diff = -diff;
            }
            let mut vpdiff = step >> 3;
            if diff >= step {
                nibble |= 4;
                diff -= step;
                vpdiff += step;
            }
            if diff >= (step >> 1) {
                nibble |= 2;
                diff -= step >> 1;
                vpdiff += step >> 1;
            }
            if diff >= (step >> 2) {
                nibble |= 1;
                vpdiff += step >> 2;
            }
            if (nibble & 8) != 0 {
                pred[c] = (pred[c] - vpdiff).clamp(-32768, 32767);
            } else {
                pred[c] = (pred[c] + vpdiff).clamp(-32768, 32767);
            }
            idx[c] = (idx[c] + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);

            if let Some(lo) = pending_nibble.take() {
                adpcm.push(lo | (nibble << 4));
            } else {
                pending_nibble = Some(nibble);
            }
        }
    }
    if let Some(lo) = pending_nibble {
        adpcm.push(lo);
    }

    let compressed = zstd::bulk::compress(&adpcm, 1).context("zstd compress adpcm audio")?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(&ADPCM_MAGIC);
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Decompress either a lossless Zstd PCM payload or a low-bandwidth `PAD1` IMA-ADPCM payload back to `f32` samples.
pub fn decompress_pcm_to_f32(compressed: &[u8]) -> anyhow::Result<Vec<f32>> {
    if compressed.len() >= 4 && compressed[0..4] == ADPCM_MAGIC {
        let raw = zstd::stream::decode_all(&compressed[4..]).context("zstd decompress adpcm")?;
        if raw.len() < 6 {
            return Ok(Vec::new());
        }
        let ch = (u16::from_le_bytes([raw[0], raw[1]]) as usize).clamp(1, 2);
        let frames = u32::from_le_bytes([raw[2], raw[3], raw[4], raw[5]]) as usize;
        let header_end = 6 + ch * 3;
        if raw.len() < header_end || frames == 0 || frames > 48_000 {
            return Ok(Vec::new());
        }
        let mut pred = [0i32; 2];
        let mut idx = [0i32; 2];
        let mut out = Vec::with_capacity(frames * ch);
        for c in 0..ch {
            let off = 6 + c * 3;
            pred[c] = i16::from_le_bytes([raw[off], raw[off + 1]]) as i32;
            idx[c] = (raw[off + 2] as i32).clamp(0, 88);
            out.push(pred[c] as f32 / 32768.0);
        }
        let nibbles = &raw[header_end..];
        let mut nib_pos = 0usize;
        for _ in 1..frames {
            for c in 0..ch {
                let byte_idx = nib_pos / 2;
                if byte_idx >= nibbles.len() {
                    out.push(pred[c] as f32 / 32768.0);
                    continue;
                }
                let byte = nibbles[byte_idx];
                let nibble = if nib_pos % 2 == 0 {
                    byte & 0x0F
                } else {
                    (byte >> 4) & 0x0F
                };
                nib_pos += 1;

                let step = IMA_STEP_TABLE[idx[c] as usize];
                let mut vpdiff = step >> 3;
                if (nibble & 4) != 0 {
                    vpdiff += step;
                }
                if (nibble & 2) != 0 {
                    vpdiff += step >> 1;
                }
                if (nibble & 1) != 0 {
                    vpdiff += step >> 2;
                }
                if (nibble & 8) != 0 {
                    pred[c] = (pred[c] - vpdiff).clamp(-32768, 32767);
                } else {
                    pred[c] = (pred[c] + vpdiff).clamp(-32768, 32767);
                }
                idx[c] = (idx[c] + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
                out.push(pred[c] as f32 / 32768.0);
            }
        }
        return Ok(out);
    }

    let raw = zstd::stream::decode_all(compressed).context("zstd decompress audio pcm")?;
    let count = raw.len() / 2;
    let mut out = Vec::with_capacity(count);
    for chunk in raw.chunks_exact(2) {
        let s = i16::from_le_bytes([chunk[0], chunk[1]]);
        out.push(s as f32 / 32768.0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_audio_roundtrip() {
        let samples: Vec<i16> = (0..960)
            .map(|i| (((i as f32 * 0.1).sin()) * 20000.0) as i16)
            .collect();
        let comp = compress_pcm_i16(&samples).unwrap();
        let dec = decompress_pcm_to_f32(&comp).unwrap();
        assert_eq!(dec.len(), samples.len());
        for (&orig, &f) in samples.iter().zip(dec.iter()) {
            let back = (f * 32768.0).round() as i16;
            assert!((orig as i32 - back as i32).abs() <= 1);
        }
    }

    #[test]
    fn low_bandwidth_adpcm_roundtrip() {
        let samples: Vec<i16> = (0..1920)
            .map(|i| (((i as f32 * 0.05).sin()) * 18000.0) as i16)
            .collect();
        let comp = compress_pcm_low_bandwidth_i16(&samples, 2).unwrap();
        let lossless = compress_pcm_i16(&samples).unwrap();
        assert!(comp.len() < lossless.len());
        let dec = decompress_pcm_to_f32(&comp).unwrap();
        assert_eq!(dec.len(), samples.len());
    }
}
