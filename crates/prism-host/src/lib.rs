mod audio;
mod capture;
mod display;
mod encoder;
mod input;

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
    let auth_req = match read_control(&mut ctrl_recv).await? {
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

    // 2. Initialize GPU Zero-Copy ddagrab -> NVENC first (100% VRAM, 0 CPU copy, 0ms local cursor),
    //    automatically falling back to DXGI/GDI + VideoEncoderEngine when needed.
    let mon_dims = monitors
        .get(initial_monitor as usize)
        .map(|m| (m.width, m.height))
        .unwrap_or((1920, 1080));

    let mut dda_zero_copy = if !test_pattern
        && auth_req.preferred_config.codec == prism_proto::VideoCodec::HevcHardware
    {
        match ZeroCopyDdaEncoder::try_spawn(
            &caps,
            initial_monitor,
            mon_dims.0,
            mon_dims.1,
            auth_req.preferred_config,
            false,
        ) {
            Ok(enc) => Some(enc),
            Err(e) => {
                warn!(error = %e, "Zero-copy ddagrab unavailable, falling back to DXGI/GDI capture pipeline");
                None
            }
        }
    } else {
        None
    };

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
        "Client authenticated; starting 4:4:4 + studio audio stream"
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
    let pending_config: Arc<Mutex<Option<StreamConfig>>> = Arc::new(Mutex::new(None));
    let user_target_config: Arc<Mutex<StreamConfig>> =
        Arc::new(Mutex::new(auth_req.preferred_config));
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
    let cap_cfg = pending_config.clone();
    let cap_mon = pending_monitor.clone();
    let cap_kf = keyframe_requested.clone();
    let cap_ctrl_tx = ctrl_tx.clone();
    let cap_caps = caps.clone();
    let initial_cfg = auth_req.preferred_config;
    let initial_fps = initial_cfg.target_fps.max(15).min(240);

    let capture_thread = std::thread::spawn(move || {
        // Keep the host display awake and wake it up while a remote client is connected
        keep_display_awake_for_session();
        let mut cur_mon = initial_monitor;
        let mut cur_cfg = initial_cfg;
        let mut target_fps = initial_fps;
        let mut last_dims = (init_w, init_h);
        let mut frame_buf: Vec<u8> = Vec::new();
        let mut stats_window = Instant::now();
        let mut frames_in_window = 0u32;
        let mut bytes_in_window = 0usize;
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

        while cap_running.load(Ordering::Relaxed) {
            // Handle monitor switch
            if let Some(new_mon) = cap_mon.lock().take() {
                cur_mon = new_mon;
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
                let _ = cap_ctrl_tx.send(ControlMessage::ScreenChanged {
                    width: last_dims.0,
                    height: last_dims.1,
                    active_codec: cur_cfg.codec,
                    color_space: prism_proto::ColorSpace::Yuv444FullBt709,
                });
                info!(monitor = cur_mon, w = last_dims.0, h = last_dims.1, "Switched active capture monitor");
            }

            // Handle stream config change (codec / bitrate / FPS)
            if let Some(new_cfg) = cap_cfg.lock().take() {
                cur_cfg = new_cfg;
                target_fps = cur_cfg.target_fps.max(15).min(240);
                if !test_pattern && cur_cfg.codec == prism_proto::VideoCodec::HevcHardware {
                    dda_zero_copy = None;
                    fallback_pipeline = None;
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
                            error!(error = %e, "Failed to reconfigure encoder");
                        }
                    } else {
                        let _ = ensure_fallback(&mut fallback_pipeline, cur_mon, cur_cfg);
                    }
                }
                let _ = cap_ctrl_tx.send(ControlMessage::ScreenChanged {
                    width: last_dims.0,
                    height: last_dims.1,
                    active_codec: cur_cfg.codec,
                    color_space: if cur_cfg.codec == prism_proto::VideoCodec::LosslessRgbTile {
                        prism_proto::ColorSpace::Bgra8
                    } else {
                        prism_proto::ColorSpace::Yuv444FullBt709
                    },
                });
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

                let t0 = Instant::now();
                match dda.recv_frame(Duration::from_millis(50)) {
                    Ok(Some(frame)) => {
                        let enc_us = t0.elapsed().as_micros().min(30_000) as u64;
                        frames_in_window += 1;
                        bytes_in_window += frame.data.len();
                        total_cap_us += 500; // GPU zero-copy capture is ~0.5ms
                        total_enc_us += enc_us;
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
                let frame_interval = Duration::from_micros(1_000_000 / (target_fps as u64).max(1));
                let loop_start = Instant::now();

                if let Some((ref mut capturer, ref mut encoder)) = fallback_pipeline {
                    let cap_t0 = Instant::now();
                    let timeout_ms = frame_interval.as_millis().clamp(4, 33) as u32;
                    let (cap_w, cap_h) = match capturer.capture_into(timeout_ms, &mut frame_buf) {
                        Ok(Some(dims)) => dims,
                        Ok(None) => continue,
                        Err(e) => {
                            warn!(error = %e, "Screen capture error");
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    };
                    let cap_us = cap_t0.elapsed().as_micros() as u64;

                    if (cap_w, cap_h) != last_dims {
                        last_dims = (cap_w, cap_h);
                        let _ = cap_ctrl_tx.send(ControlMessage::ScreenChanged {
                            width: cap_w,
                            height: cap_h,
                            active_codec: encoder.active_codec(),
                            color_space: encoder.color_space(),
                        });
                    }

                    let force_kf = cap_kf.swap(false, Ordering::AcqRel);
                    let enc_t0 = Instant::now();
                    match encoder.encode_bgra(&frame_buf, cap_w, cap_h, force_kf) {
                        Ok(encoded_list) => {
                            let enc_us = enc_t0.elapsed().as_micros() as u64;
                            for frame in encoded_list {
                                frames_in_window += 1;
                                bytes_in_window += frame.data.len();
                                total_cap_us += cap_us;
                                total_enc_us += enc_us;
                                if frame_tx.blocking_send(frame).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            error!(error = %e, "Video encode failed");
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }

                let elapsed = loop_start.elapsed();
                if elapsed < frame_interval {
                    std::thread::sleep(frame_interval - elapsed);
                }
            }

            if stats_window.elapsed() >= Duration::from_secs(1) {
                let secs = stats_window.elapsed().as_secs_f32().max(0.001);
                let fps = frames_in_window as f32 / secs;
                let bitrate_kbps = ((bytes_in_window as f64 * 8.0) / 1000.0 / secs as f64) as u32;
                let avg_cap = if frames_in_window > 0 {
                    (total_cap_us / frames_in_window as u64) as u32
                } else {
                    0
                };
                let avg_enc = if frames_in_window > 0 {
                    (total_enc_us / frames_in_window as u64) as u32
                } else {
                    0
                };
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
                total_cap_us = 0;
                total_enc_us = 0;
            }
        }
    });

    // Single persistent strictly-ordered QUIC video stream + Smart ABR & WAN audio auto-switching
    let conn_video = conn.clone();
    let abr_pending_cfg = pending_config.clone();
    let abr_user_cfg = user_target_config.clone();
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
        let mut cur_abr_kbps = abr_user_cfg.lock().bitrate_kbps.max(3_000);
        let mut last_abr_adjust = Instant::now();
        let mut healthy_since = Instant::now();
        let mut slow_sends_in_window = 0u32;
        let mut window_start = Instant::now();

        while let Some(frame) = frame_rx.recv().await {
            let send_t0 = Instant::now();
            if let Err(e) = write_video_stream_frame(&mut video_uni, &frame).await {
                warn!(error = %e, "Failed to send video frame");
                break;
            }
            let send_ms = send_t0.elapsed().as_millis() as u32;
            let rtt_ms = conn_video.rtt().as_millis() as u32;

            // Auto-switch audio codec: studio lossless on LAN (<20ms), low-bandwidth ADPCM on WAN (>=25ms)
            if rtt_ms >= 25 {
                abr_low_bw_audio.store(true, Ordering::Relaxed);
            } else if rtt_ms <= 18 {
                abr_low_bw_audio.store(false, Ordering::Relaxed);
            }

            if send_ms > 38 {
                slow_sends_in_window += 1;
            }
            if window_start.elapsed() >= Duration::from_secs(2) {
                let user_cfg = *abr_user_cfg.lock();
                let max_kbps = user_cfg.bitrate_kbps.max(3_000);
                let min_kbps = 3_000u32.min(max_kbps);
                if cur_abr_kbps > max_kbps {
                    cur_abr_kbps = max_kbps;
                }

                let congested = rtt_ms >= 85 || slow_sends_in_window >= 3;
                if congested {
                    healthy_since = Instant::now();
                    if last_abr_adjust.elapsed() >= Duration::from_secs(4) && cur_abr_kbps > min_kbps {
                        let next_kbps = ((cur_abr_kbps as f32) * 0.72) as u32;
                        cur_abr_kbps = next_kbps.max(min_kbps);
                        let mut adapted = user_cfg;
                        adapted.bitrate_kbps = cur_abr_kbps;
                        *abr_pending_cfg.lock() = Some(adapted);
                        abr_kf.store(true, Ordering::Release);
                        last_abr_adjust = Instant::now();
                        info!(rtt_ms, slow_sends_in_window, new_kbps = cur_abr_kbps, "ABR stepped down bitrate for weak network");
                    }
                } else if rtt_ms <= 50
                    && slow_sends_in_window == 0
                    && cur_abr_kbps < max_kbps
                    && healthy_since.elapsed() >= Duration::from_secs(8)
                    && last_abr_adjust.elapsed() >= Duration::from_secs(5)
                {
                    let next_kbps = (((cur_abr_kbps as f32) * 1.25) as u32).min(max_kbps);
                    if next_kbps > cur_abr_kbps + 500 {
                        cur_abr_kbps = next_kbps;
                        let mut adapted = user_cfg;
                        adapted.bitrate_kbps = cur_abr_kbps;
                        *abr_pending_cfg.lock() = Some(adapted);
                        last_abr_adjust = Instant::now();
                        info!(rtt_ms, new_kbps = cur_abr_kbps, "ABR stepped up bitrate on healthy network");
                    }
                }

                slow_sends_in_window = 0;
                window_start = Instant::now();
            }
        }
    });

    // Control, input, clipboard & display management loop
    let mut injector = InputInjector::new();
    let mut display_guard = DisplaySessionGuard::new();
    let mut active_monitor = initial_monitor;
    let _ = peer_id;

    while let Ok(msg) = read_control(&mut ctrl_recv).await {
        match msg {
            ControlMessage::Input(ev) => {
                if !view_only {
                    injector.handle_event(ev);
                }
            }
            ControlMessage::SetStreamConfig(cfg) => {
                *user_target_config.lock() = cfg;
                *pending_config.lock() = Some(cfg);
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
                active_monitor = monitor_index;
                *pending_monitor.lock() = Some(monitor_index);
            }
            ControlMessage::SetDisplayMode {
                width,
                height,
                refresh_hz,
            } => {
                if !view_only {
                    if let Err(e) =
                        display_guard.set_display_mode(active_monitor, width, height, refresh_hz)
                    {
                        warn!(error = %e, "SetDisplayMode failed");
                    } else {
                        keyframe_requested.store(true, Ordering::Release);
                    }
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
    drop(display_guard);
    running.store(false, Ordering::Relaxed);
    video_task.abort();
    audio_task.abort();
    file_task.abort();
    send_task.abort();
    let _ = capture_thread.join();
    let _ = clip_thread.join();
    let _ = cursor_thread.join();
    Ok(())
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
