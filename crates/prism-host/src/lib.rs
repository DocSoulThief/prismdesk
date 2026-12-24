mod audio;
mod capture;
mod display;
mod encoder;
mod input;
mod refresh;

use anyhow::Result;
use capture::ScreenCapturer;
use clap::Parser;
use display::{
    detect_host_cursor_shape, enumerate_monitors, install_elevated_service,
    uninstall_elevated_service, DisplaySessionGuard,
};
use encoder::{
    detect_capabilities, now_us, EncoderCapabilities, VideoEncoderEngine, ZeroCopyDdaEncoder,
};
use input::InputInjector;
use parking_lot::Mutex;
use prism_net::{
    open_video_stream, read_control, recv_uni_stream, send_audio_frame, send_file_bytes,
    write_control, write_video_stream_frame, HostNetEndpoint, UniStreamItem,
};
use prism_proto::{
    format_peer_id, hash_password, parse_peer_id, AuthResponse, ControlMessage, RemoteFileEntry,
    StreamConfig, TransportMode,
};
use rand::Rng;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "prism-host",
    about = "PrismDesk Windows 4:4:4 true-color remote desktop host"
)]
struct Args {
    /// Local UDP address to listen on (default [::]:19445 dual-stack IPv4+IPv6)
    #[arg(short, long, default_value = "[::]:19445")]
    bind: SocketAddr,

    /// Optional public prism-server signaling/relay address (e.g. 1.2.3.4:19444)
    #[arg(short, long)]
    server: Option<SocketAddr>,

    /// 9-digit Peer ID (auto-generated if omitted)
    #[arg(long)]
    id: Option<String>,

    /// Connection password (auto-generated if omitted)
    #[arg(short, long)]
    password: Option<String>,

    /// Monitor index to capture (0 = primary display)
    #[arg(long, default_value_t = 0)]
    monitor: u32,

    /// Use synthetic 4:4:4 sharpness test pattern instead of DXGI desktop capture
    #[arg(long, default_value_t = false)]
    test_pattern: bool,

    /// Disable OS input injection (view-only mode for safe testing)
    #[arg(long, default_value_t = false)]
    view_only: bool,

    /// Install elevated Windows logon service (enables UAC & Lock Screen remote control)
    #[arg(long, default_value_t = false)]
    install_service: bool,

    /// Remove elevated Windows logon service
    #[arg(long, default_value_t = false)]
    uninstall_service: bool,
}

pub struct EmbeddedHostConfig {
    pub bind: SocketAddr,
    pub peer_id: u64,
    pub password: String,
    pub server: Option<SocketAddr>,
    pub view_only: bool,
    pub test_pattern: bool,
}

/// Spawn the PrismDesk Host directly in-process on a background thread (used on macOS so
/// ScreenCaptureKit & CGEventPost run inside the exact GUI `PrismDesk.app` process with full TCC permissions).
pub fn spawn_embedded_host(
    cfg: EmbeddedHostConfig,
    stop: Arc<AtomicBool>,
    log_cb: Arc<dyn Fn(String) + Send + Sync>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let args = Args {
            bind: cfg.bind,
            server: cfg.server,
            id: Some(cfg.peer_id.to_string()),
            password: Some(cfg.password),
            monitor: 0,
            test_pattern: cfg.test_pattern,
            view_only: cfg.view_only,
            install_service: false,
            uninstall_service: false,
        };
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                log_cb(format!("内置被控引擎启动失败: {e}"));
                return;
            }
        };
        log_cb(format!(
            "内置被控引擎已就绪 (监听 UDP {} · ID {})",
            args.bind.port(),
            format_peer_id(cfg.peer_id)
        ));
        if let Err(e) = rt.block_on(run_host_with_stop(args, stop)) {
            log_cb(format!("内置被控引擎异常退出: {e:#}"));
        } else {
            log_cb("内置被控引擎已安全停止".to_string());
        }
    })
}

pub fn run_cli_from<I, T>(itr: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    #[cfg(windows)]
    unsafe {
        // Enable Per-Monitor V2 DPI awareness so capture gets native 2K/4K physical pixels
        // and DXGI Desktop Duplication works properly on HiDPI / hybrid-GPU laptops.
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let args = Args::parse_from(itr);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_host_with_stop(args, Arc::new(AtomicBool::new(false))))
}

