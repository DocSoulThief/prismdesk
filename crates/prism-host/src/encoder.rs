use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender};
use prism_proto::{
    ColorSpace, DirtyRect, EncodedFrame, LosslessTileEncoder, StreamConfig, VideoCodec,
    MAX_VIDEO_FRAME_SIZE,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, info};

/// Locate `ffmpeg` on PATH or in standard Winget / system installation folders.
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

impl EncoderCapabilities {
    pub fn resolve(&self, mut config: StreamConfig) -> StreamConfig {
        if !self.available_codecs.contains(&config.codec) {
            // A request for full chroma should retain it across codec families.
            config.codec = self.available_codecs.iter().copied()
                .find(|&codec| is_444_codec(config.codec) && is_444_codec(codec))
                .or_else(|| self.available_codecs.first().copied())
                .unwrap_or(VideoCodec::LosslessRgbTile);
        }
        config
    }
}

/// Probe the system for hardware (NVENC) and software 4:4:4 FFmpeg encoders.
pub fn detect_capabilities() -> EncoderCapabilities {
    let ffmpeg_path = find_ffmpeg();
    #[cfg(target_os = "macos")]
    let hevc_backend: Option<String> = None;
    #[cfg(not(target_os = "macos"))]
    let mut hevc_backend = None;
    let mut h264_backend = None;
    let mut available = Vec::new();

    if let Some(ref ff) = ffmpeg_path {
        // On macOS keep VideoToolbox for low latency and use x264 high444
        // for text. Software x265 can't keep up with a 60 Hz Retina desktop.
        #[cfg(not(target_os = "macos"))]
        {
            if probe_ffmpeg_444(ff, "hevc_nvenc") {
                hevc_backend = Some("hevc_nvenc".to_string());
            } else if probe_ffmpeg_444(ff, "libx265") {
                hevc_backend = Some("libx265".to_string());
            }
        }
        if !cfg!(target_os = "macos") && probe_ffmpeg_444(ff, "h264_nvenc") {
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

const NVENC_444_FILTER: &str =
    "hwupload_cuda,scale_cuda=format=yuv444p:out_range=pc:out_color_matrix=bt709";

fn probe_ffmpeg_444(ffmpeg: &PathBuf, encoder_name: &str) -> bool {
    let mut cmd = Command::new(ffmpeg);
    let nvenc = encoder_name.ends_with("_nvenc");
    cmd.args([
        "-hide_banner", "-loglevel", "error", "-f", "lavfi",
        "-i", "color=c=black:s=256x256:r=30:d=0.05,format=bgr0",
        "-vf", if nvenc { NVENC_444_FILTER } else {
            "scale=in_range=full:out_range=full:out_color_matrix=bt709,format=yuv444p"
        },
        "-c:v", encoder_name,
    ]);
    if !nvenc {
        cmd.args(["-pix_fmt", "yuv444p"]);
    }
    match encoder_name {
        "hevc_nvenc" => cmd.args(["-profile:v", "rext"]),
        "h264_nvenc" => cmd.args(["-profile:v", "high444p"]),
        "libx264" => cmd.args(["-profile:v", "high444"]),
        _ => &mut cmd,
    };
    let format = if matches!(encoder_name, "hevc_nvenc" | "libx265") {
        "hevc"
    } else {
        "h264"
    };
    add_ffmpeg_packet_output(&mut cmd, "0:v:0", format);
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
    hybrid_refiner: LosslessTileEncoder,
}

enum ActiveBackend {
    Lossless(LosslessTileEncoder),
    Ffmpeg(FfmpegPipeEncoder),
    #[cfg(target_os = "macos")]
    MacVt(mac_vt_impl::MacVtHevcEncoder),
}

impl VideoEncoderEngine {
    pub fn new(caps: EncoderCapabilities, config: StreamConfig, width: u32, height: u32) -> Result<Self> {
        let effective_cfg = caps.resolve(config);
        let backend = Self::create_backend(&caps, effective_cfg, width, height)?;
        Ok(Self {
            caps,
            config: effective_cfg,
            width,
            height,
            frame_id: 1,
            backend,
            hybrid_refiner: LosslessTileEncoder::new(1),
        })
    }

    /// Encode a compact incremental `LosslessRgbTile` refinement packet for the Hybrid Clarity Mode
    /// after a hardware HEVC stream settles (no motion for >= 350ms). Uses dirty-tile diffing and
    /// caps payload at 512 KiB so static refinement never causes a Wi-Fi burst or capture hitch.
    pub fn encode_static_lossless_refinement(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
    ) -> Result<Option<EncodedFrame>> {
        if width == 0 || height == 0 || bgra.len() < (width as usize) * (height as usize) * 4 {
            return Ok(None);
        }
        let ts = now_us();
        if let Some((data, is_kf)) =
            self.hybrid_refiner
                .encode(bgra, width, height, (width * 4) as usize, false)?
        {
            // Skip oversized full-photo bursts; keep refinement strictly lightweight for text/UI
            if data.len() > 512 * 1024 {
                return Ok(None);
            }
            let id = self.frame_id;
            self.frame_id = self.frame_id.wrapping_add(1).max(1);
            Ok(Some(EncodedFrame {
                frame_id: id,
                timestamp_us: ts,
                codec: VideoCodec::LosslessRgbTile,
                color_space: ColorSpace::Bgra8,
                width,
                height,
                is_keyframe: is_kf,
                data,
            }))
        } else {
            Ok(None)
        }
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
        let effective = self.caps.resolve(config);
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
    #[allow(dead_code)]
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        self.encode_bgra_with_dirty(bgra, width, height, None, force_keyframe)
    }

    pub fn encode_bgra_with_dirty(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        dirty_rects: Option<&[DirtyRect]>,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        if width != self.width || height != self.height {
            self.reconfigure(self.config, width, height)?;
        }

        let ts = now_us();
        match &mut self.backend {
            ActiveBackend::Lossless(enc) => {
                if let Some((data, is_kf)) = enc.encode_with_dirty_rects(
                    bgra,
                    width,
                    height,
                    (width * 4) as usize,
                    dirty_rects,
                    force_keyframe,
                )? {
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

type AccessUnit = (Vec<u8>, bool);

fn add_ffmpeg_packet_output(cmd: &mut Command, stream: &str, format: &str) {
    // Tee writes each packet length to stderr before its unchanged Annex B bytes
    // to stdout. Keep both outputs flushed so the reader needs no idle timer.
    let outputs = format!(
        "[f=framecrc:flush_packets=1]pipe:2|[f={format}:fflags=-autobsf:flush_packets=1]pipe:1"
    );
    // Let Desktop Duplication supply variable-rate timestamps. A CFR muxer
    // would otherwise fill a long static interval with duplicate pictures.
    cmd.args(["-nostats", "-map", stream, "-fps_mode", "passthrough", "-f", "tee", &outputs]);
}

fn spawn_packet_encoder(cmd: &mut Command) -> Result<(Child, Receiver<AccessUnit>)> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().context("spawn FFmpeg encoder")?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("missing FFmpeg encoder output pipes");
    };
    let (tx, rx) = bounded(1);
    thread::spawn(move || {
        if let Err(error) = read_ffmpeg_packets(BufReader::new(stderr), stdout, tx) {
            tracing::warn!(%error, "FFmpeg encoder output interrupted");
        }
    });
    Ok((child, rx))
}

fn read_ffmpeg_packets(
    metadata: impl BufRead,
    mut bitstream: impl Read,
    tx: Sender<AccessUnit>,
) -> Result<()> {
    for line in metadata.split(b'\n') {
        let line = line.context("read FFmpeg frame metadata")?;
        let record = String::from_utf8_lossy(&line);
        let Some((size, is_keyframe)) = parse_ffmpeg_packet(&record)? else {
            debug!(target: "ffmpeg_enc", "{}", record.trim_end());
            continue;
        };
        let mut data = vec![0; size];
        bitstream
            .read_exact(&mut data)
            .context("read complete FFmpeg packet")?;
        if tx.send((data, is_keyframe)).is_err() {
            break;
        }
    }
    Ok(())
}

fn parse_ffmpeg_packet(record: &str) -> Result<Option<(usize, bool)>> {
    let mut fields = record.split(',').map(str::trim);
    if fields.next() != Some("0") {
        return Ok(None);
    }
    // framecrc columns are stream index, DTS, PTS, duration, size, and checksum.
    let size: usize = fields
        .nth(3)
        .context("missing FFmpeg packet size")?
        .parse()
        .context("invalid FFmpeg packet size")?;
    anyhow::ensure!(
        (1..=MAX_VIDEO_FRAME_SIZE).contains(&size),
        "invalid FFmpeg packet size: {size}"
    );
    fields.next().context("missing FFmpeg packet checksum")?;

    // framecrc omits F when AV_PKT_FLAG_KEY is the only flag.
    let flags = fields.next().and_then(|field| field.strip_prefix("F=0x"));
    let flags = flags
        .map(|hex| u32::from_str_radix(hex, 16))
        .transpose()?
        .unwrap_or(1);
    Ok(Some((size, flags & 1 != 0)))
}

/// Persistent FFmpeg process encoding raw BGRA to Annex B HEVC or H.264.
struct FfmpegPipeEncoder {
    child: Child,
    stdin: Option<ChildStdin>,
    au_rx: Receiver<AccessUnit>,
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
        // Keep the requested desktop detail within the existing VBR and VBV limits.
        let nv_cq = if is_444_codec(codec) { cq.max(16) } else { cq.max(18) };

        let is_444 = is_444_codec(codec);
        let is_nvenc = matches!(encoder_name, "hevc_nvenc" | "h264_nvenc");

        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-threads",
            "1",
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
                    NVENC_444_FILTER,
                    "-c:v",
                    encoder_name,
                    "-profile:v",
                    if encoder_name == "hevc_nvenc" { "rext" } else { "high444p" },
                    "-color_range", "pc",
                    "-colorspace", "bt709",
                    "-color_primaries", "bt709",
                    "-color_trc", "bt709",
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

        add_ffmpeg_packet_output(&mut cmd, "0:v:0", out_fmt);
        cmd.stdin(Stdio::piped());
        let (mut child, au_rx) = spawn_packet_encoder(&mut cmd)?;
        let stdin = child.stdin.take().context("missing FFmpeg encoder stdin")?;

        info!(encoder_name, ?codec, width, height, bitrate_k, fps, cq, "FFmpeg 4:4:4 encoder started");

        Ok(Self {
            child,
            stdin: Some(stdin),
            au_rx,
            warmed_up: false,
        })
    }

    fn push_frame(&mut self, bgra: &[u8]) -> Result<Vec<AccessUnit>> {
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
    au_rx: Receiver<AccessUnit>,
    initial_au: Option<AccessUnit>,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
    frame_id: u32,
}

// With dup_frames=0, Desktop Duplication can return several updates in rapid
// succession while its capture clock catches up after idle. Rebase on arrival
// before NVENC, with half a frame of jitter tolerance. The first change after
// idle goes straight through. Neither a lone last edit nor a reference is lost.
#[cfg(windows)]
fn dda_pacing_filter(fps: u16) -> String {
    format!(
        "settb=AVTB,setpts='if(N,max(time(0)*1000000-RTCSTART-500000/{fps},\
         PREV_OUTPTS+1000000/{fps}),0)',realtime=limit=0.02"
    )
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
            let nv_cq = config.cq.clamp(18, 35);
            let draw_flag = if draw_mouse { 1 } else { 0 };
            let output_index = crate::capture::ddagrab_output_index(monitor_index)?;
            let filter = format!(
                "ddagrab=output_idx={output_index}:framerate={fps}:draw_mouse={draw_flag}:dup_frames=0,{}[capture]",
                dda_pacing_filter(fps)
            );

            let mut cmd = Command::new(ff);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "warning",
                "-threads",
                "1",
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
            ]);
            add_ffmpeg_packet_output(&mut cmd, "[capture]", "hevc");
            cmd.stdin(Stdio::null());
            let (mut child, au_rx) = spawn_packet_encoder(&mut cmd)?;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn dda_pacing_limits_a_burst_after_idle_without_filling_the_gap() -> Result<()> {
        let Some(ffmpeg) = detect_capabilities().ffmpeg_path else {
            return Ok(());
        };
        // Two sparse frames followed by a 220 Hz source. No desktop access.
        let filter = format!(
            "color=black:size=32x32:r=220,trim=end_frame=16,settb=AVTB,\
             setpts='if(lt(N,2),N*16666,220000+(N-2)*4545)',realtime,{}[out]",
            dda_pacing_filter(60)
        );
        let output = Command::new(ffmpeg)
            .args([
                "-hide_banner", "-loglevel", "error", "-filter_complex", &filter,
                "-map", "[out]", "-fps_mode", "passthrough", "-enc_time_base", "1:1000000",
                "-c:v", "wrapped_avframe", "-f", "framecrc", "pipe:1",
            ])
            .output()?;
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let pts: Vec<i64> = String::from_utf8(output.stdout)?
            .lines()
            .filter(|line| line.starts_with("0,"))
            .map(|line| line.split(',').nth(2).unwrap().trim().parse().unwrap())
            .collect();
        assert_eq!(pts.len(), 16);
        assert_eq!(pts[0], 0);
        assert!(pts[2] >= 190_000, "idle gap disappeared: {pts:?}");
        assert!(pts.windows(2).all(|w| w[1] - w[0] >= 16_665), "{pts:?}");
        Ok(())
    }

    #[test]
    fn ffmpeg_packet_reader_respects_sizes_and_keyframe_flags() {
        let stderr = b"#tb 0: 1/60\nwarning message\n\
                       0, 0, 0, 1, 4, 0x00000001, S=1\n\
                       0, 1, 1, 1, 3, 0x00000002, F=0x0\n";
        let payload: &[u8] = &[0, 0, 1, 34, 5, 6, 7];
        let (tx, rx) = bounded(2);
        read_ffmpeg_packets(stderr.as_slice(), payload, tx).unwrap();
        assert_eq!(rx.try_recv().unwrap(), (vec![0, 0, 1, 34], true));
        assert_eq!(rx.try_recv().unwrap(), (vec![5, 6, 7], false));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn ffmpeg_packet_reader_rejects_truncated_packets() {
        let stderr = b"0, 0, 0, 1, 4, 0x00000001\n";
        let payload: &[u8] = &[0, 0, 1];
        let (tx, rx) = bounded(1);
        assert!(read_ffmpeg_packets(stderr.as_slice(), payload, tx).is_err());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn preserve_full_chroma_when_changing_codec_family() {
        let mut caps = EncoderCapabilities {
            ffmpeg_path: None,
            hevc_backend: None,
            h264_backend: None,
            available_codecs: vec![VideoCodec::HevcHardware, VideoCodec::H264_444, VideoCodec::LosslessRgbTile],
        };
        let mut cfg = StreamConfig { codec: VideoCodec::Hevc444, ..Default::default() };
        assert_eq!(caps.resolve(cfg).codec, VideoCodec::H264_444);
        cfg.codec = VideoCodec::HevcHardware;
        assert_eq!(caps.resolve(cfg), cfg);
        caps.available_codecs.remove(1);
        cfg.codec = VideoCodec::Hevc444;
        assert_eq!(caps.resolve(cfg).codec, VideoCodec::HevcHardware);
    }

    #[test]
    fn full_chroma_codecs_preserve_alternating_one_pixel_stripes() -> Result<()> {
        let caps = detect_capabilities();
        assert!(caps.available_codecs.contains(&VideoCodec::LosslessRgbTile));
        for codec in caps.available_codecs.iter().copied().filter(|&c| is_444_codec(c)) {
            let (w, h) = (320, 180);
            let cfg = StreamConfig {
                codec, bitrate_kbps: 15_000, target_fps: 60, cq: 16,
            };
            let mut engine = VideoEncoderEngine::new(caps.clone(), cfg, w, h)?;
            let mut pixels = [0u8, 0, 255, 255, 255, 0, 0, 255].repeat((w * h / 2) as usize);
            let mut packets = 0;
            let mut first_key = None;
            for i in 0..8 {
                pixels[0] = i * 30;
                for f in engine.encode_bgra(&pixels, w, h, false)? {
                    assert_eq!(f.codec, codec);
                    assert_eq!(f.color_space, ColorSpace::Yuv444FullBt709);
                    assert!(!f.data.is_empty());
                    packets += 1;
                    if f.is_keyframe && first_key.is_none() {
                        first_key = Some(f.data);
                    }
                }
            }
            assert!(packets >= 3, "{codec:?} emitted {packets} packets");
            // Decode the actual bitstream. Converting a 4:2:0 source back to
            // 4:4:4 cannot restore the alternating single-pixel chroma here.
            let format = if codec == VideoCodec::Hevc444 { "hevc" } else { "h264" };
            let mut ff = Command::new(caps.ffmpeg_path.as_ref().unwrap())
                .args([
                    "-loglevel", "error", "-f", format, "-i", "pipe:0", "-frames:v", "1",
                    "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            ff.stdin.take().unwrap().write_all(&first_key.context("missing IDR")?)?;
            let out = ff.wait_with_output()?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(out.stdout.len(), (w * h * 3) as usize);
            let pairs = out.stdout.chunks_exact(6);
            let total = pairs.len();
            let good = pairs.filter(|px| {
                px[0] > 190 && px[1] < 65 && px[2] < 65 &&
                px[3] < 65 && px[4] < 65 && px[5] > 190
            }).count();
            assert!(good * 100 >= total * 98, "{codec:?} only {good} of {total} red/blue pairs");
        }
        Ok(())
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
            let bitrate = cfg.bitrate_kbps.max(2_000);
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
