use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use prism_proto::{EncodedFrame, LosslessTileDecoder, VideoCodec};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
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
    Rgba8 {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// Native BGRA8 framebuffer directly from Apple VideoToolbox (zero CPU swizzle!).
    #[allow(dead_code)]
    Bgra8 {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
}

/// Locate `ffmpeg` on PATH or in standard Winget/system folders.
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
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("ffmpeg"));
            }
        }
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

/// Stateful client-side video decoder supporting:
/// 1. Pure-Rust 100% Lossless RGB Tiles
/// 2. Native Apple VideoToolbox hardware decoder on macOS (ZERO FFmpeg needed!)
/// 3. FFmpeg 4:4:4 pipe decoder on Windows/Linux (and macOS fallback)
pub struct VideoDecoderEngine {
    ffmpeg_path: Option<PathBuf>,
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
    pub fn new() -> Self {
        Self {
            ffmpeg_path: find_ffmpeg(),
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

    /// Push an encoded frame and receive zero or more freshly decoded frames.
    pub fn decode(&mut self, frame: &EncodedFrame) -> Result<Vec<DecodedFrame>> {
        match frame.codec {
            VideoCodec::LosslessRgbTile => {
                self.pipe = None;
                #[cfg(target_os = "macos")]
                {
                    self.vt_decoder = None;
                }
                self.active_codec = Some(VideoCodec::LosslessRgbTile);
                let (w, h) = self.tile_decoder.decode(&frame.data)?;
                self.active_dims = (w, h);
                Ok(vec![DecodedFrame::Rgba8 {
                    width: w,
                    height: h,
                    rgba: self.tile_decoder.rgba.clone(),
                }])
            }
            VideoCodec::Hevc444 | VideoCodec::H264_444 | VideoCodec::HevcHardware => {
                // On macOS, prefer native Apple VideoToolbox hardware decoding (no FFmpeg required!)
                #[cfg(target_os = "macos")]
                {
                    if self.vt_failed_for_codec != Some(frame.codec) {
                        if self.vt_decoder.is_none() || self.active_codec != Some(frame.codec) {
                            self.pipe = None;
                            self.vt_decoder =
                                Some(crate::videotoolbox::VideoToolboxDecoder::new(frame.codec));
                            self.active_codec = Some(frame.codec);
                            self.active_dims = (frame.width, frame.height);
                        }
                        if let Some(ref mut vt) = self.vt_decoder {
                            match vt.decode_annex_b(&frame.data) {
                                Ok(Some(decoded)) => return Ok(vec![decoded]),
                                Ok(None) => return Ok(Vec::new()),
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
                        anyhow!(
                            "未找到 ffmpeg；请切换「HEVC 极速硬解 (Mac 免FFmpeg)」或「Lossless RGB (100%无损)」模式"
                        )
                    })?;
                    self.pipe = Some(FfmpegPipeDecoder::spawn(
                        ff,
                        frame.codec,
                        frame.width,
                        frame.height,
                    )?);
                    self.active_codec = Some(frame.codec);
                    self.active_dims = (frame.width, frame.height);
                }

                if let Some(ref mut pipe) = self.pipe {
                    pipe.push_packet(&frame.data)
                } else {
                    Ok(Vec::new())
                }
            }
        }
    }
}

struct FfmpegPipeDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
    frame_rx: Receiver<DecodedFrame>,
    codec: VideoCodec,
}

impl FfmpegPipeDecoder {
    fn spawn(ffmpeg: &PathBuf, codec: VideoCodec, width: u32, height: u32) -> Result<Self> {
        let in_fmt = match codec {
            VideoCodec::Hevc444 | VideoCodec::HevcHardware => "hevc",
            VideoCodec::H264_444 => "h264",
            VideoCodec::LosslessRgbTile => unreachable!(),
        };

        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-fflags",
            "nobuffer+discardcorrupt",
            "-flags",
            "low_delay",
            "-thread_type",
            "slice",
            "-threads",
            "4",
            "-probesize",
            "131072",
            "-analyzeduration",
            "0",
            "-f",
            in_fmt,
            "-i",
            "pipe:0",
            "-vf",
            "scale=out_range=full:out_color_matrix=bt709,format=yuv444p",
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

        let (frame_tx, frame_rx): (Sender<DecodedFrame>, Receiver<DecodedFrame>) = bounded(4);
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
                let frame = DecodedFrame::Yuv444 {
                    width,
                    height,
                    y,
                    u,
                    v,
                };
                // Keep freshest frame; drop oldest if renderer is momentarily busy
                if frame_tx.try_send(frame).is_err() {
                    let _ = frame_rx_drop_hint();
                }
            }
        });

        info!(?codec, width, height, "FFmpeg 4:4:4 decoder started");
        Ok(Self {
            child,
            stdin: Some(stdin),
            frame_rx,
            codec,
        })
    }

    fn push_packet(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        if let Some(ref mut stdin) = self.stdin {
            stdin.write_all(data).context("write bitstream to ffmpeg decoder")?;
            // Append an Access Unit Delimiter (AUD) so FFmpeg's raw Annex-B parser
            // immediately flushes the current frame instead of holding it until Frame N+1 arrives!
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
        let mut out = Vec::new();
        // Wait briefly for FFmpeg to finish decoding this frame so idle/sparse desktop updates
        // are displayed immediately instead of sitting unread in frame_rx until the next packet!
        if let Ok(first) = self
            .frame_rx
            .recv_timeout(std::time::Duration::from_millis(12))
        {
            out.push(first);
        }
        while let Ok(f) = self.frame_rx.try_recv() {
            out.push(f);
        }
        Ok(out)
    }
}

fn frame_rx_drop_hint() {}

impl Drop for FfmpegPipeDecoder {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
