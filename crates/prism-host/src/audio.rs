//! Low-latency Windows WASAPI Loopback system audio capturer (studio lossless Zstd PCM).

use prism_proto::AudioFrame;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Spawn a background thread capturing desktop audio via WASAPI loopback.
/// Returns `true` if supported on this OS.
pub fn spawn_audio_capture(
    running: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    low_bw: Arc<AtomicBool>,
    tx: mpsc::Sender<AudioFrame>,
) -> bool {
    #[cfg(windows)]
    {
        std::thread::spawn(move || {
            if let Err(e) = win_impl::capture_loop(running, enabled, low_bw, tx) {
                tracing::warn!(error = %e, "WASAPI audio loopback ended");
            }
        });
        true
    }
    #[cfg(target_os = "macos")]
    {
        std::thread::spawn(move || {
            mac_impl::capture_loop(running, enabled, low_bw, tx);
        });
        true
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (running, enabled, low_bw, tx);
        false
    }
}

#[cfg(target_os = "macos")]
mod mac_impl {
    use prism_proto::{compress_pcm_i16, compress_pcm_low_bandwidth_i16, AudioFrame};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;

    extern "C" {
        fn prism_sck_pop_audio(dst: *mut i16, max_samples: i32) -> i32;
    }

    pub fn capture_loop(
        running: Arc<AtomicBool>,
        enabled: Arc<AtomicBool>,
        low_bw: Arc<AtomicBool>,
        tx: mpsc::Sender<AudioFrame>,
    ) {
        const SAMPLE_RATE: u32 = 48_000;
        const TARGET_STEREO_SAMPLES: usize = 960 * 2; // 20ms stereo @ 48kHz
        let mut accum: Vec<i16> = Vec::with_capacity(TARGET_STEREO_SAMPLES * 2);
        let mut scratch = [0i16; 2048];

        while running.load(Ordering::Relaxed) {
            let n = unsafe { prism_sck_pop_audio(scratch.as_mut_ptr(), scratch.len() as i32) };
            if n > 0 {
                if enabled.load(Ordering::Relaxed) {
                    accum.extend_from_slice(&scratch[..n as usize]);
                    while accum.len() >= TARGET_STEREO_SAMPLES {
                        let chunk: Vec<i16> = accum.drain(..TARGET_STEREO_SAMPLES).collect();
                        let has_signal = chunk.iter().any(|&s| s.abs() > 8);
                        if has_signal {
                            let enc = if low_bw.load(Ordering::Relaxed) {
                                compress_pcm_low_bandwidth_i16(&chunk, 2)
                            } else {
                                compress_pcm_i16(&chunk)
                            };
                            if let Ok(compressed_pcm) = enc {
                                let ts = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros() as u64;
                                let _ = tx.try_send(AudioFrame {
                                    sample_rate: SAMPLE_RATE,
                                    channels: 2,
                                    timestamp_us: ts,
                                    compressed_pcm,
                                });
                            }
                        }
                    }
                } else {
                    accum.clear();
                }
            } else {
                std::thread::sleep(Duration::from_millis(8));
            }
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use anyhow::{Context, Result};
    use prism_proto::{compress_pcm_i16, compress_pcm_low_bandwidth_i16, AudioFrame};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;
    use tracing::info;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::core::GUID;
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;

    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    pub fn capture_loop(
        running: Arc<AtomicBool>,
        enabled: Arc<AtomicBool>,
        low_bw: Arc<AtomicBool>,
        tx: mpsc::Sender<AudioFrame>,
    ) -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _com_guard = ComGuard;

            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("create MMDeviceEnumerator")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint")?;
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            let mix_ptr: *mut WAVEFORMATEX = audio_client.GetMixFormat()?;
            if mix_ptr.is_null() {
                anyhow::bail!("WASAPI mix format null");
            }
            let fmt = *mix_ptr;
            let sample_rate = fmt.nSamplesPerSec;
            let channels = fmt.nChannels;
            let bits_per_sample = fmt.wBitsPerSample;

            let is_float = if fmt.wFormatTag as u32 == WAVE_FORMAT_IEEE_FLOAT {
                true
            } else if fmt.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE {
                let ext = *(mix_ptr as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                sub == SUBTYPE_IEEE_FLOAT
            } else {
                false
            };

            // 40ms ring buffer duration (100ns units)
            let buffer_duration = 400_000i64;
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    buffer_duration,
                    0,
                    mix_ptr,
                    None,
                )
                .context("IAudioClient::Initialize loopback")?;
            CoTaskMemFree(Some(mix_ptr as *const _));

            let capture_client: IAudioCaptureClient = audio_client.GetService()?;
            audio_client.Start()?;

            info!(
                sample_rate,
                channels,
                bits_per_sample,
                is_float,
                "WASAPI system audio loopback started"
            );

            // Accumulate ~20ms of stereo i16 samples per QUIC packet
            let target_stereo_samples = ((sample_rate as usize) / 50) * 2;
            let mut accum: Vec<i16> = Vec::with_capacity(target_stereo_samples * 2);

            while running.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(8));
                if !enabled.load(Ordering::Relaxed) {
                    accum.clear();
                    // Still drain WASAPI buffer so it doesn't overflow while muted
                    while let Ok(pkt_len) = capture_client.GetNextPacketSize() {
                        if pkt_len == 0 {
                            break;
                        }
                        let mut data_ptr = std::ptr::null_mut();
                        let mut num_frames = 0u32;
                        let mut flags = 0u32;
                        if capture_client
                            .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                            .is_ok()
                        {
                            let _ = capture_client.ReleaseBuffer(num_frames);
                        } else {
                            break;
                        }
                    }
                    continue;
                }

                while let Ok(pkt_len) = capture_client.GetNextPacketSize() {
                    if pkt_len == 0 {
                        break;
                    }
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        None,
                        None,
                    )?;

                    let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                    if !is_silent && !data_ptr.is_null() && num_frames > 0 {
                        let ch = channels.max(1) as usize;
                        if is_float && bits_per_sample == 32 {
                            let slice = std::slice::from_raw_parts(
                                data_ptr as *const f32,
                                (num_frames as usize) * ch,
                            );
                            for frame in slice.chunks_exact(ch) {
                                let l = frame[0];
                                let r = if ch >= 2 { frame[1] } else { l };
                                accum.push((l.clamp(-1.0, 1.0) * 32767.0) as i16);
                                accum.push((r.clamp(-1.0, 1.0) * 32767.0) as i16);
                            }
                        } else if bits_per_sample == 16 {
                            let slice = std::slice::from_raw_parts(
                                data_ptr as *const i16,
                                (num_frames as usize) * ch,
                            );
                            for frame in slice.chunks_exact(ch) {
                                let l = frame[0];
                                let r = if ch >= 2 { frame[1] } else { l };
                                accum.push(l);
                                accum.push(r);
                            }
                        }
                    }
                    capture_client.ReleaseBuffer(num_frames)?;
                }

                if accum.len() >= target_stereo_samples {
                    // Skip completely silent packets (0 bandwidth when quiet!)
                    let has_signal = accum.iter().any(|&s| s.abs() > 8);
                    if has_signal {
                        let enc_res = if low_bw.load(Ordering::Relaxed) {
                            compress_pcm_low_bandwidth_i16(&accum, 2)
                        } else {
                            compress_pcm_i16(&accum)
                        };
                        if let Ok(compressed_pcm) = enc_res {
                            let ts = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_micros() as u64;
                            let _ = tx.try_send(AudioFrame {
                                sample_rate,
                                channels: 2,
                                timestamp_us: ts,
                                compressed_pcm,
                            });
                        }
                    }
                    accum.clear();
                }
            }

            let _ = audio_client.Stop();
            Ok(())
        }
    }
}
