use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use prism_proto::{ColorSpace, EncodedFrame, LosslessTileEncoder, StreamConfig, VideoCodec};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

/// Locate `ffmpeg` on PATH or in standard Winget / system installation folders.
pub fn find_ffmpeg() -> Option<PathBuf> {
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
                        // Look up to 2 levels deep for bin/ffmpeg.exe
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
            let winget_links = PathBuf::from(&local).join("Microsoft\\WinGet\\Links\\ffmpeg.exe");
            candidates.push(winget_links);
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
        for p in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }

    None
}

#[derive(Debug, Clone)]
pub struct EncoderCapabilities {
    pub ffmpeg_path: Option<PathBuf>,
    pub hevc_backend: Option<String>,
    pub h264_backend: Option<String>,
    pub available_codecs: Vec<VideoCodec>,
}

/// Probe the system for hardware (NVENC) and software 4:4:4 FFmpeg encoders.
pub fn detect_capabilities() -> EncoderCapabilities {
    let ffmpeg_path = find_ffmpeg();
    let mut hevc_backend = None;
    let mut h264_backend = None;
    let mut available = Vec::new();

    if let Some(ref ff) = ffmpeg_path {
        // Test HEVC 4:4:4: prefer NVIDIA NVENC hardware, fall back to libx265
        if probe_ffmpeg_444(ff, "hevc_nvenc") {
            hevc_backend = Some("hevc_nvenc".to_string());
        } else if probe_ffmpeg_444(ff, "libx265") {
            hevc_backend = Some("libx265".to_string());
        }

        // Test H.264 4:4:4: prefer NVIDIA NVENC hardware, fall back to libx264
        if probe_ffmpeg_444(ff, "h264_nvenc") {
            h264_backend = Some("h264_nvenc".to_string());
        } else if probe_ffmpeg_444(ff, "libx264") {
            h264_backend = Some("libx264".to_string());
        }

        if hevc_backend.is_some() {
            available.push(VideoCodec::Hevc444);
            available.push(VideoCodec::HevcHardware);
        }
        if h264_backend.is_some() {
            available.push(VideoCodec::H264_444);
        }
    }

    #[cfg(target_os = "macos")]
    {
        // Apple Silicon / Intel native VideoToolbox HEVC hardware encoder (zero ffmpeg dependency!)
        if !available.contains(&VideoCodec::HevcHardware) {
            available.insert(0, VideoCodec::HevcHardware);
        }
    }

    // Pure-Rust 100% lossless RGB tile engine is ALWAYS available
    available.push(VideoCodec::LosslessRgbTile);

    info!(
        ffmpeg = ?ffmpeg_path,
        hevc = ?hevc_backend,
        h264 = ?h264_backend,
        "Detected 4:4:4 encoder backends"
    );

    EncoderCapabilities {
        ffmpeg_path,
        hevc_backend,
        h264_backend,
        available_codecs: available,
    }
}

fn probe_ffmpeg_444(ffmpeg: &PathBuf, encoder_name: &str) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:r=30:d=0.05",
        "-vf",
        "scale=in_range=full:out_range=full:out_color_matrix=bt709,format=yuv444p",
        "-c:v",
        encoder_name,
        "-pix_fmt",
        "yuv444p",
    ]);
    if encoder_name == "libx264" {
        cmd.args(["-profile:v", "high444"]);
    }
    cmd.args(["-f", "null", "-"]);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    matches!(cmd.status(), Ok(s) if s.success())
}

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Active video encoder handling both FFmpeg 4:4:4 (NVENC/x264/x265) and pure-Rust Lossless RGB Tiles.
pub struct VideoEncoderEngine {
    caps: EncoderCapabilities,
    config: StreamConfig,
    width: u32,
    height: u32,
    frame_id: u32,
    backend: ActiveBackend,
}

enum ActiveBackend {
    Lossless(LosslessTileEncoder),
    Ffmpeg(FfmpegPipeEncoder),
    #[cfg(target_os = "macos")]
    MacVt(mac_vt_impl::MacVtHevcEncoder),
}

