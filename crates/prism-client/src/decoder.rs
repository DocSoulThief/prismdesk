use anyhow::{anyhow, Context, Result};
use prism_proto::{DirtyRect, EncodedFrame, LosslessTileDecoder, VideoCodec};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::thread;
use tracing::info;

/// Decoded frame ready for direct GPU upload in `wgpu`.
#[derive(Debug, Clone)]
pub enum DecodedFrame {
    /// Planar Full-Range BT.709 YUV 4:4:4 (each plane is `width * height` bytes).
    Yuv444 {
        width: u32,
        height: u32,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    },
    /// Bit-exact RGBA8 framebuffer from pure-Rust Lossless RGB Tile decoder.
    /// `dirty_rects = None` means upload full texture; `Some(rects)` uploads only changed sub-regions.
    Rgba8 {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        dirty_rects: Option<Vec<DirtyRect>>,
    },
    /// Native BGRA8 framebuffer directly from Apple VideoToolbox (zero CPU swizzle!).
    #[allow(dead_code)]
    Bgra8 {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    /// Zero-copy macOS IOSurface-backed CVPixelBuffer imported directly as a Metal texture.
    #[cfg(target_os = "macos")]
    MetalSurface(Arc<crate::videotoolbox::RetainedPixelBuffer>),
}

/// Locate `ffmpeg` on PATH or in standard Winget/system folders.
pub fn find_ffmpeg() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("ffmpeg")))
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    if let Ok(out) = Command::new("ffmpeg").arg("-version").output() {
        if out.status.success() {
            return Some(PathBuf::from("ffmpeg"));
        }
    }

    #[cfg(windows)]
    {
        let mut candidates = Vec::new();
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let winget_pkgs = PathBuf::from(&local).join("Microsoft\\WinGet\\Packages");
            if let Ok(entries) = std::fs::read_dir(&winget_pkgs) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.contains("ffmpeg") {
                        let p = entry.path();
                        candidates.push(p.join("bin\\ffmpeg.exe"));
                        if let Ok(subs) = std::fs::read_dir(&p) {
                            for sub in subs.flatten() {
                                candidates.push(sub.path().join("bin\\ffmpeg.exe"));
                            }
                        }
                    }
                }
            }
            candidates.push(PathBuf::from(&local).join("Microsoft\\WinGet\\Links\\ffmpeg.exe"));
        }
        candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
        candidates.push(PathBuf::from(r"C:\Program Files\ffmpeg\bin\ffmpeg.exe"));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("ffmpeg.exe"));
            }
        }
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mut candidates = Vec::new();
        candidates.push(PathBuf::from("/opt/homebrew/bin/ffmpeg"));
        candidates.push(PathBuf::from("/usr/local/bin/ffmpeg"));
        candidates.push(PathBuf::from("/opt/local/bin/ffmpeg"));
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for p in ["/usr/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/snap/bin/ffmpeg"] {
            let c = PathBuf::from(p);
            if c.is_file() {
                return Some(c);
            }
        }
    }

    None
}

/// The timestamp belongs to this particular source frame, even for async FFmpeg output.
pub type FrameCallback = Arc<dyn Fn(DecodedFrame, u64) + Send + Sync>;

/// Client-side decoder for lossless tiles, native macOS VideoToolbox, and FFmpeg.
pub struct VideoDecoderEngine {
    ffmpeg_path: Option<PathBuf>,
    on_frame: FrameCallback,
    tile_decoder: LosslessTileDecoder,
    #[cfg(target_os = "macos")]
    vt_decoder: Option<crate::videotoolbox::VideoToolboxDecoder>,
    #[cfg(target_os = "macos")]
    vt_failed_for_codec: Option<VideoCodec>,
    pipe: Option<FfmpegPipeDecoder>,
    active_codec: Option<VideoCodec>,
    active_dims: (u32, u32),
}

impl VideoDecoderEngine {
    pub fn new(on_frame: FrameCallback) -> Self {
        Self {
            ffmpeg_path: find_ffmpeg(),
            on_frame,
            tile_decoder: LosslessTileDecoder::new(),
            #[cfg(target_os = "macos")]
            vt_decoder: None,
            #[cfg(target_os = "macos")]
            vt_failed_for_codec: None,
            pipe: None,
            active_codec: None,
            active_dims: (0, 0),
        }
    }

