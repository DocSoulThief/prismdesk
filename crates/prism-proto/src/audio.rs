use anyhow::Context;

/// Lossless Zstd-compressed PCM audio frame (48kHz stereo 16-bit interleaved PCM, ~10-20ms per packet).
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub sample_rate: u32,
    pub channels: u16,
    pub timestamp_us: u64,
    /// Zstd-compressed little-endian `i16` interleaved PCM samples.
    pub compressed_pcm: Vec<u8>,
}

/// Compress interleaved `i16` PCM samples with Zstd level 1 (~0.1ms latency, studio lossless).
pub fn compress_pcm_i16(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    let mut raw = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        raw.extend_from_slice(&s.to_le_bytes());
    }
    zstd::bulk::compress(&raw, 1).context("zstd compress audio pcm")
}

/// Decompress a lossless Zstd PCM payload back to interleaved `f32` samples in `[-1.0, 1.0]`.
pub fn decompress_pcm_to_f32(compressed: &[u8]) -> anyhow::Result<Vec<f32>> {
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
}