impl VideoEncoderEngine {
    pub fn new(caps: EncoderCapabilities, config: StreamConfig, width: u32, height: u32) -> Result<Self> {
        let mut effective_cfg = config;
        if !caps.available_codecs.contains(&effective_cfg.codec) {
            effective_cfg.codec = caps
                .available_codecs
                .first()
                .copied()
                .unwrap_or(VideoCodec::LosslessRgbTile);
        }

        let backend = Self::create_backend(&caps, effective_cfg, width, height)?;
        Ok(Self {
            caps,
            config: effective_cfg,
            width,
            height,
            frame_id: 1,
            backend,
        })
    }

    pub fn active_codec(&self) -> VideoCodec {
        self.config.codec
    }

    pub fn color_space(&self) -> ColorSpace {
        match self.config.codec {
            VideoCodec::LosslessRgbTile => ColorSpace::Bgra8,
            VideoCodec::Hevc444 | VideoCodec::H264_444 | VideoCodec::HevcHardware => {
                ColorSpace::Yuv444FullBt709
            }
        }
    }

    fn create_backend(
        caps: &EncoderCapabilities,
        config: StreamConfig,
        width: u32,
        height: u32,
    ) -> Result<ActiveBackend> {
        match config.codec {
            VideoCodec::LosslessRgbTile => Ok(ActiveBackend::Lossless(LosslessTileEncoder::new(1))),
            VideoCodec::Hevc444 | VideoCodec::HevcHardware => {
                #[cfg(target_os = "macos")]
                if config.codec == VideoCodec::HevcHardware {
                    return Ok(ActiveBackend::MacVt(mac_vt_impl::MacVtHevcEncoder::new(
                        width, height, config,
                    )?));
                }
                let ff = caps
                    .ffmpeg_path
                    .as_ref()
                    .ok_or_else(|| anyhow!("ffmpeg not installed"))?;
                let enc = caps
                    .hevc_backend
                    .as_deref()
                    .ok_or_else(|| anyhow!("No HEVC encoder available"))?;
                Ok(ActiveBackend::Ffmpeg(FfmpegPipeEncoder::spawn(
                    ff,
                    enc,
                    config.codec,
                    width,
                    height,
                    config,
                )?))
            }
            VideoCodec::H264_444 => {
                let ff = caps
                    .ffmpeg_path
                    .as_ref()
                    .ok_or_else(|| anyhow!("ffmpeg not installed"))?;
                let enc = caps
                    .h264_backend
                    .as_deref()
                    .ok_or_else(|| anyhow!("No H.264 4:4:4 encoder available"))?;
                Ok(ActiveBackend::Ffmpeg(FfmpegPipeEncoder::spawn(
                    ff,
                    enc,
                    VideoCodec::H264_444,
                    width,
                    height,
                    config,
                )?))
            }
        }
    }

    pub fn reconfigure(&mut self, config: StreamConfig, width: u32, height: u32) -> Result<()> {
        let mut effective = config;
        if !self.caps.available_codecs.contains(&effective.codec) {
            effective.codec = self
                .caps
                .available_codecs
                .first()
                .copied()
                .unwrap_or(VideoCodec::LosslessRgbTile);
        }
        info!(
            codec = ?effective.codec,
            bitrate_kbps = effective.bitrate_kbps,
            fps = effective.target_fps,
            cq = effective.cq,
            width,
            height,
            "Reconfiguring 4:4:4 encoder"
        );
        self.backend = Self::create_backend(&self.caps, effective, width, height)?;
        self.config = effective;
        self.width = width;
        self.height = height;
        Ok(())
    }

    /// Encode one BGRA frame and return zero or more completed `EncodedFrame`s.
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        if width != self.width || height != self.height {
            self.reconfigure(self.config, width, height)?;
        }