    /// Pre-warm the FFmpeg/VideoToolbox decoder pipeline immediately after `AuthResponse`
    /// (in parallel with the host capturing and encoding frame #1) so first-frame decode
    /// avoids 200–400ms of subprocess startup on the critical path.
    pub fn prewarm(&mut self, codec: VideoCodec, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        match codec {
            VideoCodec::LosslessRgbTile => {
                self.active_codec = Some(codec);
                self.active_dims = (width, height);
            }
            VideoCodec::Hevc444 | VideoCodec::H264_444 | VideoCodec::HevcHardware => {
                #[cfg(target_os = "macos")]
                {
                    let prefer_ffmpeg =
                        codec != VideoCodec::HevcHardware && self.ffmpeg_path.is_some();
                    if !prefer_ffmpeg && self.vt_failed_for_codec != Some(codec) {
                        self.vt_decoder =
                            Some(crate::videotoolbox::VideoToolboxDecoder::new(codec));
                        self.active_codec = Some(codec);
                        self.active_dims = (width, height);
                        return;
                    }
                }
                if let Some(ref ff) = self.ffmpeg_path {
                    if let Ok(pipe) = FfmpegPipeDecoder::spawn(
                        ff,
                        codec,
                        width,
                        height,
                        self.on_frame.clone(),
                    ) {
                        self.pipe = Some(pipe);
                        self.active_codec = Some(codec);
                        self.active_dims = (width, height);
                        info!(?codec, width, height, "Pre-warmed FFmpeg video decoder pipeline");
                    }
                }
            }
        }
    }

    /// Push an encoded frame; decoded frames are delivered immediately via `on_frame` with zero queue stall.
    pub fn decode(&mut self, frame: &EncodedFrame) -> Result<()> {
        match frame.codec {
            VideoCodec::LosslessRgbTile => {
                // Keep any active hardware HEVC / 4:4:4 decoder warm so hybrid static lossless
                // refinement frames can interleave with zero tear-down or stutter when motion resumes!
                let prev_dims = (self.tile_decoder.width, self.tile_decoder.height);
                let update = self.tile_decoder.decode(&frame.data)?;
                let (w, h) = (update.width, update.height);
                let dirty_rects = if frame.is_keyframe || update.is_full_frame || prev_dims != (w, h) {
                    None
                } else {
                    Some(update.dirty_rects)
                };
                (self.on_frame)(DecodedFrame::Rgba8 {
                    width: w,
                    height: h,
                    rgba: self.tile_decoder.rgba.clone(),
                    dirty_rects,
                }, frame.timestamp_us);
                Ok(())
            }
            VideoCodec::Hevc444 | VideoCodec::H264_444 | VideoCodec::HevcHardware => {
                // On macOS, prefer native Apple VideoToolbox hardware decoding (no FFmpeg required!)
                #[cfg(target_os = "macos")]
                {
                    // A 4:4:4 stream may be rejected or subsampled by a native
                    // Main-profile decoder. Keep all three planes at full resolution.
                    let prefer_ffmpeg = frame.codec != VideoCodec::HevcHardware
                        && self.ffmpeg_path.is_some();
                    if !prefer_ffmpeg && self.vt_failed_for_codec != Some(frame.codec) {
                        if self.vt_decoder.is_none() || self.active_codec != Some(frame.codec) {
                            self.pipe = None;
                            self.vt_decoder =
                                Some(crate::videotoolbox::VideoToolboxDecoder::new(frame.codec));
                            self.active_codec = Some(frame.codec);
                            self.active_dims = (frame.width, frame.height);
                        }
                        if let Some(ref mut vt) = self.vt_decoder {
                            match vt.decode_annex_b(&frame.data) {
                                Ok(Some(decoded)) => {
                                    (self.on_frame)(decoded, frame.timestamp_us);
                                    return Ok(());
                                }
                                Ok(None) => return Ok(()),
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        codec = ?frame.codec,
                                        "Apple VideoToolbox could not decode this profile; trying FFmpeg fallback"
                                    );
                                    self.vt_decoder = None;
                                    self.vt_failed_for_codec = Some(frame.codec);
                                }
                            }
                        }
                    }
                }

                let need_respawn = self.pipe.is_none()
                    || self.active_codec != Some(frame.codec)
                    || self.active_dims != (frame.width, frame.height);

                if need_respawn {
                    let ff = self.ffmpeg_path.as_ref().ok_or_else(|| {
                        anyhow!("当前编码需要 FFmpeg。可切换到 Lossless RGB 模式")
                    })?;
                    self.pipe = Some(FfmpegPipeDecoder::spawn(
                        ff,
                        frame.codec,
                        frame.width,
                        frame.height,
                        self.on_frame.clone(),
                    )?);
                    self.active_codec = Some(frame.codec);
                    self.active_dims = (frame.width, frame.height);
                }

                if let Some(ref mut pipe) = self.pipe {
                    if let Err(err) = pipe.push_packet(&frame.data, frame.timestamp_us) {
                        self.pipe = None;
                        return Err(err);
                    }
                }
                Ok(())
            }
        }
    }
}

