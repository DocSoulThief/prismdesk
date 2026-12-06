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

pub type FrameCallback = Arc<dyn Fn(DecodedFrame) + Send + Sync>;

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

    /// Push an encoded frame; decoded frames are delivered immediately via `on_frame` with zero queue stall.
    pub fn decode(&mut self, frame: &EncodedFrame) -> Result<()> {
        match frame.codec {
            VideoCodec::LosslessRgbTile => {
                self.pipe = None;
                #[cfg(target_os = "macos")]
                {
                    self.vt_decoder = None;
                }
                self.active_codec = Some(VideoCodec::LosslessRgbTile);
                let prev_dims = self.active_dims;
                let update = self.tile_decoder.decode(&frame.data)?;
                let (w, h) = (update.width, update.height);
                self.active_dims = (w, h);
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
                });
                Ok(())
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
                                Ok(Some(decoded)) => {
                                    (self.on_frame)(decoded);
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
                    pipe.push_packet(&frame.data)?;
                }
                Ok(())
            }
        }
    }
}

struct FfmpegPipeDecoder {
    child: Child,
    stdin: Option<ChildStdin>,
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
        cmd.args([
            "-f",
            in_fmt,
            "-i",
            "pipe:0",
            "-vf",
            "scale=out_range=full:out_color_matrix=bt709,format=yuv444p",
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
                on_frame(DecodedFrame::Yuv444 {
                    width,
                    height,
                    y,
                    u,
                    v,
                });
            }
        });

        info!(?codec, width, height, auto_hwaccel, "FFmpeg video decoder started");
        Ok(Self {
            child,
            stdin: Some(stdin),
            codec,
        })
    }

    fn push_packet(&mut self, data: &[u8]) -> Result<()> {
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
    fn ffmpeg_decodes_one_static_hevc_keyframe_without_eof() -> Result<()> {
        let Some(ffmpeg) = find_ffmpeg() else {
            return Ok(());
        };
        let encoders = Command::new(&ffmpeg).args(["-hide_banner", "-encoders"]).output()?;
        if !String::from_utf8_lossy(&encoders.stdout).contains("libx265") {
            return Ok(());
        }

        let encoded = Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:r=60",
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

        let (tx, rx) = mpsc::channel();
        let mut decoder = FfmpegPipeDecoder::spawn(
            &ffmpeg,
            VideoCodec::Hevc444,
            64,
            64,
            Arc::new(move |frame| {
                let _ = tx.send(frame);
            }),
        )?;
        decoder.push_packet(&encoded.stdout)?;
        let frame = rx.recv_timeout(Duration::from_secs(3))?;
        assert!(matches!(frame, DecodedFrame::Yuv444 { width: 64, height: 64, .. }));
        Ok(())
    }
}