        let ts = now_us();
        match &mut self.backend {
            ActiveBackend::Lossless(enc) => {
                if let Some((data, is_kf)) =
                    enc.encode(bgra, width, height, (width * 4) as usize, force_keyframe)?
                {
                    let id = self.frame_id;
                    self.frame_id = self.frame_id.wrapping_add(1).max(1);
                    Ok(vec![EncodedFrame {
                        frame_id: id,
                        timestamp_us: ts,
                        codec: VideoCodec::LosslessRgbTile,
                        color_space: ColorSpace::Bgra8,
                        width,
                        height,
                        is_keyframe: is_kf,
                        data,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }
            #[cfg(target_os = "macos")]
            ActiveBackend::MacVt(enc) => {
                if let Some((data, is_kf)) = enc.encode_bgra(bgra, width, height, force_keyframe)? {
                    let id = self.frame_id;
                    self.frame_id = self.frame_id.wrapping_add(1).max(1);
                    Ok(vec![EncodedFrame {
                        frame_id: id,
                        timestamp_us: ts,
                        codec: VideoCodec::HevcHardware,
                        color_space: ColorSpace::Yuv444FullBt709,
                        width,
                        height,
                        is_keyframe: is_kf,
                        data,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }
            ActiveBackend::Ffmpeg(_) => {
                if force_keyframe {
                    self.reconfigure(self.config, width, height)?;
                }
                let aus = match &mut self.backend {
                    ActiveBackend::Ffmpeg(pipe) => pipe.push_frame(bgra)?,
                    _ => Vec::new(),
                };
                let mut frames = Vec::with_capacity(aus.len());
                for (au_data, is_kf) in aus {
                    let id = self.frame_id;
                    self.frame_id = self.frame_id.wrapping_add(1).max(1);
                    frames.push(EncodedFrame {
                        frame_id: id,
                        timestamp_us: ts,
                        codec: self.config.codec,
                        color_space: ColorSpace::Yuv444FullBt709,
                        width,
                        height,
                        is_keyframe: is_kf,
                        data: au_data,
                    });
                }
                Ok(frames)
            }
        }
    }
}

fn is_444_codec(codec: VideoCodec) -> bool {
    matches!(codec, VideoCodec::Hevc444 | VideoCodec::H264_444)
}

/// Persistent low-latency FFmpeg child process encoding raw BGRA -> Annex-B HEVC/H.264 YUV 4:4:4.
struct FfmpegPipeEncoder {
    child: Child,
    stdin: Option<ChildStdin>,
    au_rx: Receiver<(Vec<u8>, bool)>,
    alive: Arc<AtomicBool>,
    warmed_up: bool,
}

impl FfmpegPipeEncoder {
    fn spawn(
        ffmpeg: &PathBuf,
        encoder_name: &str,
        codec: VideoCodec,
        width: u32,
        height: u32,
        config: StreamConfig,
    ) -> Result<Self> {
        let fps = config.target_fps.max(15).min(240);
        let gop = (fps as u32) * 4;
        let bitrate_k = config.bitrate_kbps.max(2_000);
        // Tight single-frame VBV cap prevents Wi-Fi bursts when opening/closing windows!
        let vbv_buf_k = (bitrate_k / 15).clamp(400, 1_200);
        let cq = config.cq.clamp(0, 35);
        // In ULL VBR mode, cq=22 gives crisp 2K text at ~1-4 Mbps idle and bursts smoothly to maxrate on motion,
        // eliminating CBR filler padding that floods Wi-Fi / Tailscale links!
        let nv_cq = if is_444_codec(codec) { cq.max(16) } else { cq.max(22) };

        let is_444 = is_444_codec(codec);
        let is_nvenc = matches!(encoder_name, "hevc_nvenc" | "h264_nvenc");

        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-threads",
            "1",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
        ]);

        if is_nvenc && is_444 {
            // 100% GPU CUDA color conversion BGRA -> YUV 4:4:4 (eliminates 15-25ms CPU swscale!)
            cmd.args(["-init_hw_device", "cuda=cu", "-filter_hw_device", "cu"]);
        }

        cmd.args([
            "-f",
            "rawvideo",
            "-pixel_format",
            if is_nvenc { "bgr0" } else { "bgra" },
            "-video_size",
            &format!("{width}x{height}"),
            "-framerate",
            &fps.to_string(),
            "-i",
            "pipe:0",
        ]);

        if is_nvenc {
            if is_444 {
                cmd.args([
                    "-vf",
                    "hwupload_cuda,scale_cuda=format=yuv444p",
                    "-c:v",
                    encoder_name,
                ]);
            } else {
                // Zero-swscale direct GPU bgr0 -> NVENC Hardware Main (0ms CPU color conversion!)
                cmd.args(["-c:v", encoder_name, "-pix_fmt", "bgr0"]);
            }
            cmd.args([
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-rc",
                "vbr",
                "-cq",
                &nv_cq.to_string(),
                "-b:v",
                "0",
                "-maxrate",
                &format!("{bitrate_k}k"),
                "-bufsize",
                &format!("{vbv_buf_k}k"),
                "-bf",
                "0",
                "-g",
                &gop.to_string(),
                "-aud",
                "1",
                "-zerolatency",
                "1",
                "-rc-lookahead",
                "0",
                "-no-scenecut",
                "1",
                "-delay",
                "0",
                "-forced-idr",
                "1",
                "-spatial-aq",
                "0",
                "-temporal-aq",
                "0",
            ]);
        } else {
            let (vf_str, pix_fmt) = if is_444 {
                (
                    "scale=in_range=full:out_range=full:out_color_matrix=bt709,format=yuv444p",
                    "yuv444p",
                )
            } else {
                (
                    "scale=in_range=full:out_range=full:out_color_matrix=bt709,format=yuv420p",
                    "yuv420p",
                )
            };
            cmd.args([
                "-vf",
                vf_str,
                "-c:v",
                encoder_name,
                "-pix_fmt",
                pix_fmt,
                "-color_range",
                "pc",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-bf",
                "0",
                "-g",
                &gop.to_string(),
            ]);
            if encoder_name == "libx264" {
                cmd.args([
                    "-profile:v",
                    if is_444 { "high444" } else { "high" },
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-crf",
                    &cq.to_string(),
                    "-maxrate",
                    &format!("{bitrate_k}k"),
                    "-bufsize",
                    &format!("{vbv_buf_k}k"),
                    "-x264-params",
                    "aud=1:repeat-headers=1",
                ]);
            } else if encoder_name == "libx265" {
                cmd.args([
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-crf",
                    &cq.to_string(),
                    "-x265-params",
                    "aud=1:repeat-headers=1:bframes=0",
                ]);
            }
        }

        let out_fmt = match codec {
            VideoCodec::Hevc444 | VideoCodec::HevcHardware => "hevc",
            VideoCodec::H264_444 => "h264",
            VideoCodec::LosslessRgbTile => unreachable!(),
        };

        cmd.args(["-flush_packets", "1", "-f", out_fmt, "pipe:1"]);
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
            .with_context(|| format!("spawn ffmpeg encoder ({encoder_name})"))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("missing ffmpeg stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("missing ffmpeg stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("missing ffmpeg stderr"))?;

        let alive = Arc::new(AtomicBool::new(true));

        // Drain stderr so ffmpeg never blocks on a full stderr pipe
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                debug!(target: "ffmpeg_enc", "{line}");
            }
        });

        // Raw byte reader thread -> feeds splitter thread with tight queue (zero bloat)
        let (chunk_tx, chunk_rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = bounded(8);
        let alive_reader = alive.clone();
        thread::spawn(move || {
            let mut stdout = stdout;
            let mut buf = vec![0u8; 65536];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if chunk_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            alive_reader.store(false, Ordering::Relaxed);
        });

        // Annex-B Access Unit splitter thread with 400us idle-frame flush (ultra-low latency)
        let (au_tx, au_rx) = bounded(2);
        thread::spawn(move || {
            let mut splitter = AnnexBAuSplitter::new(codec);
            loop {
                match chunk_rx.recv_timeout(Duration::from_micros(400)) {
                    Ok(bytes) => {
                        for au in splitter.push(&bytes) {
                            if au_tx.send(au).is_err() {
                                return;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(au) = splitter.flush_if_has_vcl() {
                            if au_tx.send(au).is_err() {
                                return;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        if let Some(au) = splitter.flush_if_has_vcl() {
                            let _ = au_tx.send(au);
                        }
                        break;
                    }
                }
            }
        });

        info!(encoder_name, ?codec, width, height, bitrate_k, fps, cq, "FFmpeg 4:4:4 encoder started");

        Ok(Self {
            child,
            stdin: Some(stdin),
            au_rx,
            alive,
            warmed_up: false,
        })
    }

    fn push_frame(&mut self, bgra: &[u8]) -> Result<Vec<(Vec<u8>, bool)>> {
        if !self.alive.load(Ordering::Relaxed) {
            anyhow::bail!("ffmpeg encoder exited unexpectedly");
        }
        if let Some(ref mut stdin) = self.stdin {
            stdin.write_all(bgra).context("write raw BGRA frame to ffmpeg")?;
            stdin.flush()?;
        }

        let mut out = Vec::new();
        // Lock-step 1-in-1-out wait: prevents capture from piling stale frames into FFmpeg's stdin pipe!
        let wait_ms = if self.warmed_up { 120 } else { 500 };
        match self.au_rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(au) => {
                self.warmed_up = true;
                out.push(au);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("ffmpeg encoder output closed");
            }
        }
        // Drain any additional immediately ready AUs
        while let Ok(au) = self.au_rx.try_recv() {
            self.warmed_up = true;
            out.push(au);
        }
        Ok(out)
    }
}

impl Drop for FfmpegPipeEncoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 100% GPU VRAM zero-copy desktop capture + NVENC encoder (`ddagrab` D3D11 -> `hevc_nvenc`).
/// Eliminates all 14.75 MB/frame CPU readbacks and Windows pipe copies (~15-25ms lower latency,
/// effortless 120/144 FPS), with `draw_mouse=0` for 0ms client-side hardware cursor rendering.
pub struct ZeroCopyDdaEncoder {
    child: Child,
    au_rx: Receiver<(Vec<u8>, bool)>,
    alive: Arc<AtomicBool>,
    initial_au: Option<(Vec<u8>, bool)>,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    frame_id: u32,
}

impl ZeroCopyDdaEncoder {
    pub fn try_spawn(
        caps: &EncoderCapabilities,
        monitor_index: u32,
        width: u32,
        height: u32,
        config: StreamConfig,
        draw_mouse: bool,
    ) -> Result<Self> {
        #[cfg(not(windows))]
        {
            let _ = (caps, monitor_index, width, height, config, draw_mouse);
            anyhow::bail!("ddagrab zero-copy is Windows-only");
        }

        #[cfg(windows)]
        {
            if config.codec != VideoCodec::HevcHardware {
                anyhow::bail!("zero-copy D3D11 ddagrab currently targets HevcHardware");
            }
            let ff = caps
                .ffmpeg_path
                .as_ref()
                .ok_or_else(|| anyhow!("ffmpeg not installed"))?;
            if caps.hevc_backend.as_deref() != Some("hevc_nvenc") {
                anyhow::bail!("hevc_nvenc not available");
            }

            let fps = config.target_fps.max(15).min(240);
            let gop = (fps as u32) * 4;
            let bitrate_k = config.bitrate_kbps.max(2_000);
            let vbv_buf_k = (bitrate_k / 15).clamp(400, 1_200);
            let nv_cq = config.cq.clamp(16, 35).max(22);
            let draw_flag = if draw_mouse { 1 } else { 0 };
            let filter = format!(
                "ddagrab=output_idx={monitor_index}:framerate={fps}:draw_mouse={draw_flag}:dup_frames=0"
            );

            let mut cmd = Command::new(ff);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "warning",
                "-threads",
                "1",
                "-fflags",
                "nobuffer",
                "-flags",
                "low_delay",
                "-filter_complex",
                &filter,
                "-c:v",
                "hevc_nvenc",
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-rc",
                "vbr",
                "-cq",
                &nv_cq.to_string(),
                "-b:v",
                "0",
                "-maxrate",
                &format!("{bitrate_k}k"),
                "-bufsize",
                &format!("{vbv_buf_k}k"),
                "-bf",
                "0",
                "-g",
                &gop.to_string(),
                "-aud",
                "1",
                "-zerolatency",
                "1",
                "-rc-lookahead",
                "0",
                "-no-scenecut",
                "1",
                "-delay",
                "0",
                "-forced-idr",
                "1",
                "-spatial-aq",
                "0",
                "-temporal-aq",
                "0",
                "-flush_packets",
                "1",
                "-f",
                "hevc",
                "pipe:1",
            ]);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);

            let mut child = cmd
                .spawn()
                .context("spawn zero-copy ddagrab -> hevc_nvenc")?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("missing ddagrab stdout"))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| anyhow!("missing ddagrab stderr"))?;

            let alive = Arc::new(AtomicBool::new(true));

            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    debug!(target: "ffmpeg_dda", "{line}");
                }
            });