async fn run_host_with_stop(args: Args, stop: Arc<AtomicBool>) -> Result<()> {

    let peer_id = match args.id.as_deref().and_then(parse_peer_id) {
        Some(id) => id,
        None => rand::thread_rng().gen_range(100_000_000..999_999_999),
    };
    let password = args.password.unwrap_or_else(generate_password);

    if args.uninstall_service {
        uninstall_elevated_service()?;
        println!("已卸载 PrismDeskHostService 高权限开机服务。");
        return Ok(());
    }
    if args.install_service {
        let srv_str = args.server.map(|s| s.to_string());
        install_elevated_service(srv_str.as_deref(), peer_id, &password)?;
        println!(
            "已注册高权限开机服务 PrismDeskHostService (ID: {}, 密码: {})。",
            format_peer_id(peer_id),
            password
        );
        return Ok(());
    }

    let expected_hash = hash_password(peer_id, &password);
    let expected_direct_hash = hash_password(0, &password);

    let caps = detect_capabilities();
    // Try dual-stack [::]:port first; fall back to 0.0.0.0:port if IPv6 is disabled on the OS
    let host_net = match HostNetEndpoint::bind(args.bind, peer_id, args.server).await {
        Ok(ep) => Arc::new(ep),
        Err(e) if args.bind.is_ipv6() => {
            warn!(error = %e, "Dual-stack IPv6 bind failed, falling back to IPv4");
            let v4: SocketAddr = format!("0.0.0.0:{}", args.bind.port()).parse()?;
            Arc::new(HostNetEndpoint::bind(v4, peer_id, args.server).await?)
        }
        Err(e) => return Err(e),
    };

    let candidates = host_net.socket.local_candidates();
    let lan_v4 = candidates
        .iter()
        .find(|a| a.is_ipv4() && !a.ip().is_loopback())
        .copied()
        .unwrap_or(host_net.local_addr);
    let pub_v6 = candidates.iter().find(|a| a.is_ipv6()).copied();

    println!("============================================================");
    println!("  PrismDesk Host v0.2 (4:4:4 原画 + 音频 + 剪贴板 + 拖拽传输)");
    println!("------------------------------------------------------------");
    println!("  设备 ID (Peer ID) : {}", format_peer_id(peer_id));
    println!("  连接密码 (Pass)   : {}", password);
    println!("  局域网 IPv4 直连  : {}", lan_v4);
    if let Some(v6) = pub_v6 {
        println!("  公网 IPv6 直连    : {}", v6);
    }
    if let Some(srv) = args.server {
        println!("  公网信令/中继服   : {}", srv);
    } else {
        println!("  公网信令/中继服   : 未配置 (可用 --server <ip:port> 开启穿透)");
    }
    println!(
        "  可用原画编码器    : {}",
        caps.available_codecs
            .iter()
            .map(|c| c.display_name())
            .collect::<Vec<_>>()
            .join(" | ")
    );
    println!("============================================================");

    loop {
        if stop.load(Ordering::Acquire) {
            host_net.endpoint.close(0u32.into(), b"host stopped");
            break;
        }
        let incoming = tokio::select! {
            inc = host_net.endpoint.accept() => {
                match inc {
                    Some(i) => i,
                    None => break,
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                continue;
            }
        };
        let host_net = host_net.clone();
        let caps = caps.clone();
        let monitor = args.monitor;
        let test_pattern = args.test_pattern;
        let view_only = args.view_only;

        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => {
                    let remote = conn.remote_address();
                    let transport = host_net.transport_mode_for(remote);
                    info!(%remote, %transport, "Accepted incoming QUIC peer");
                    if let Err(e) = handle_client_session(
                        conn,
                        transport,
                        peer_id,
                        expected_hash,
                        expected_direct_hash,
                        caps,
                        monitor,
                        test_pattern,
                        view_only,
                    )
                    .await
                    {
                        warn!(%remote, error = %e, "Client session ended");
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Incoming QUIC handshake failed");
                }
            }
        });
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_client_session(
    conn: quinn::Connection,
    transport: TransportMode,
    peer_id: u64,
    expected_hash: [u8; 32],
    expected_direct_hash: [u8; 32],
    caps: EncoderCapabilities,
    initial_monitor: u32,
    test_pattern: bool,
    view_only: bool,
) -> Result<()> {
    let (mut ctrl_send, mut ctrl_recv) = conn.accept_bi().await?;

    // 1. Authenticate client
    let mut auth_req = match read_control(&mut ctrl_recv).await? {
        ControlMessage::AuthRequest(req) => req,
        other => anyhow::bail!("expected AuthRequest, got {other:?}"),
    };

    let password_ok = auth_req.password_hash == expected_hash
        || (auth_req.peer_id == 0 && auth_req.password_hash == expected_direct_hash);

    let monitors = enumerate_monitors();

    if !password_ok {
        let _ = write_control(
            &mut ctrl_send,
            &ControlMessage::AuthResponse(AuthResponse {
                ok: false,
                reason: Some("设备 ID 或连接密码错误".to_string()),
                host_name: host_machine_name(),
                screen_width: 0,
                screen_height: 0,
                active_codec: prism_proto::VideoCodec::LosslessRgbTile,
                color_space: prism_proto::ColorSpace::Bgra8,
                available_codecs: caps.available_codecs.clone(),
                monitors,
                audio_available: cfg!(any(windows, target_os = "macos")),
            }),
        )
        .await;
        let _ = ctrl_send.finish();
        tokio::time::sleep(Duration::from_millis(120)).await;
        anyhow::bail!("client authentication failed");
    }

    auth_req.preferred_config = caps.resolve(auth_req.preferred_config);
    let initial_cfg = auth_req.preferred_config;
    // A motionless Windows desktop can leave ddagrab waiting for its next
    // update. Give it a head start, then overlap native initialization with
    // the rest of the GPU probe. Commit to one encoder before sending video.
    let mut gpu_start = None;
    let mut dda_zero_copy = None;
    if cfg!(windows) && !test_pattern
        && initial_cfg.codec == prism_proto::VideoCodec::HevcHardware
        && caps.hevc_backend.as_deref() == Some("hevc_nvenc")
    {
        let (width, height) = monitors.get(initial_monitor as usize)
            .map(|m| (m.width, m.height))
            .unwrap_or((1920, 1080));
        let probe_caps = caps.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(ZeroCopyDdaEncoder::try_spawn(
                &probe_caps, initial_monitor, width, height, initial_cfg, false,
            ));
        });
        match tokio::time::timeout(Duration::from_millis(240), &mut rx).await {
            Ok(Ok(Ok(encoder))) => dda_zero_copy = Some(encoder),
            Ok(Ok(Err(e))) => warn!(error = %e, "Starting native capture"),
            Ok(Err(_)) => warn!("GPU startup task ended before initialization"),
            Err(_) => gpu_start = Some(rx),
        }
    }

    let (init_w, init_h, active_codec, color_space, mut fallback_pipeline) =
        if let Some(ref dda) = dda_zero_copy {
            (
                dda.width,
                dda.height,
                dda.codec,
                prism_proto::ColorSpace::Yuv444FullBt709,
                None,
            )
        } else {
            let capturer = match ScreenCapturer::new(initial_monitor, test_pattern) {
                Ok(c) => c,
                Err(e) => {
                    let _ = write_control(
                        &mut ctrl_send,
                        &ControlMessage::AuthResponse(AuthResponse {
                            ok: false,
                            reason: Some(format!("桌面采集初始化失败: {e:#}")),
                            host_name: host_machine_name(),
                            screen_width: 0,
                            screen_height: 0,
                            active_codec: prism_proto::VideoCodec::LosslessRgbTile,
                            color_space: prism_proto::ColorSpace::Bgra8,
                            available_codecs: caps.available_codecs.clone(),
                            monitors,
                            audio_available: cfg!(any(windows, target_os = "macos")),
                        }),
                    )
                    .await;
                    let _ = ctrl_send.finish();
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    return Err(e);
                }
            };
            let (w, h) = capturer.dimensions();
            let encoder =
                match VideoEncoderEngine::new(caps.clone(), auth_req.preferred_config, w, h) {
                    Ok(enc) => enc,
                    Err(e) => {
                        let _ = write_control(
                            &mut ctrl_send,
                            &ControlMessage::AuthResponse(AuthResponse {
                                ok: false,
                                reason: Some(format!("视频编码器初始化失败: {e:#}")),
                                host_name: host_machine_name(),
                                screen_width: w,
                                screen_height: h,
                                active_codec: prism_proto::VideoCodec::LosslessRgbTile,
                                color_space: prism_proto::ColorSpace::Bgra8,
                                available_codecs: caps.available_codecs.clone(),
                                monitors,
                                audio_available: cfg!(any(windows, target_os = "macos")),
                            }),
                        )
                        .await;
                        let _ = ctrl_send.finish();
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        return Err(e);
                    }
                };
            let ac = encoder.active_codec();
            let cs = encoder.color_space();
            (w, h, ac, cs, Some((capturer, encoder)))
        };

    info!(
        client = %auth_req.client_name,
        width = init_w,
        height = init_h,
        codec = ?active_codec,
        monitors = monitors.len(),
        %transport,
        "Client authenticated; starting desktop stream"
    );

    write_control(
        &mut ctrl_send,
        &ControlMessage::AuthResponse(AuthResponse {
            ok: true,
            reason: None,
            host_name: host_machine_name(),
            screen_width: init_w,
            screen_height: init_h,
            active_codec,
            color_space,
            available_codecs: caps.available_codecs.clone(),
            monitors,
            audio_available: cfg!(any(windows, target_os = "macos")),
        }),
    )
    .await?;

    // Shared control outbound channel
    let (ctrl_tx, mut ctrl_out_rx) = mpsc::unbounded_channel::<ControlMessage>();
    let send_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            if write_control(&mut ctrl_send, &msg).await.is_err() {
                break;
            }
        }
    });

    // Session lifecycle & shared command slots
    let running = Arc::new(AtomicBool::new(true));
    let audio_enabled = Arc::new(AtomicBool::new(true));
    let low_bw_audio = Arc::new(AtomicBool::new(false));
    let supports_refresh = prism_net::supports_adaptive_refresh(&conn);
    let policy = Arc::new(Mutex::new(refresh::StreamPolicy::new(auth_req.preferred_config)));
    let pending_monitor: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let last_clipboard: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let last_clip_img_hash: Arc<Mutex<u64>> = Arc::new(Mutex::new(0));

    // === Task A: WASAPI Audio Capture & Sender (LAN Lossless / WAN Auto Low-Bandwidth ADPCM) ===
    let (audio_tx, mut audio_rx) = mpsc::channel(8);
    audio::spawn_audio_capture(
        running.clone(),
        audio_enabled.clone(),
        low_bw_audio.clone(),
        audio_tx,
    );
    let conn_audio = conn.clone();
    let audio_task = tokio::spawn(async move {
        while let Some(frame) = audio_rx.recv().await {
            if send_audio_frame(&conn_audio, &frame).await.is_err() {
                break;
            }
        }
    });

    // === Task B: Host Clipboard Watcher (Windows -> Client: Text + Screenshots) ===
    let clip_running = running.clone();
    let clip_ctrl_tx = ctrl_tx.clone();
    let clip_last = last_clipboard.clone();
    let clip_img_last = last_clip_img_hash.clone();
    let clip_thread = std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            return;
        };
        if let Ok(cur) = cb.get_text() {
            *clip_last.lock() = cur;
        }
        if let Ok(img) = cb.get_image() {
            *clip_img_last.lock() = fnv1a_bytes(&img.bytes);
        }
        while clip_running.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(450));
            if let Ok(text) = cb.get_text() {
                if !text.is_empty() && text.len() <= 512 * 1024 {
                    let mut guard = clip_last.lock();
                    if *guard != text {
                        *guard = text.clone();
                        let _ = clip_ctrl_tx.send(ControlMessage::ClipboardText { text });
                        continue;
                    }
                }
            }
            if let Ok(img) = cb.get_image() {
                let raw = img.bytes.as_ref();
                if !raw.is_empty() && raw.len() <= 24 * 1024 * 1024 {
                    let h = fnv1a_bytes(raw);
                    let mut guard = clip_img_last.lock();
                    if *guard != h {
                        *guard = h;
                        if let Ok(zstd_rgba) = zstd::bulk::compress(raw, 1) {
                            if zstd_rgba.len() <= 14 * 1024 * 1024 {
                                let _ = clip_ctrl_tx.send(ControlMessage::ClipboardImage {
                                    width: img.width as u32,
                                    height: img.height as u32,
                                    zstd_rgba,
                                });
                            }
                        }
                    }
                }
            }
        }
    });

    // === Task B2: Host Hardware Cursor Shape Watcher (0ms local cursor on client) ===
    let cursor_running = running.clone();
    let cursor_ctrl_tx = ctrl_tx.clone();
    let cursor_thread = std::thread::spawn(move || {
        let mut last_shape = None;
        while cursor_running.load(Ordering::Relaxed) {
            let shape = detect_host_cursor_shape();
            if last_shape != Some(shape) {
                last_shape = Some(shape);
                let _ = cursor_ctrl_tx.send(ControlMessage::CursorShape { shape });
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    });

    // === Task C: Incoming Drag-and-Drop File Receiver ===
    let conn_files = conn.clone();
    let file_ctrl_tx = ctrl_tx.clone();
    let file_task = tokio::spawn(async move {
        while let Ok(uni) = conn_files.accept_uni().await {
            let ctrl_tx = file_ctrl_tx.clone();
            tokio::spawn(async move {
                if let Ok(UniStreamItem::File { file_name, data }) = recv_uni_stream(uni).await {
                    match save_received_file(&file_name, &data) {
                        Ok(saved_path) => {
                            info!(%file_name, bytes = data.len(), path = %saved_path.display(), "Saved dragged file from client");
                            let _ = ctrl_tx.send(ControlMessage::FileReceived {
                                file_name,
                                saved_path: saved_path.display().to_string(),
                                size_bytes: data.len() as u64,
                            });
                        }
                        Err(e) => warn!(error = %e, %file_name, "Failed to save incoming file"),
                    }
                }
            });
        }
    });

    // === Task D: Dedicated OS Thread for GPU Zero-Copy ddagrab OR DXGI/GDI Capture + Encoding ===
    // Capacity 1 + blocking_send provides strict sender-side backpressure:
    // capture NEVER gets more than 1 frame ahead of Wi-Fi transmission (zero bufferbloat!).
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel(1);
    let cap_running = running.clone();
    let cap_policy = policy.clone();
    let cap_mon = pending_monitor.clone();
    let cap_kf = keyframe_requested.clone();
    let cap_ctrl_tx = ctrl_tx.clone();
    let cap_caps = caps.clone();
    let initial_fps = initial_cfg.target_fps.clamp(15, 240);

    let capture_thread = std::thread::spawn(move || {
        // Keep the host display awake and wake it up while a remote client is connected
        keep_display_awake_for_session();
        let mut cur_mon = initial_monitor;
        let mut cur_cfg = initial_cfg;
        let mut target_fps = initial_fps;
        let mut previous_pixels = Vec::new();
        let mut resend = false;
        let mut last_motion_at = Instant::now();
        let mut static_refined = false;
        let mut next_capture = Instant::now();
        let mut last_dims = (init_w, init_h);
        let mut frame_buf: Vec<u8> = Vec::new();
        let mut stats_window = Instant::now();
        let mut frames_in_window = 0u32;
        let mut bytes_in_window = 0usize;
        let mut timed_frames_in_window = 0u32;
        let mut total_cap_us = 0u64;
        let mut total_enc_us = 0u64;

        let ensure_fallback = |fb: &mut Option<(ScreenCapturer, VideoEncoderEngine)>,
                               mon: u32,
                               cfg: StreamConfig|
         -> Option<(u32, u32)> {
            if fb.is_none() {
                match ScreenCapturer::new(mon, test_pattern) {
                    Ok(c) => {
                        let (w, h) = c.dimensions();
                        match VideoEncoderEngine::new(cap_caps.clone(), cfg, w, h) {
                            Ok(enc) => {
                                *fb = Some((c, enc));
                                return Some((w, h));
                            }
                            Err(e) => error!(error = %e, "Failed to init fallback encoder"),
                        }
                    }
                    Err(e) => error!(error = %e, "Failed to init fallback capturer"),
                }
            }
            fb.as_ref().map(|(c, _)| c.dimensions())
        };

        let mut consecutive_encode_errors: u32 = 0;

        while cap_running.load(Ordering::Relaxed) {
            // Expire stale FPS and bitrate values even if the desktop stops changing.
            if stats_window.elapsed() >= Duration::from_secs(1) {
                let secs = stats_window.elapsed().as_secs_f32().max(0.001);
                let fps = frames_in_window as f32 / secs;
                let bitrate_kbps = ((bytes_in_window as f64 * 8.0) / 1000.0 / secs as f64) as u32;
                let sample_count = u64::from(timed_frames_in_window);
                let avg_cap = total_cap_us.checked_div(sample_count).unwrap_or(0) as u32;
                let avg_enc = total_enc_us.checked_div(sample_count).unwrap_or(0) as u32;
                let _ = cap_ctrl_tx.send(ControlMessage::HostStats {
                    capture_us: avg_cap,
                    encode_us: avg_enc,
                    bitrate_kbps,
                    fps,
                    transport,
                });
                stats_window = Instant::now();
                frames_in_window = 0;
                bytes_in_window = 0;
                timed_frames_in_window = 0;
                total_cap_us = 0;
                total_enc_us = 0;
            }

            // Handle monitor switch
            let next_monitor = cap_mon.lock().take();
            if let Some(new_mon) = next_monitor {
                gpu_start = None;
                cur_mon = new_mon;
                previous_pixels.clear();
                resend = false;
                dda_zero_copy = None;
                fallback_pipeline = None;
                let mons = enumerate_monitors();
                let (w, h) = mons
                    .get(cur_mon as usize)
                    .map(|m| (m.width, m.height))
                    .unwrap_or(last_dims);
                if !test_pattern && cur_cfg.codec == prism_proto::VideoCodec::HevcHardware {
                    dda_zero_copy =
                        ZeroCopyDdaEncoder::try_spawn(&cap_caps, cur_mon, w, h, cur_cfg, false)
                            .ok();
                }
                if dda_zero_copy.is_none() {
                    if let Some(dims) = ensure_fallback(&mut fallback_pipeline, cur_mon, cur_cfg) {
                        last_dims = dims;
                    }
                } else {
                    last_dims = (w, h);
                }
                if let Some(message) = screen_changed(last_dims, &fallback_pipeline, &dda_zero_copy)
                {
                    let _ = cap_ctrl_tx.send(message);
                }
                info!(monitor = cur_mon, w = last_dims.0, h = last_dims.1, "Switched active capture monitor");
            }

            // Handle stream config change (codec / bitrate / FPS)
            let (next_config, adaptive) = {
                let policy = cap_policy.lock();
                (policy.effective(), policy.adaptive())
            };
            if next_config != cur_cfg {
                gpu_start = None;
                cur_cfg = next_config;
                target_fps = cur_cfg.target_fps;
                next_capture = Instant::now();
                resend = true;
                // A newly configured encoder starts with an independent frame.
                // Avoid tearing it down again to satisfy the same ABR change.
                cap_kf.store(false, Ordering::Release);
                if cfg!(windows) && !test_pattern && cur_cfg.codec == prism_proto::VideoCodec::HevcHardware {
                    drop(dda_zero_copy.take());
                    fallback_pipeline = None;
                    previous_pixels.clear();
                    dda_zero_copy = ZeroCopyDdaEncoder::try_spawn(
                        &cap_caps,
                        cur_mon,
                        last_dims.0,
                        last_dims.1,
                        cur_cfg,
                        false,
                    )
                    .ok();
                } else {
                    dda_zero_copy = None;
                }
                if dda_zero_copy.is_none() {
                    if let Some((ref cap, ref mut enc)) = fallback_pipeline {
                        let (w, h) = cap.dimensions();
                        if let Err(e) = enc.reconfigure(cur_cfg, w, h) {
                            warn!(error = %e, "Rebuilding capture pipeline after encoder change failed");
                            fallback_pipeline = None;
                            previous_pixels.clear();
                        }
                    } else {
                        if let Some(dims) =
                            ensure_fallback(&mut fallback_pipeline, cur_mon, cur_cfg)
                        {
                            last_dims = dims;
                        }
                    }
                }
                if let Some(message) = screen_changed(last_dims, &fallback_pipeline, &dda_zero_copy)
                {
                    let _ = cap_ctrl_tx.send(message);
                }
            }

            if let Some(probe) = gpu_start.as_mut() {
                match probe.try_recv() {
                    Ok(Ok(encoder)) if (encoder.width, encoder.height) == last_dims => {
                        dda_zero_copy = Some(encoder);
                        gpu_start = None;
                        fallback_pipeline = None;
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                    _ => gpu_start = None,
                }
            }
            // === Fast Path: 100% GPU VRAM Zero-Copy ddagrab -> NVENC ===
            if let Some(ref mut dda) = dda_zero_copy {
                if cap_kf.swap(false, Ordering::AcqRel) {
                    // Explicit keyframe request: respawn ddagrab cleanly for immediate IDR
                    dda_zero_copy = ZeroCopyDdaEncoder::try_spawn(
                        &cap_caps,
                        cur_mon,
                        last_dims.0,
                        last_dims.1,
                        cur_cfg,
                        false,
                    )
                    .ok();
                    continue;
                }

                match dda.recv_frame(Duration::from_millis(50)) {
                    Ok(Some(frame)) => {
                        // FFmpeg supplies packets without separate capture and encode timings.
                        frames_in_window += 1;
                        bytes_in_window += frame.data.len();
                        if frame_tx.blocking_send(frame).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(error = %e, "Zero-copy ddagrab stream interrupted; switching to fallback");
                        dda_zero_copy = None;
                        let _ = ensure_fallback(&mut fallback_pipeline, cur_mon, cur_cfg);
                    }
                }
            } else {
                // === Fallback Path: DXGI/GDI capture_into -> VideoEncoderEngine ===
                if fallback_pipeline.is_none() {
                    if ensure_fallback(&mut fallback_pipeline, cur_mon, cur_cfg).is_none() {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                }
                let frame_interval = Duration::from_secs_f64(1.0 / f64::from(target_fps));
                // Wait before sampling so a newly captured image never sits in a pacing queue.
                if let Some(wait) = next_capture.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }

                if let Some((ref mut capturer, ref mut encoder)) = fallback_pipeline {
                    let cap_t0 = Instant::now();
                    let timeout_ms = frame_interval.as_millis().clamp(4, 33) as u32;
                    let (cap_w, cap_h, dirty_rects) =
                        match capturer.capture_into_with_dirty(timeout_ms, &mut frame_buf) {
                            Ok(Some(res)) => res,
                            Ok(None) if (resend || cap_kf.load(Ordering::Acquire)) && !previous_pixels.is_empty() => {
                                std::mem::swap(&mut frame_buf, &mut previous_pixels);
                                (last_dims.0, last_dims.1, None)
                            }
                            Ok(None) => {
                                // Hybrid Clarity Mode: when hardware HEVC (4:2:0) settles for >= 150ms,
                                // emit one bit-exact Lossless RGB refinement frame for razor-sharp small text!
                                if encoder.active_codec() == prism_proto::VideoCodec::HevcHardware
                                    && !static_refined
                                    && !previous_pixels.is_empty()
                                    && last_dims.0 > 0
                                    && last_dims.1 > 0
                                    && last_motion_at.elapsed() >= Duration::from_millis(350)
                                {
                                    if let Ok(Some(ref_frame)) = encoder.encode_static_lossless_refinement(
                                        &previous_pixels,
                                        last_dims.0,
                                        last_dims.1,
                                    ) {
                                        bytes_in_window += ref_frame.data.len();
                                        frames_in_window += 1;
                                        if frame_tx.blocking_send(ref_frame).is_err() {
                                            return;
                                        }
                                        static_refined = true;
                                    }
                                }
                                continue;
                            }
                            Err(e) => {
                                warn!(error = %e, "Screen capture error");
                                std::thread::sleep(Duration::from_millis(50));
                                continue;
                            }
                        };
                    let ready = Instant::now();
                    let cap_us = ready.duration_since(cap_t0).as_micros() as u64;
                    next_capture = if ready.saturating_duration_since(next_capture) < frame_interval {
                        next_capture + frame_interval
                    } else {
                        ready + frame_interval
                    };

                    let dims_changed = (cap_w, cap_h) != last_dims;
                    if dims_changed {
                        last_dims = (cap_w, cap_h);
                        let _ = cap_ctrl_tx.send(ControlMessage::ScreenChanged {
                            width: cap_w,
                            height: cap_h,
                            active_codec: encoder.active_codec(),
                            color_space: encoder.color_space(),
                        });
                    }

                    let force_kf = cap_kf.swap(false, Ordering::AcqRel) || dims_changed;
                    // Compare complete raw frames, not a sparse hash that could miss a caret
                    // or a one-pixel edit. Never discard an already encoded reference frame.
                    if adaptive && !force_kf && !resend && frame_buf == previous_pixels {
                        if encoder.active_codec() == prism_proto::VideoCodec::HevcHardware
                            && !static_refined
                            && last_dims.0 > 0
                            && last_dims.1 > 0
                            && last_motion_at.elapsed() >= Duration::from_millis(350)
                        {
                            if let Ok(Some(ref_frame)) = encoder.encode_static_lossless_refinement(
                                &previous_pixels,
                                last_dims.0,
                                last_dims.1,
                            ) {
                                bytes_in_window += ref_frame.data.len();
                                frames_in_window += 1;
                                if frame_tx.blocking_send(ref_frame).is_err() {
                                    return;
                                }
                                static_refined = true;
                            }
                        }
                        continue;
                    }
                    let enc_t0 = Instant::now();
                    match encoder.encode_bgra_with_dirty(
                        &frame_buf,
                        cap_w,
                        cap_h,
                        dirty_rects.as_deref(),
                        force_kf,
                    ) {
                        Ok(encoded_list) => {
                            consecutive_encode_errors = 0;
                            if !encoded_list.is_empty() {
                                // GPU startup can finish during the first raw encode.
                                // Prefer it until the first native packet is committed.
                                if let Some(mut probe) = gpu_start.take() {
                                    if let Ok(Ok(encoder)) = probe.try_recv() {
                                        if (encoder.width, encoder.height) == last_dims {
                                            dda_zero_copy = Some(encoder);
                                            fallback_pipeline = None;
                                            continue;
                                        }
                                    }
                                }
                                timed_frames_in_window += 1;
                                total_cap_us += cap_us;
                                total_enc_us += enc_t0.elapsed().as_micros() as u64;
                                resend = false;
                                last_motion_at = Instant::now();
                                static_refined = false;
                                std::mem::swap(&mut frame_buf, &mut previous_pixels);
                            }
                            for frame in encoded_list {
                                frames_in_window += 1;
                                bytes_in_window += frame.data.len();
                                if frame_tx.blocking_send(frame).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                            error!(
                                error = %e,
                                consecutive = consecutive_encode_errors,
                                codec = ?cur_cfg.codec,
                                "Video encode failed"
                            );
                            if consecutive_encode_errors == 3 {
                                warn!("Rebuilding video encoder after 3 consecutive encode errors");
                                let _ = encoder.reconfigure(cur_cfg, cap_w, cap_h);
                                resend = true;
                            } else if consecutive_encode_errors >= 5
                                && cur_cfg.codec != prism_proto::VideoCodec::LosslessRgbTile
                            {
                                warn!(
                                    from_codec = ?cur_cfg.codec,
                                    "Video encoder exited repeatedly; automatically falling back to LosslessRgbTile so video recovers"
                                );
                                cur_cfg.codec = prism_proto::VideoCodec::LosslessRgbTile;
                                let _ = encoder.reconfigure(cur_cfg, cap_w, cap_h);
                                consecutive_encode_errors = 0;
                                resend = true;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }

            }

        }
    });

    // Single persistent strictly-ordered QUIC video stream + Smart WAN ABR & stale-video keyframe recovery
    let conn_video = conn.clone();
    let stream_policy = policy.clone();
    let stream_ctrl = ctrl_tx.clone();
    let abr_low_bw_audio = low_bw_audio.clone();
    let abr_kf = keyframe_requested.clone();
    let video_task = tokio::spawn(async move {
        let mut video_uni = match open_video_stream(&conn_video).await {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "Failed to open persistent video stream");
                return;
            }
        };
        let mut frames_sent = 0u32;
        let mut last_frame = Instant::now();
        let mut backlog_events_in_window = 0u32;
        let mut bytes_sent_in_window = 0u64;
        let mut window_start = Instant::now();
        let mut prev_stats = conn_video.stats();
        let mut awaiting_keyframe = false;

        while let Some(frame) = frame_rx.recv().await {
            // If we just reset a stale/congested video stream, skip dependent P-frames
            // until the next independent keyframe arrives on a fresh stream.
            if awaiting_keyframe {
                if !frame.is_keyframe {
                    continue;
                }
                match open_video_stream(&conn_video).await {
                    Ok(fresh) => {
                        video_uni = fresh;
                        awaiting_keyframe = false;
                        info!(frame_id = frame.frame_id, "Recovered stale video on fresh stream with independent keyframe");
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to open recovery video stream");
                        break;
                    }
                }
            }

            if last_frame.elapsed() >= Duration::from_secs(1) {
                window_start = Instant::now();
                prev_stats = conn_video.stats();
                frames_sent = 0;
                bytes_sent_in_window = 0;
                backlog_events_in_window = 0;
            }
            last_frame = Instant::now();
            let frame_bytes = frame.data.len() as u64;
            let send_t0 = Instant::now();
            match tokio::time::timeout(
                Duration::from_millis(260),
                write_video_stream_frame(&mut video_uni, &frame),
            )
            .await
            {
                Ok(Ok(())) => {
                    frames_sent += 1;
                    bytes_sent_in_window += frame_bytes;
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "Failed to send video frame");
                    break;
                }
                Err(_) => {
                    // Video stream stalled under severe WAN loss/congestion: reset expired stream
                    // and recover cleanly from the next independent keyframe without blocking control/input!
                    warn!(frame_id = frame.frame_id, "Video frame send timed out; resetting stale stream for keyframe recovery");
                    let _ = video_uni.reset(1u32.into());
                    awaiting_keyframe = true;
                    backlog_events_in_window += 2;
                    abr_kf.store(true, Ordering::Release);
                    continue;
                }
            }

            let send_ms = send_t0.elapsed().as_millis() as u32;
            let rtt_ms = conn_video.rtt().as_millis() as u32;

            // Auto-switch audio codec: studio lossless on LAN (<20ms), low-bandwidth ADPCM on WAN (>=25ms)
            if rtt_ms >= 25 {
                abr_low_bw_audio.store(true, Ordering::Relaxed);
            } else if rtt_ms <= 18 {
                abr_low_bw_audio.store(false, Ordering::Relaxed);
            }

            if send_ms > 60 {
                backlog_events_in_window += 1;
            }

            if window_start.elapsed() >= Duration::from_secs(2) {
                let secs = window_start.elapsed().as_secs_f64().max(0.1);
                let goodput_kbps = ((bytes_sent_in_window as f64 * 8.0) / 1000.0 / secs) as u32;

                let cur_stats = conn_video.stats();
                let delta_sent = cur_stats
                    .path
                    .sent_packets
                    .saturating_sub(prev_stats.path.sent_packets);
                let delta_lost = cur_stats
                    .path
                    .lost_packets
                    .saturating_sub(prev_stats.path.lost_packets);
                // Require at least 30 packets in the 2s window so 1-2 stray Wi-Fi retries
                // on a mostly idle desktop never masquerade as 5-10% WAN packet loss.
                let loss_rate = if delta_sent >= 30 {
                    (delta_lost as f32) / (delta_sent as f32)
                } else {
                    0.0
                };
                prev_stats = cur_stats;

                let sample = AbrSample {
                    rtt_ms,
                    loss_rate,
                    goodput_kbps,
                    send_backlog_events: backlog_events_in_window,
                };
                let mut policy = stream_policy.lock();
                if policy.observe(sample, frames_sent) {
                    let effective = policy.effective();
                    if supports_refresh {
                        let _ = stream_ctrl.send(policy.status());
                    }
                    info!(
                        rtt_ms,
                        loss_pct = loss_rate * 100.0,
                        goodput_kbps,
                        backlog = backlog_events_in_window,
                        bitrate = effective.bitrate_kbps,
                        fps = effective.target_fps,
                        "Adjusted streaming limits"
                    );
                }
                frames_sent = 0;
                backlog_events_in_window = 0;
                bytes_sent_in_window = 0;
                window_start = Instant::now();
            }
        }
    });

    // Control, input, clipboard & display management loop
    let mut injector = InputInjector::new(initial_monitor);
    let mut display_guard = DisplaySessionGuard::new();
    let mut active_monitor = initial_monitor;
    let report_modes = prism_net::supports_display_modes(&conn);
    // Driver validation may take over 100 ms. Keep input live and bound the
    // number of concurrent driver queries to one per session.
    let load_modes = |index| {
        tokio::task::spawn_blocking(move || display::display_modes(index, !view_only && !test_pattern))
    };
    let mut mode_job = report_modes.then(|| load_modes(active_monitor));
    let mut offered = None;
    let _ = peer_id;

    loop {
        // Keep the same read future if the job finishes mid-message. Restarting
        // a partially consumed length-prefixed read would desync the stream.
        let next = read_control(&mut ctrl_recv);
        tokio::pin!(next);
        let message = loop {
            let Some(job) = &mut mode_job else { break next.await };
            tokio::select! {
                msg = &mut next => break msg,
                result = job => {
                    let options = result.unwrap_or_else(|_| display::display_modes(active_monitor, false));
                    if options.monitor_index != active_monitor {
                        mode_job = Some(load_modes(active_monitor));
                        continue;
                    }
                    mode_job = None;
                    let _ = ctrl_tx.send(ControlMessage::DisplayModes(options.clone()));
                    offered = Some(options);
                }
            }
        };
        let Ok(msg) = message else { break };
        match msg {
            ControlMessage::Input(ev) => {
                if !view_only {
                    injector.handle_event(ev);
                }
            }
            ControlMessage::SetStreamConfig(cfg) => {
                policy.lock().configure(caps.resolve(cfg), false);
            }
            ControlMessage::SetStreamPolicy { config, adaptive } if supports_refresh => {
                let mut policy = policy.lock();
                policy.configure(caps.resolve(config), adaptive);
                let _ = ctrl_tx.send(policy.status());
            }
            ControlMessage::RequestKeyFrame => {
                keyframe_requested.store(true, Ordering::Release);
            }
            ControlMessage::Ping { client_ts_us } => {
                let _ = ctrl_tx.send(ControlMessage::Pong {
                    client_ts_us,
                    host_ts_us: now_us(),
                });
            }
            ControlMessage::ClipboardText { text } => {
                if !view_only {
                    *last_clipboard.lock() = text.clone();
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_text(text);
                    }
                }
            }
            ControlMessage::ClipboardImage {
                width,
                height,
                zstd_rgba,
            } => {
                if !view_only {
                    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
                    if expected > 0 && expected <= 24 * 1024 * 1024 {
                        if let Ok(rgba) = zstd::bulk::decompress(&zstd_rgba, expected) {
                            *last_clip_img_hash.lock() = fnv1a_bytes(&rgba);
                            if let Ok(mut cb) = arboard::Clipboard::new() {
                                let _ = cb.set_image(arboard::ImageData {
                                    width: width as usize,
                                    height: height as usize,
                                    bytes: std::borrow::Cow::Owned(rgba),
                                });
                            }
                        }
                    }
                }
            }
            ControlMessage::SwitchMonitor { monitor_index } => {
                if enumerate_monitors()
                    .iter()
                    .any(|m| m.index == monitor_index)
                {
                    active_monitor = monitor_index;
                    injector.select_monitor(active_monitor);
                    *pending_monitor.lock() = Some(monitor_index);
                }
                offered = None;
                if report_modes && mode_job.is_none() {
                    mode_job = Some(load_modes(active_monitor));
                }
            }
            ControlMessage::SetDisplayMode {
                width,
                height,
                refresh_hz,
            } => {
                let requested = prism_proto::DisplayMode {
                    width,
                    height,
                    refresh_hz,
                };
                let restore = width == 0 && height == 0;
                let result = if view_only || test_pattern {
                    Err(anyhow::anyhow!("此会话不允许切换主机分辨率"))
                } else if report_modes
                    && !restore
                    && !offered
                        .as_ref()
                        .is_some_and(|m| m.supported.contains(&requested))
                {
                    Err(anyhow::anyhow!(
                        "主机不支持所选显示模式，请重新选择或使用本地缩放"
                    ))
                } else {
                    display_guard.set_display_mode(active_monitor, width, height, refresh_hz)
                };
                match &result {
                    Ok(actual) => {
                        if let Some(v_mon) = display_guard.active_monitor_override() {
                            active_monitor = v_mon;
                        } else if restore {
                            active_monitor = 0;
                        }
                        // Recreate capture only after a real change. Forcing an IDR
                        // alone keeps ddagrab's previous desktop dimensions.
                        let previous = offered.as_mut().and_then(|m| m.current.replace(*actual));
                        if previous != Some(*actual) || display_guard.active_monitor_override().is_some() || restore {
                            injector.select_monitor(active_monitor);
                            *pending_monitor.lock() = Some(active_monitor);
                            if report_modes {
                                let updated = crate::display::display_modes(active_monitor, !view_only && !test_pattern);
                                offered = Some(updated.clone());
                                let _ = ctrl_tx.send(ControlMessage::DisplayModes(updated));
                            }
                        }
                    }
                    Err(e) => warn!(error = %e, "SetDisplayMode failed"),
                }
                if report_modes {
                    let _ = ctrl_tx.send(ControlMessage::DisplayModeResult {
                        monitor_index: active_monitor,
                        result: result.map_err(|e| e.to_string()),
                    });
                }
            }
            ControlMessage::SetPrivacyScreen { enabled } => {
                if !view_only {
                    display_guard.set_privacy_screen(enabled);
                }
            }
            ControlMessage::SetAudioEnabled { enabled } => {
                audio_enabled.store(enabled, Ordering::Relaxed);
            }
            ControlMessage::ListDir { path } => {
                let listing = build_dir_listing(&path);
                let _ = ctrl_tx.send(listing);
            }
            ControlMessage::DownloadFile { path } => {
                let conn_dl = conn.clone();
                let ctrl_dl = ctrl_tx.clone();
                tokio::spawn(async move {
                    let p = PathBuf::from(&path);
                    let file_name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("download.bin")
                        .to_string();
                    match tokio::fs::read(&p).await {
                        Ok(data) if data.len() <= 256 * 1024 * 1024 => {
                            if let Err(e) = send_file_bytes(&conn_dl, &file_name, &data).await {
                                warn!(error = %e, %file_name, "Failed to stream requested file to client");
                            } else {
                                info!(%file_name, bytes = data.len(), "Streamed file to client");
                            }
                        }
                        Ok(data) => {
                            let _ = ctrl_dl.send(ControlMessage::DirListing {
                                path: p.parent().map(|x| x.display().to_string()).unwrap_or_default(),
                                parent_path: None,
                                entries: Vec::new(),
                                error: Some(format!(
                                    "文件过大 ({:.1} MB)，当前单文件上限 256 MB",
                                    data.len() as f64 / (1024.0 * 1024.0)
                                )),
                            });
                        }
                        Err(e) => {
                            warn!(error = %e, %path, "Failed to read requested file");
                        }
                    }
                });
            }
            _ => {}
        }
    }

    // Cleanup on disconnect (automatically releases held keys, restores display resolution & screen power!)
    injector.release_all();
    running.store(false, Ordering::Relaxed);
    video_task.abort();
    audio_task.abort();
    file_task.abort();
    send_task.abort();
    let _ = capture_thread.join();
    drop(display_guard);
    let _ = clip_thread.join();
    let _ = cursor_thread.join();
    Ok(())
}

fn screen_changed(
    (width, height): (u32, u32),
    fallback: &Option<(ScreenCapturer, VideoEncoderEngine)>,
    dda: &Option<ZeroCopyDdaEncoder>,
) -> Option<ControlMessage> {
    let (active_codec, color_space) = if let Some(encoder) = dda {
        (encoder.codec, prism_proto::ColorSpace::Yuv444FullBt709)
    } else {
        let (_, encoder) = fallback.as_ref()?;
        (encoder.active_codec(), encoder.color_space())
    };
    Some(ControlMessage::ScreenChanged {
        width,
        height,
        active_codec,
        color_space,
    })
}

fn build_dir_listing(raw_path: &str) -> ControlMessage {
    let target = if raw_path.trim().is_empty() {
        default_browse_dir()
    } else if raw_path.trim() == "~" {
        default_home_dir()
    } else {
        PathBuf::from(raw_path.trim())
    };

    let parent_path = target.parent().map(|p| p.display().to_string());
    let mut entries = Vec::new();
    match std::fs::read_dir(&target) {
        Ok(rd) => {
            for item in rd.flatten().take(300) {
                let name = item.file_name().to_string_lossy().to_string();
                let meta = item.metadata().ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                let size_bytes = if is_dir {
                    0
                } else {
                    meta.as_ref().map(|m| m.len()).unwrap_or(0)
                };
                entries.push(RemoteFileEntry {
                    name,
                    full_path: item.path().display().to_string(),
                    is_dir,
                    size_bytes,
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            ControlMessage::DirListing {
                path: target.display().to_string(),
                parent_path,
                entries,
                error: None,
            }
        }
        Err(e) => ControlMessage::DirListing {
            path: target.display().to_string(),
            parent_path,
            entries: Vec::new(),
            error: Some(format!("无法读取目录: {e}")),
        },
    }
}

fn default_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn default_browse_dir() -> PathBuf {
    let home = default_home_dir();
    let desktop = home.join("Desktop");
    if desktop.is_dir() {
        desktop
    } else {
        home
    }
}

fn save_received_file(file_name: &str, data: &[u8]) -> Result<PathBuf> {
    let base_name = std::path::Path::new(file_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("received_file.bin");

    let desktop = std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Desktop").join("PrismDesk-Received"))
        .unwrap_or_else(|_| PathBuf::from("PrismDesk-Received"));
    std::fs::create_dir_all(&desktop)?;

    let mut target = desktop.join(base_name);
    if target.exists() {
        let stem = target
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let ext = target
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        target = desktop.join(format!("{stem}-{}{ext}", now_us() % 100_000));
    }
    std::fs::write(&target, data)?;
    Ok(target)
}

fn generate_password() -> String {
    const CHARS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::thread_rng();
    let part = |rng: &mut rand::rngs::ThreadRng| -> String {
        (0..4)
            .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
            .collect()
    };
    format!("{}-{}", part(&mut rng), part(&mut rng))
}

fn host_machine_name() -> String {
    if let Ok(name) = std::env::var("COMPUTERNAME") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("scutil")
            .args(["--get", "ComputerName"])
            .output()
        {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME") {
        if !name.trim().is_empty() {
            return name;
        }
    }
    if cfg!(target_os = "macos") {
        "Mac".to_string()
    } else {
        "Windows-Host".to_string()
    }
}

/// Prevent Windows idle display-off / sleep during a remote session and wake a dark monitor.
#[cfg(windows)]
fn keep_display_awake_for_session() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
    display::wake_monitor();
}

#[cfg(not(windows))]
fn keep_display_awake_for_session() {}

fn fnv1a_bytes(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let step = if data.len() > 65536 { 16 } else { 1 };
    let mut i = 0;
    while i < data.len() {
        h ^= data[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += step;
    }
    h ^ (data.len() as u64)
}

#[derive(Debug, Clone, Copy)]
struct AbrSample {
    rtt_ms: u32,
    loss_rate: f32,
    goodput_kbps: u32,
    send_backlog_events: u32,
}

/// Congestion-aware WAN bitrate controller that distinguishes fixed high RTT (ample bandwidth)
/// from genuine queueing/packet-loss congestion using RTT delta vs baseline, loss rate,
/// send backlog, and effective goodput.
struct WanAbrController {
    cur_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    min_bitrate_kbps: u32,
    baseline_rtt_ms: f32,
    baseline_initialized: bool,
    healthy_windows: u32,
    cooldown_windows: u32,
}

impl WanAbrController {
    fn new(max_bitrate_kbps: u32) -> Self {
        let max_kbps = max_bitrate_kbps.max(2_000);
        Self {
            cur_bitrate_kbps: max_kbps,
            max_bitrate_kbps: max_kbps,
            min_bitrate_kbps: 2_000u32.min(max_kbps),
            baseline_rtt_ms: 0.0,
            baseline_initialized: false,
            healthy_windows: 0,
            cooldown_windows: 0,
        }
    }

    /// Evaluate one 2-second window. Returns `Some((new_bitrate_kbps, request_keyframe))` on change.
    fn update(&mut self, s: AbrSample) -> Option<(u32, bool)> {
        let rtt = s.rtt_ms as f32;
        if !self.baseline_initialized {
            self.baseline_rtt_ms = rtt;
            self.baseline_initialized = true;
        } else if rtt < self.baseline_rtt_ms {
            self.baseline_rtt_ms = rtt;
        } else if s.send_backlog_events == 0 && s.loss_rate < 0.005 {
            // Very slow upward drift so route changes don't permanently pin an old low baseline
            self.baseline_rtt_ms = self.baseline_rtt_ms * 0.97 + rtt * 0.03;
        }

        let rtt_delta_ms = (rtt - self.baseline_rtt_ms).max(0.0);
        // On a low-RTT LAN/Wi-Fi link (rtt < 70ms), a brief Wi-Fi jitter spike without
        // send backlog must NOT trigger WAN congestion step-down (which drops adaptive FPS to 15!).
        let rtt_queue_spike = rtt_delta_ms >= 35.0 && (rtt >= 70.0 || s.send_backlog_events >= 2);
        let loss_congested = if rtt < 25.0 && s.send_backlog_events == 0 {
            s.loss_rate >= 0.08
        } else {
            s.loss_rate >= 0.02
        };
        // A VBR desktop encoder naturally emits only 1-3 Mbps when mostly static; only treat
        // low goodput as a bandwidth ceiling when accompanied by sustained backlog AND loss/RTT spike!
        let goodput_constrained = s.send_backlog_events >= 3
            && (loss_congested || rtt_queue_spike)
            && s.goodput_kbps > 0
            && s.goodput_kbps < (self.cur_bitrate_kbps.saturating_mul(65) / 100);
        let congested = loss_congested
            || s.send_backlog_events >= 3
            || rtt_queue_spike
            || goodput_constrained;

        if self.cooldown_windows > 0 {
            self.cooldown_windows -= 1;
        }

        if congested {
            self.healthy_windows = 0;
            if self.cooldown_windows == 0 && self.cur_bitrate_kbps > self.min_bitrate_kbps {
                let mut next = ((self.cur_bitrate_kbps as f32) * 0.72) as u32;
                if goodput_constrained {
                    let cap = ((s.goodput_kbps as f32) * 0.90) as u32;
                    next = next.min(cap.max(self.min_bitrate_kbps));
                }
                next = next.max(self.min_bitrate_kbps);
                if next < self.cur_bitrate_kbps {
                    self.cur_bitrate_kbps = next;
                    self.cooldown_windows = 2; // 4s cooldown between step-downs
                    return Some((self.cur_bitrate_kbps, true));
                }
            }
            return None;
        }

        // Healthy window (even on a fixed 120ms RTT link, as long as delta RTT <= 12ms and no loss/backlog!)
        if s.loss_rate < 0.005 && rtt_delta_ms <= 12.0 && s.send_backlog_events == 0 {
            self.healthy_windows += 1;
            if self.cur_bitrate_kbps < self.max_bitrate_kbps
                && self.healthy_windows >= 3
                && self.cooldown_windows == 0
            {
                let next = (((self.cur_bitrate_kbps as f32) * 1.20) as u32).min(self.max_bitrate_kbps);
                // A 20% step from the 2 Mbps floor is exactly 400 kbps.
                if next > self.cur_bitrate_kbps {
                    self.cur_bitrate_kbps = next;
                    self.cooldown_windows = 2;
                    return Some((self.cur_bitrate_kbps, false));
                }
            }
        } else {
            self.healthy_windows = 0;
        }

        None
    }
}

#[cfg(test)]
mod abr_tests {
    use super::*;

    #[test]
    fn abr_keeps_full_bitrate_on_fixed_high_rtt_with_ample_bandwidth() {
        let mut abr = WanAbrController::new(15_000);
        // Fixed 120ms WAN RTT, 0% packet loss, 0 backlog, full 15 Mbps goodput
        for _ in 0..10 {
            let adj = abr.update(AbrSample {
                rtt_ms: 120,
                loss_rate: 0.0,
                goodput_kbps: 14_500,
                send_backlog_events: 0,
            });
            assert!(adj.is_none(), "fixed high RTT with ample bandwidth must NOT step down");
            assert_eq!(abr.cur_bitrate_kbps, 15_000);
        }

        // Even if starting from a stepped-down bitrate, fixed 120ms healthy link must ramp back up!
        abr.cur_bitrate_kbps = 8_000;
        let mut ramped = false;
        for _ in 0..15 {
            if let Some((new_kbps, kf)) = abr.update(AbrSample {
                rtt_ms: 120,
                loss_rate: 0.0,
                goodput_kbps: 8_000,
                send_backlog_events: 0,
            }) {
                assert!(!kf);
                assert!(new_kbps > 8_000);
                ramped = true;
            }
        }
        assert!(ramped, "fixed high RTT healthy link must recover bitrate");
        assert_eq!(abr.cur_bitrate_kbps, 15_000);
    }

    #[test]
    fn abr_steps_down_on_constrained_bandwidth_and_packet_loss_then_recovers() {
        let mut abr = WanAbrController::new(15_000);
        // Establish 40ms baseline RTT
        assert!(abr
            .update(AbrSample {
                rtt_ms: 40,
                loss_rate: 0.0,
                goodput_kbps: 14_000,
                send_backlog_events: 0,
            })
            .is_none());

        // Bandwidth tightens to 5 Mbps with 5% packet loss, backlog, and +50ms queueing delay
        let step1 = abr.update(AbrSample {
            rtt_ms: 90,
            loss_rate: 0.05,
            goodput_kbps: 5_000,
            send_backlog_events: 3,
        });
        let (kbps1, req_kf) = step1.expect("must step down on loss + constrained goodput");
        assert!(req_kf, "step-down should request fresh keyframe");
        assert!(kbps1 <= 5_000, "should cap near constrained goodput, got {kbps1}");

        // Network recovers: 40ms RTT, 0% loss, 0 backlog -> ramps back up toward 15 Mbps
        let mut recovered = kbps1;
        for _ in 0..25 {
            if let Some((new_kbps, _)) = abr.update(AbrSample {
                rtt_ms: 40,
                loss_rate: 0.0,
                goodput_kbps: recovered,
                send_backlog_events: 0,
            }) {
                recovered = new_kbps;
            }
        }
        assert!(recovered > kbps1 + 3_000, "bitrate should recover once congestion clears");
    }

    #[test]
    fn abr_never_collapses_vbr_desktop_on_lan_single_backlog() {
        let mut abr = WanAbrController::new(15_000);
        // 6ms LAN with VBR desktop naturally emitting ~3 Mbps and a single transient write hiccup
        for _ in 0..5 {
            let adj = abr.update(AbrSample {
                rtt_ms: 6,
                loss_rate: 0.0,
                goodput_kbps: 3_045,
                send_backlog_events: 1,
            });
            assert!(adj.is_none(), "VBR desktop on 6ms LAN must not collapse to 2.7 Mbps / 15 FPS");
            assert_eq!(abr.cur_bitrate_kbps, 15_000);
        }
    }
}
