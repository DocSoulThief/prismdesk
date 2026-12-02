//! Cross-platform low-latency studio audio playback via `cpal` (CoreAudio on macOS, WASAPI on Windows).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{bounded, Sender};
use parking_lot::Mutex;
use prism_proto::{decompress_pcm_to_f32, AudioFrame};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

/// Thread-safe (`Send + Sync`) handle to a dedicated OS audio playback thread.
/// Keeps non-`Send` `cpal::Stream` strictly owned by the audio thread.
pub struct AudioPlayer {
    tx: Sender<AudioFrame>,
    muted: Arc<AtomicBool>,
}

impl AudioPlayer {
    pub fn new() -> Self {
        let (tx, rx) = bounded::<AudioFrame>(16);
        let muted = Arc::new(AtomicBool::new(false));
        let muted_bg = muted.clone();

        std::thread::spawn(move || {
            let ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(16384)));
            let mut out_sample_rate = 48_000u32;
            let _stream = match init_stream(ring.clone(), muted_bg.clone(), &mut out_sample_rate) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!(error = %e, "Audio output device unavailable; continuing muted");
                    None
                }
            };

            while let Ok(frame) = rx.recv() {
                if muted_bg.load(Ordering::Relaxed) {
                    ring.lock().clear();
                    continue;
                }
                let Ok(samples) = decompress_pcm_to_f32(&frame.compressed_pcm) else {
                    continue;
                };

                let mut q = ring.lock();
                // Keep max jitter buffer ~60ms so audio stays locked to video
                let max_stereo_samples = ((out_sample_rate as usize) * 60 / 1000) * 2;
                if q.len() + samples.len() > max_stereo_samples {
                    let excess = (q.len() + samples.len()).saturating_sub(max_stereo_samples);
                    let drop_n = (excess & !1).min(q.len());
                    q.drain(0..drop_n);
                }

                if frame.sample_rate == out_sample_rate || frame.sample_rate == 0 {
                    q.extend(samples);
                } else {
                    let in_frames = samples.len() / 2;
                    if in_frames < 2 {
                        continue;
                    }
                    let ratio = frame.sample_rate as f64 / out_sample_rate as f64;
                    let out_frames = ((in_frames as f64) / ratio).round() as usize;
                    for i in 0..out_frames {
                        let src_pos = (i as f64) * ratio;
                        let idx = (src_pos.floor() as usize).min(in_frames - 2);
                        let frac = (src_pos - idx as f64) as f32;
                        let l = samples[idx * 2] * (1.0 - frac) + samples[(idx + 1) * 2] * frac;
                        let r =
                            samples[idx * 2 + 1] * (1.0 - frac) + samples[(idx + 1) * 2 + 1] * frac;
                        q.push_back(l);
                        q.push_back(r);
                    }
                }
            }
        });

        Self { tx, muted }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn push_frame(&self, frame: &AudioFrame) {
        if !self.muted.load(Ordering::Relaxed) {
            let _ = self.tx.try_send(frame.clone());
        }
    }
}

fn init_stream(
    ring: Arc<Mutex<VecDeque<f32>>>,
    muted: Arc<AtomicBool>,
    out_sample_rate: &mut u32,
) -> anyhow::Result<cpal::Stream> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no default audio output device"))?;
    let def_cfg = device.default_output_config()?;
    let channels = def_cfg.channels().max(1) as usize;
    *out_sample_rate = def_cfg.sample_rate().0;

    let cfg: cpal::StreamConfig = def_cfg.into();
    let stream = device.build_output_stream(
        &cfg,
        move |data: &mut [f32], _| {
            if muted.load(Ordering::Relaxed) {
                data.fill(0.0);
                return;
            }
            let mut q = ring.lock();
            for frame in data.chunks_mut(channels) {
                let l = q.pop_front().unwrap_or(0.0);
                let r = q.pop_front().unwrap_or(l);
                frame[0] = l;
                if channels >= 2 {
                    frame[1] = r;
                }
                for ch in frame.iter_mut().skip(2) {
                    *ch = 0.0;
                }
            }
        },
        |err| warn!(error = %err, "cpal output stream error"),
        None,
    )?;
    stream.play()?;
    info!(
        sample_rate = *out_sample_rate,
        channels,
        "Cross-platform studio audio output initialized"
    );
    Ok(stream)
}