            let (chunk_tx, chunk_rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = bounded(8);
            let alive_reader = alive.clone();
            thread::spawn(move || {
                let mut stdout = stdout;
                let mut buf = vec![0u8; 65536];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if chunk_tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                alive_reader.store(false, Ordering::Relaxed);
            });

            let (au_tx, au_rx) = bounded(2);
            thread::spawn(move || {
                let mut splitter = AnnexBAuSplitter::new(VideoCodec::HevcHardware);
                loop {
                    match chunk_rx.recv_timeout(Duration::from_micros(400)) {
                        Ok(bytes) => {
                            for au in splitter.push(&bytes) {
                                if au_tx.send(au).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if let Some(au) = splitter.flush_if_has_vcl() {
                                if au_tx.send(au).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            if let Some(au) = splitter.flush_if_has_vcl() {
                                let _ = au_tx.send(au);
                            }
                            break;
                        }
                    }
                }
            });

            // Verify first GPU zero-copy keyframe arrives within 800ms; otherwise cleanly fall back
            let first_au = match au_rx.recv_timeout(Duration::from_millis(800)) {
                Ok(au) => au,
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!("ddagrab zero-copy did not emit initial frame within 800ms");
                }
            };

            info!(
                monitor_index,
                width,
                height,
                fps,
                bitrate_k,
                draw_mouse,
                "GPU zero-copy ddagrab -> hevc_nvenc pipeline active!"
            );

            Ok(Self {
                child,
                au_rx,
                alive,
                initial_au: Some(first_au),
                width,
                height,
                codec: VideoCodec::HevcHardware,
                frame_id: 1,
            })
        }
    }