// Keep timestamps bounded independently of the video pipe. A burst may fill
// the metadata ring before the decoder outputs anything. Preserve ordering
// with a gap count so late pictures never inherit a newer picture's time.
#[derive(Default)]
struct FrameTimes {
    recent: std::collections::VecDeque<u64>,
    missing: usize,
}

impl FrameTimes {
    const CAPACITY: usize = 128;

    fn push(&mut self, host_us: u64) {
        if self.recent.len() == Self::CAPACITY {
            self.recent.pop_front();
            self.missing = self.missing.saturating_add(1);
        }
        self.recent.push_back(host_us);
    }

    fn pop(&mut self) -> u64 {
        if self.missing > 0 {
            self.missing -= 1;
            return 0;
        }
        self.recent.pop_front().unwrap_or_default()
    }
}

struct FfmpegPipeDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
    timestamps: Arc<parking_lot::Mutex<FrameTimes>>,
    codec: VideoCodec,
}

impl FfmpegPipeDecoder {
    fn spawn(
        ffmpeg: &PathBuf,
        codec: VideoCodec,
        width: u32,
        height: u32,
        on_frame: FrameCallback,
    ) -> Result<Self> {
        let in_fmt = match codec {
            VideoCodec::Hevc444 | VideoCodec::HevcHardware => "hevc",
            VideoCodec::H264_444 => "h264",
            VideoCodec::LosslessRgbTile => unreachable!(),
        };

        let mut cmd = Command::new(ffmpeg);
        // Codec is known and a static desktop may only send one small keyframe.
        // Retain that packet and keep format probing at its minimum.
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-fflags",
            "discardcorrupt",
            "-flags",
            "low_delay",
            "-probesize",
            "32",
            "-analyzeduration",
            "1",
            "-fpsprobesize",
            "0",
        ]);
        let auto_hwaccel = cfg!(windows) && codec == VideoCodec::HevcHardware;
        if auto_hwaccel {
            // Let the native HEVC decoder select an accelerator. The separate
            // CUVID decoder can hold the only keyframe of a static desktop.
            cmd.args(["-hwaccel", "auto"]);
        }
        cmd.args(["-thread_type", "slice", "-threads", "8"]);
        cmd.args(["-f", in_fmt, "-i", "pipe:0"]);
        if codec == VideoCodec::HevcHardware {
            // 4:2:0 hardware stream needs explicit Full-Range BT.709 chroma upsampling to yuv444p
            cmd.args([
                "-vf",
                "scale=out_range=full:out_color_matrix=bt709,format=yuv444p",
            ]);
        }
        cmd.args([
            // Keep one decoded image per packet across frame-rate changes.
            // A constant-rate output would repeat old frames or discard new ones.
            "-fps_mode",
            "passthrough",
            // Frame-threaded rawvideo output queues up a lone desktop frame.
            "-threads:v",
            "1",
            "-flush_packets",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv444p",
            "pipe:1",
        ]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn ffmpeg decoder ({in_fmt})"))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("missing decoder stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("missing decoder stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("missing decoder stderr"))?;

        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                tracing::warn!(target: "ffmpeg_dec", "{line}");
            }
        });

        // The host disables B frames. With passthrough, raw output and input
        // packets have the same order. Bound metadata even if a decoder stalls.
        let timestamps = Arc::new(parking_lot::Mutex::new(FrameTimes::default()));
        let frame_times = timestamps.clone();
        let plane_size = (width as usize) * (height as usize);
        thread::spawn(move || {
            let mut stdout = stdout;
            loop {
                let mut y = vec![0u8; plane_size];
                let mut u = vec![0u8; plane_size];
                let mut v = vec![0u8; plane_size];
                if stdout.read_exact(&mut y).is_err()
                    || stdout.read_exact(&mut u).is_err()
                    || stdout.read_exact(&mut v).is_err()
                {
                    break;
                }
                // Immediately push decoded frame to renderer & wake UI (zero channel polling lag!)
                let host_us = frame_times.lock().pop();
                on_frame(DecodedFrame::Yuv444 { width, height, y, u, v }, host_us);
            }
        });

        info!(?codec, width, height, auto_hwaccel, "FFmpeg video decoder started");
        Ok(Self {
            child,
            stdin: Some(stdin),
            timestamps,
            codec,
        })
    }

    fn push_packet(&mut self, data: &[u8], host_us: u64) -> Result<()> {
        self.timestamps.lock().push(host_us);
        if let Some(ref mut stdin) = self.stdin {
            stdin.write_all(data).context("write bitstream to ffmpeg decoder")?;
            match self.codec {
                VideoCodec::Hevc444 | VideoCodec::HevcHardware => {
                    const HEVC_AUD: [u8; 7] = [0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50];
                    stdin.write_all(&HEVC_AUD)?;
                }
                VideoCodec::H264_444 => {
                    const H264_AUD: [u8; 6] = [0x00, 0x00, 0x00, 0x01, 0x09, 0xF0];
                    stdin.write_all(&H264_AUD)?;
                }
                VideoCodec::LosslessRgbTile => {}
            }
            stdin.flush()?;
        }
        Ok(())
    }
}