    /// Wait up to `timeout` for the next GPU-encoded frame. Returns `Ok(None)` on idle timeout.
    pub fn recv_frame(&mut self, timeout: Duration) -> Result<Option<EncodedFrame>> {
        if let Some((data, is_kf)) = self.initial_au.take() {
            let id = self.frame_id;
            self.frame_id = self.frame_id.wrapping_add(1).max(1);
            return Ok(Some(EncodedFrame {
                frame_id: id,
                timestamp_us: now_us(),
                codec: self.codec,
                color_space: ColorSpace::Yuv444FullBt709,
                width: self.width,
                height: self.height,
                is_keyframe: is_kf,
                data,
            }));
        }

        if !self.alive.load(Ordering::Relaxed) {
            anyhow::bail!("ddagrab zero-copy encoder exited");
        }

        match self.au_rx.recv_timeout(timeout) {
            Ok((data, is_kf)) => {
                let id = self.frame_id;
                self.frame_id = self.frame_id.wrapping_add(1).max(1);
                Ok(Some(EncodedFrame {
                    frame_id: id,
                    timestamp_us: now_us(),
                    codec: self.codec,
                    color_space: ColorSpace::Yuv444FullBt709,
                    width: self.width,
                    height: self.height,
                    is_keyframe: is_kf,
                    data,
                }))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("ddagrab zero-copy output stream closed");
            }
        }
    }
}

impl Drop for ZeroCopyDdaEncoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Splits a raw Annex-B HEVC or H.264 byte stream into complete Access Units (1 frame per AU).
struct AnnexBAuSplitter {
    codec: VideoCodec,
    raw_buf: Vec<u8>,
    current_au: Vec<u8>,
    has_vcl: bool,
    current_is_keyframe: bool,
}

impl AnnexBAuSplitter {
    fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            raw_buf: Vec::with_capacity(256 * 1024),
            current_au: Vec::with_capacity(256 * 1024),
            has_vcl: false,
            current_is_keyframe: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<(Vec<u8>, bool)> {
        self.raw_buf.extend_from_slice(bytes);
        let mut completed = Vec::new();

        // Find all Annex-B start codes (`00 00 01` or `00 00 00 01`)
        let starts = find_start_codes(&self.raw_buf);
        if starts.len() < 2 {
            return completed;
        }

        // Process all complete NAL units up to the last start code (keep tail in raw_buf)
        for i in 0..starts.len() - 1 {
            let (pos, sc_len) = starts[i];
            let (next_pos, _) = starts[i + 1];
            if next_pos <= pos + sc_len {
                continue;
            }
            let nal = &self.raw_buf[pos..next_pos];
            Self::ingest_nal_into(
                self.codec,
                &mut self.current_au,
                &mut self.has_vcl,
                &mut self.current_is_keyframe,
                nal,
                sc_len,
                &mut completed,
            );
        }

        let last_start = starts[starts.len() - 1].0;
        self.raw_buf.drain(0..last_start);
        completed
    }