impl Drop for FfmpegPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn missing_timestamps_never_block_playback_or_shift_later_samples() {
        let mut times = FrameTimes::default();
        for i in 1..=FrameTimes::CAPACITY + 10 {
            times.push(i as u64);
        }
        assert_eq!(times.recent.len(), FrameTimes::CAPACITY);
        for _ in 0..10 {
            assert_eq!(times.pop(), 0);
        }
        for i in 11..=FrameTimes::CAPACITY + 10 {
            assert_eq!(times.pop(), i as u64);
        }
        times.push(555);
        assert_eq!(times.pop(), 555);
    }

    #[test]
    fn ffmpeg_decodes_one_static_hevc_keyframe_without_eof() -> Result<()> {
        let Some(ffmpeg) = find_ffmpeg() else {
            return Ok(());
        };
        let encoders = Command::new(&ffmpeg).args(["-hide_banner", "-encoders"]).output()?;
        if !String::from_utf8_lossy(&encoders.stdout).contains("libx265") {
            return Ok(());
        }

        let keyframe = |fps: u32| -> Result<Vec<u8>> {
            let encoded = Command::new(&ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c=black:s=64x64:r={fps}"),
                    "-frames:v",
                    "1",
                    "-c:v",
                    "libx265",
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-x265-params",
                    "aud=1:repeat-headers=1:info=0:pools=1",
                    "-f",
                    "hevc",
                    "pipe:1",
                ])
                .output()?;
            assert!(encoded.status.success(), "{}", String::from_utf8_lossy(&encoded.stderr));
            assert!(!encoded.stdout.is_empty() && encoded.stdout.len() < 4096);
            Ok(encoded.stdout)
        };
        let fast = keyframe(120)?;
        let slow = keyframe(30)?;

        let (tx, rx) = mpsc::channel();
        let mut decoder = FfmpegPipeDecoder::spawn(
            &ffmpeg,
            VideoCodec::Hevc444,
            64,
            64,
            Arc::new(move |frame, stamp| {
                let _ = tx.send((frame, stamp));
            }),
        )?;
        decoder.push_packet(&fast, 123)?;
        let (frame, timestamp) = rx.recv_timeout(Duration::from_secs(3))?;
        assert_eq!(timestamp, 123);
        assert!(matches!(frame, DecodedFrame::Yuv444 { width: 64, height: 64, .. }));

        // The decoder stays open when the host changes only the frame rate.
        // Each packet must produce one image, including directly after a switch.
        for (i, packet) in [&slow, &slow, &slow, &slow, &fast, &fast].iter().enumerate() {
            decoder.push_packet(packet, i as u64)?;
            assert_eq!(rx.recv_timeout(Duration::from_secs(3))?.1, i as u64);
        }
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ), "decoder duplicated frames on refresh change");
        drop(decoder);

        // The OS pipe can absorb a burst of compressed packets while FFmpeg
        // is still starting. Telemetry must never restart the decoder.
        let (times_tx, times_rx) = mpsc::channel();
        let mut burst = FfmpegPipeDecoder::spawn(
            &ffmpeg,
            VideoCodec::Hevc444,
            64,
            64,
            Arc::new(move |_, stamp| { let _ = times_tx.send(stamp); }),
        )?;
        for stamp in 1..=48 {
            burst.push_packet(&fast, stamp)?;
        }
        for stamp in 1..=48 {
            assert_eq!(times_rx.recv_timeout(Duration::from_secs(3))?, stamp);
        }

        // Verify pre-warmed 4:4:4 decoder delivers the first static keyframe well under 150ms
        let (pw_tx, pw_rx) = mpsc::channel();
        let mut engine = VideoDecoderEngine::new(Arc::new(move |frame, stamp| {
            let _ = pw_tx.send((frame, stamp, std::time::Instant::now()));
        }));
        engine.prewarm(VideoCodec::Hevc444, 64, 64);
        // Simulate parallel host capture/encode time (~150ms) while pre-warm finishes
        std::thread::sleep(Duration::from_millis(180));
        let t0 = std::time::Instant::now();
        engine.decode(&EncodedFrame {
            frame_id: 1,
            timestamp_us: 999,
            codec: VideoCodec::Hevc444,
            color_space: prism_proto::ColorSpace::Yuv444FullBt709,
            width: 64,
            height: 64,
            is_keyframe: true,
            data: fast,
        })?;
        let (_, stamp, done_at) = pw_rx.recv_timeout(Duration::from_secs(2))?;
        let first_ms = done_at.duration_since(t0).as_secs_f64() * 1000.0;
        assert_eq!(stamp, 999);
        eprintln!("[OPT1_PREWARM_444] pre-warmed first_decode_ms={first_ms:.2}ms");
        assert!(
            first_ms < 150.0,
            "pre-warmed 4:4:4 first frame should decode under 150ms, got {first_ms:.2}ms"
        );

        // Verify hybrid mode: interleaving a LosslessRgbTile static refinement frame keeps the
        // FFmpeg video decoder alive without respawning!
        let mut tile_enc = prism_proto::LosslessTileEncoder::new(1);
        let bgra = vec![200u8; 64 * 64 * 4];
        let (tile_pkt, is_kf) = tile_enc.encode(&bgra, 64, 64, 64 * 4, true)?.unwrap();
        assert!(engine.pipe.is_some());
        engine.decode(&EncodedFrame {
            frame_id: 2,
            timestamp_us: 1000,
            codec: VideoCodec::LosslessRgbTile,
            color_space: prism_proto::ColorSpace::Bgra8,
            width: 64,
            height: 64,
            is_keyframe: is_kf,
            data: tile_pkt,
        })?;
        assert!(
            engine.pipe.is_some(),
            "hybrid lossless refinement must NOT tear down the active HEVC/444 decoder"
        );
        let (refined, r_stamp, _) = pw_rx.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(r_stamp, 1000);
        assert!(matches!(refined, DecodedFrame::Rgba8 { width: 64, height: 64, .. }));
        Ok(())
    }
}