    /// Flush the tail NAL + current AU when the encoder goes momentarily idle (end of burst).
    fn flush_if_has_vcl(&mut self) -> Option<(Vec<u8>, bool)> {
        let starts = find_start_codes(&self.raw_buf);
        if let Some(&(pos, sc_len)) = starts.first() {
            if pos == 0 && self.raw_buf.len() > sc_len {
                let tail = std::mem::take(&mut self.raw_buf);
                let mut completed = Vec::new();
                Self::ingest_nal_into(
                    self.codec,
                    &mut self.current_au,
                    &mut self.has_vcl,
                    &mut self.current_is_keyframe,
                    &tail,
                    sc_len,
                    &mut completed,
                );
                if let Some(first) = completed.into_iter().next() {
                    return Some(first);
                }
            }
        }
        if self.has_vcl && !self.current_au.is_empty() {
            let au = std::mem::take(&mut self.current_au);
            let is_kf = self.current_is_keyframe;
            self.has_vcl = false;
            self.current_is_keyframe = false;
            return Some((au, is_kf));
        }
        None
    }

    fn ingest_nal_into(
        codec: VideoCodec,
        current_au: &mut Vec<u8>,
        has_vcl: &mut bool,
        current_is_keyframe: &mut bool,
        nal: &[u8],
        sc_len: usize,
        out: &mut Vec<(Vec<u8>, bool)>,
    ) {
        let header_byte = nal[sc_len];
        let (is_aud, is_param, is_vcl, is_idr, is_first_slice) = match codec {
            VideoCodec::Hevc444 | VideoCodec::HevcHardware => {
                let nal_type = (header_byte >> 1) & 0x3f;
                let aud = nal_type == 35;
                let param = matches!(nal_type, 32..=34 | 39); // VPS/SPS/PPS/Prefix SEI
                let vcl = nal_type <= 31;
                let idr = matches!(nal_type, 19..=21); // IDR_W_RADL, IDR_N_LP, CRA_NUT
                let first_slice = vcl && nal.len() > sc_len + 2 && (nal[sc_len + 2] & 0x80) != 0;
                (aud, param, vcl, idr, first_slice)
            }
            VideoCodec::H264_444 => {
                let nal_type = header_byte & 0x1f;
                let aud = nal_type == 9;
                let param = matches!(nal_type, 6 | 7 | 8); // SEI/SPS/PPS
                let vcl = matches!(nal_type, 1..=5);
                let idr = nal_type == 5;
                let first_slice = vcl && nal.len() > sc_len + 1 && (nal[sc_len + 1] & 0x80) != 0;
                (aud, param, vcl, idr, first_slice)
            }
            VideoCodec::LosslessRgbTile => (false, false, false, false, false),
        };

        // Start a new AU if we already accumulated a VCL slice and hit an AUD, parameter set, or new picture's first slice
        if *has_vcl && (is_aud || is_param || is_first_slice) {
            let au = std::mem::take(current_au);
            let is_kf = *current_is_keyframe;
            *has_vcl = false;
            *current_is_keyframe = false;
            if !au.is_empty() {
                out.push((au, is_kf));
            }
        }

        current_au.extend_from_slice(nal);
        if is_vcl {
            *has_vcl = true;
        }
        if is_idr {
            *current_is_keyframe = true;
        }
    }
}

fn find_start_codes(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                out.push((i, 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                out.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_444_hardware_encode_produces_valid_access_units() {
        let caps = detect_capabilities();
        assert!(
            caps.available_codecs.contains(&VideoCodec::LosslessRgbTile),
            "Lossless RGB Tile must always be available"
        );

        if !caps.available_codecs.contains(&VideoCodec::Hevc444) {
            // Skip FFmpeg test on environments without ffmpeg
            return;
        }

        let w = 640u32;
        let h = 360u32;
        let cfg = StreamConfig {
            codec: VideoCodec::Hevc444,
            bitrate_kbps: 15_000,
            target_fps: 60,
            cq: 14,
        };
        let mut engine = VideoEncoderEngine::new(caps, cfg, w, h).expect("create HEVC 4:4:4 engine");

        // Create a 1-pixel alternating red/blue 4:4:4 test frame
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                if (x & 1) == 0 {
                    bgra[off] = 0;     // B
                    bgra[off + 1] = 0; // G
                    bgra[off + 2] = 255; // R
                } else {
                    bgra[off] = 255;   // B
                    bgra[off + 1] = 0; // G
                    bgra[off + 2] = 0; // R
                }
                bgra[off + 3] = 255;
            }
        }

        let mut total_aus = 0usize;
        let mut saw_keyframe = false;
        for i in 0..8 {
            // Slight pixel shift so every frame has fresh content
            bgra[0] = (i * 30) as u8;
            let frames = engine.encode_bgra(&bgra, w, h, false).expect("encode HEVC 4:4:4 frame");
            for f in frames {
                assert_eq!(f.codec, VideoCodec::Hevc444);
                assert_eq!(f.color_space, ColorSpace::Yuv444FullBt709);
                assert!(!f.data.is_empty());
                if f.is_keyframe {
                    saw_keyframe = true;
                }
                total_aus += 1;
            }
        }

        assert!(total_aus >= 3, "expected at least 3 HEVC 4:4:4 AUs, got {total_aus}");
        assert!(saw_keyframe, "expected at least one IDR keyframe AU");
    }
}

#[cfg(target_os = "macos")]
mod mac_vt_impl {
    use anyhow::{anyhow, Result};
    use prism_proto::StreamConfig;
    use std::ffi::c_void;

    extern "C" {
        fn prism_vt_enc_create(
            width: u32,
            height: u32,
            fps: u32,
            bitrate_kbps: u32,
        ) -> *mut c_void;
        fn prism_vt_enc_encode(
            handle: *mut c_void,
            bgra: *const u8,
            width: u32,
            height: u32,
            force_kf: i32,
            out_ptr: *mut *const u8,
            out_len: *mut usize,
            out_is_kf: *mut i32,
        ) -> i32;
        fn prism_vt_enc_destroy(handle: *mut c_void);
    }

    pub struct MacVtHevcEncoder {
        handle: *mut c_void,
    }

    unsafe impl Send for MacVtHevcEncoder {}

    impl MacVtHevcEncoder {
        pub fn new(width: u32, height: u32, cfg: StreamConfig) -> Result<Self> {
            let fps = cfg.target_fps.clamp(15, 144) as u32;
            let bitrate = cfg.bitrate_kbps.max(4_000);
            let handle = unsafe { prism_vt_enc_create(width, height, fps, bitrate) };
            if handle.is_null() {
                return Err(anyhow!(
                    "Apple VideoToolbox HEVC encoder init failed ({width}x{height}@{fps}fps)"
                ));
            }
            tracing::info!(
                width,
                height,
                fps,
                bitrate_kbps = bitrate,
                "Initialized native Apple VideoToolbox HEVC hardware encoder"
            );
            Ok(Self { handle })
        }

        pub fn encode_bgra(
            &mut self,
            bgra: &[u8],
            width: u32,
            height: u32,
            force_kf: bool,
        ) -> Result<Option<(Vec<u8>, bool)>> {
            let expected = (width as usize) * (height as usize) * 4;
            if bgra.len() < expected {
                return Ok(None);
            }
            let mut out_ptr: *const u8 = std::ptr::null();
            let mut out_len: usize = 0;
            let mut out_is_kf: i32 = 0;
            let rc = unsafe {
                prism_vt_enc_encode(
                    self.handle,
                    bgra.as_ptr(),
                    width,
                    height,
                    if force_kf { 1 } else { 0 },
                    &mut out_ptr,
                    &mut out_len,
                    &mut out_is_kf,
                )
            };
            if rc == 1 && !out_ptr.is_null() && out_len > 0 {
                let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
                Ok(Some((slice.to_vec(), out_is_kf != 0)))
            } else if rc == 0 {
                Ok(None)
            } else {
                Err(anyhow!("Apple VideoToolbox HEVC encode error (rc={rc})"))
            }
        }
    }

    impl Drop for MacVtHevcEncoder {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { prism_vt_enc_destroy(self.handle) };
                self.handle = std::ptr::null_mut();
            }
        }
    }
}
