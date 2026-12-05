use crate::audio::AudioPlayer;
use crate::decoder::{DecodedFrame, VideoDecoderEngine};
use anyhow::Result;
use parking_lot::Mutex;
use prism_net::{
    connect_client, read_control, read_video_stream_frame, recv_uni_stream, send_file_bytes,
    write_control, ConnectTarget, UniStreamItem,
};
use prism_proto::{
    hash_password, AuthRequest, ControlMessage, CursorShapeKind, EncodedFrame, FrameReassembler,
    InputEvent, MonitorInfo, ReassembleResult, RemoteFileEntry, StreamConfig, TransportMode,
    VideoCodec,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

#[derive(Debug, Clone)]
pub enum ConnectionState {
    Disconnected,
    Connecting(String),
    Connected {
        host_name: String,
        transport: TransportMode,
        screen_width: u32,
        screen_height: u32,
        active_codec: VideoCodec,
        available_codecs: Vec<VideoCodec>,
        monitors: Vec<MonitorInfo>,
        audio_available: bool,
    },
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct TelemetryStats {
    pub rtt_ms: f32,
    pub host_fps: f32,
    pub decode_fps: f32,
    pub bitrate_kbps: u32,
    pub capture_ms: f32,
    pub encode_ms: f32,
    pub transport: Option<TransportMode>,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteDirState {
    pub path: String,
    pub parent_path: Option<String>,
    pub entries: Vec<RemoteFileEntry>,
    pub error: Option<String>,
    pub loading: bool,
}

#[derive(Debug, Clone)]
pub struct FileTransferProgress {
    pub file_name: String,
    pub is_upload: bool,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub speed_mbps: f32,
    pub finished: bool,
    pub updated_at: Instant,
}

/// Shared state read by the GUI thread and updated by the network/decoder/audio threads.
pub struct SharedSessionState {
    pub conn_state: Mutex<ConnectionState>,
    pub stats: Mutex<TelemetryStats>,
    pub latest_frame: Mutex<Option<DecodedFrame>>,
    pub ctrl_tx: Mutex<Option<mpsc::UnboundedSender<ControlMessage>>>,
    pub file_tx: Mutex<Option<mpsc::UnboundedSender<PathBuf>>>,
    pub disconnect_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    pub audio_muted: Arc<AtomicBool>,
    pub cursor_shape: Mutex<CursorShapeKind>,
    pub toast: Mutex<Option<(String, Instant)>>,
    pub remote_dir: Mutex<RemoteDirState>,
    pub file_transfer: Mutex<Option<FileTransferProgress>>,
}

impl SharedSessionState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            conn_state: Mutex::new(ConnectionState::Disconnected),
            stats: Mutex::new(TelemetryStats::default()),
            latest_frame: Mutex::new(None),
            ctrl_tx: Mutex::new(None),
            file_tx: Mutex::new(None),
            disconnect_tx: Mutex::new(None),
            audio_muted: Arc::new(AtomicBool::new(false)),
            cursor_shape: Mutex::new(CursorShapeKind::Default),
            toast: Mutex::new(None),
            remote_dir: Mutex::new(RemoteDirState::default()),
            file_transfer: Mutex::new(None),
        })
    }

    pub fn set_toast(&self, msg: impl Into<String>) {
        *self.toast.lock() = Some((msg.into(), Instant::now()));
    }

    pub fn active_toast(&self) -> Option<String> {
        let mut guard = self.toast.lock();
        if let Some((ref msg, ts)) = *guard {
            if ts.elapsed() < Duration::from_secs(5) {
                return Some(msg.clone());
            }
            *guard = None;
        }
        None
    }

    pub fn send_input(&self, ev: InputEvent) {
        if let Some(ref tx) = *self.ctrl_tx.lock() {
            let _ = tx.send(ControlMessage::Input(ev));
        }
    }

    pub fn send_control(&self, msg: ControlMessage) {
        if let Some(ref tx) = *self.ctrl_tx.lock() {
            let _ = tx.send(msg);
        }
    }

    pub fn queue_file_upload(&self, path: PathBuf) {
        if let Some(ref tx) = *self.file_tx.lock() {
            let _ = tx.send(path);
        }
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.audio_muted.store(muted, Ordering::Relaxed);
        self.send_control(ControlMessage::SetAudioEnabled { enabled: !muted });
    }

    pub fn disconnect(&self) {
        if let Some(tx) = self.disconnect_tx.lock().take() {
            let _ = tx.send(());
        }
        *self.ctrl_tx.lock() = None;
        *self.file_tx.lock() = None;
        *self.conn_state.lock() = ConnectionState::Disconnected;
    }
}

pub struct ConnectParams {
    pub target: ConnectTarget,
    pub peer_id: u64,
    pub password: String,
    pub preferred_config: StreamConfig,
}

/// Start an asynchronous connection session on a background Tokio thread.
pub fn start_session(
    shared: Arc<SharedSessionState>,
    params: ConnectParams,
    wake_ui: Arc<dyn Fn() + Send + Sync>,
) {
    shared.disconnect();
    *shared.conn_state.lock() = ConnectionState::Connecting("正在建立 QUIC 加密隧道...".into());
    wake_ui();

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    *shared.disconnect_tx.lock() = Some(stop_tx);

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                *shared.conn_state.lock() = ConnectionState::Error(format!("Tokio 启动失败: {e}"));
                wake_ui();
                return;
            }
        };

        rt.block_on(async move {
            if let Err(e) = run_session(shared.clone(), params, stop_rx, wake_ui.clone()).await {
                let cur = shared.conn_state.lock().clone();
                if !matches!(cur, ConnectionState::Disconnected) {
                    warn!(error = %e, "Remote session terminated with error");
                    *shared.conn_state.lock() = ConnectionState::Error(e.to_string());
                    wake_ui();
                }
            }
            *shared.ctrl_tx.lock() = None;
            *shared.file_tx.lock() = None;
        });
    });
}

async fn run_session(
    shared: Arc<SharedSessionState>,
    params: ConnectParams,
    mut stop_rx: tokio::sync::oneshot::Receiver<()>,
    wake_ui: Arc<dyn Fn() + Send + Sync>,
) -> Result<()> {
    let client_conn = connect_client(params.target).await?;
    let conn = client_conn.connection.clone();
    let transport = client_conn.transport_mode;

    *shared.conn_state.lock() =
        ConnectionState::Connecting(format!("通道已建立 ({transport})，正在验证身份..."));
    wake_ui();

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await?;

    let client_name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PrismClient".into());

    write_control(
        &mut ctrl_send,
        &ControlMessage::AuthRequest(AuthRequest {
            peer_id: params.peer_id,
            password_hash: hash_password(params.peer_id, &params.password),
            client_name,
            preferred_config: params.preferred_config,
        }),
    )
    .await?;

    let auth_resp = match read_control(&mut ctrl_recv).await? {
        ControlMessage::AuthResponse(r) => r,
        other => anyhow::bail!("期望 AuthResponse，收到 {other:?}"),
    };

    if !auth_resp.ok {
        anyhow::bail!(
            "{}",
            auth_resp.reason.unwrap_or_else(|| "身份认证失败".into())
        );
    }

    info!(
        host = %auth_resp.host_name,
        w = auth_resp.screen_width,
        h = auth_resp.screen_height,
        codec = ?auth_resp.active_codec,
        monitors = auth_resp.monitors.len(),
        %transport,
        "Connected to PrismDesk host"
    );

    *shared.conn_state.lock() = ConnectionState::Connected {
        host_name: auth_resp.host_name,
        transport,
        screen_width: auth_resp.screen_width,
        screen_height: auth_resp.screen_height,
        active_codec: auth_resp.active_codec,
        available_codecs: auth_resp.available_codecs,
        monitors: auth_resp.monitors,
        audio_available: auth_resp.audio_available,
    };
    shared.stats.lock().transport = Some(transport);
    wake_ui();

    // Control outbound channel
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    *shared.ctrl_tx.lock() = Some(ctrl_tx.clone());

    let ctrl_send_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_rx.recv().await {
            if write_control(&mut ctrl_send, &msg).await.is_err() {
                break;
            }
        }
    });

    // Drag-and-drop file uploader task
    let (file_tx, mut file_rx) = mpsc::unbounded_channel::<PathBuf>();
    *shared.file_tx.lock() = Some(file_tx);
    let conn_file = conn.clone();
    let shared_file = shared.clone();
    let wake_file = wake_ui.clone();
    let file_upload_task = tokio::spawn(async move {
        while let Some(path) = file_rx.recv().await {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin")
                .to_string();
            shared_file.set_toast(format!("正在发送文件: {file_name} ..."));
            wake_file();
            match tokio::fs::read(&path).await {
                Ok(data) => {
                    let total = data.len() as u64;
                    let t0 = Instant::now();
                    *shared_file.file_transfer.lock() = Some(FileTransferProgress {
                        file_name: file_name.clone(),
                        is_upload: true,
                        bytes_done: 0,
                        total_bytes: total,
                        speed_mbps: 0.0,
                        finished: false,
                        updated_at: Instant::now(),
                    });
                    wake_file();
                    if let Err(e) = send_file_bytes(&conn_file, &file_name, &data).await {
                        *shared_file.file_transfer.lock() = None;
                        shared_file.set_toast(format!("文件发送失败: {e}"));
                        wake_file();
                    } else {
                        let secs = t0.elapsed().as_secs_f32().max(0.01);
                        let mbps = (total as f32 / (1024.0 * 1024.0)) / secs;
                        *shared_file.file_transfer.lock() = Some(FileTransferProgress {
                            file_name: file_name.clone(),
                            is_upload: true,
                            bytes_done: total,
                            total_bytes: total,
                            speed_mbps: mbps,
                            finished: true,
                            updated_at: Instant::now(),
                        });
                        wake_file();
                    }
                }
                Err(e) => {
                    shared_file.set_toast(format!("读取文件失败: {e}"));
                    wake_file();
                }
            }
        }
    });

    // Dedicated cross-platform Audio Player (CoreAudio on macOS / WASAPI on Windows)
    let audio_player = Arc::new(AudioPlayer::new());
    audio_player.set_muted(shared.audio_muted.load(Ordering::Relaxed));

    // Bidirectional clipboard sync watcher (Client -> Host: Text + Screenshots)
    let session_alive = Arc::new(AtomicBool::new(true));
    let last_clipboard = Arc::new(Mutex::new(String::new()));
    let last_clip_img_hash = Arc::new(Mutex::new(0u64));
    let clip_alive = session_alive.clone();
    let clip_last = last_clipboard.clone();
    let clip_img_last = last_clip_img_hash.clone();
    let clip_ctrl = ctrl_tx.clone();
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            return;
        };
        if let Ok(cur) = cb.get_text() {
            *clip_last.lock() = cur;
        }
        if let Ok(img) = cb.get_image() {
            *clip_img_last.lock() = fnv1a_bytes(&img.bytes);
        }
        while clip_alive.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(450));
            if let Ok(text) = cb.get_text() {
                if !text.is_empty() && text.len() <= 512 * 1024 {
                    let mut guard = clip_last.lock();
                    if *guard != text {
                        *guard = text.clone();
                        let _ = clip_ctrl.send(ControlMessage::ClipboardText { text });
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
                                let _ = clip_ctrl.send(ControlMessage::ClipboardImage {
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

    // Dedicated video decoder thread (tight capacity = 2 prevents queue bloat; callback delivers decoded frames immediately!)
    let (enc_tx, enc_rx) = crossbeam_channel::bounded::<EncodedFrame>(2);
    let shared_dec = shared.clone();
    let wake_dec = wake_ui.clone();
    std::thread::spawn(move || {
        let dec_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let win_start = Arc::new(Mutex::new(Instant::now()));
        let sh_cb = shared_dec.clone();
        let wk_cb = wake_dec.clone();
        let cnt_cb = dec_count.clone();
        let win_cb = win_start.clone();

        let on_frame: crate::decoder::FrameCallback = Arc::new(move |f| {
            *sh_cb.latest_frame.lock() = Some(f);
            wk_cb();
            let c = cnt_cb.fetch_add(1, Ordering::Relaxed) + 1;
            let mut ws = win_cb.lock();
            if ws.elapsed() >= Duration::from_secs(1) {
                let fps = c as f32 / ws.elapsed().as_secs_f32().max(0.001);
                sh_cb.stats.lock().decode_fps = fps;
                cnt_cb.store(0, Ordering::Relaxed);
                *ws = Instant::now();
            }
        });

        let mut decoder = VideoDecoderEngine::new(on_frame);
        while let Ok(encoded) = enc_rx.recv() {
            if let Err(e) = decoder.decode(&encoded) {
                error!(error = %e, "Video decode error");
                shared_dec.set_toast(format!("解码提示: {e}"));
                wake_dec();
            }
        }
    });

    // Task 1: Accept multiplexed uni-streams (Persistent ordered video stream + Studio Audio + Downloads)
    let conn_uni = conn.clone();
    let enc_tx_uni = enc_tx.clone();
    let audio_uni = audio_player.clone();
    let muted_flag = shared.audio_muted.clone();
    let shared_uni = shared.clone();
    let wake_uni = wake_ui.clone();
    let uni_task = tokio::spawn(async move {
        while let Ok(uni) = conn_uni.accept_uni().await {
            let tx = enc_tx_uni.clone();
            let ap = audio_uni.clone();
            let mf = muted_flag.clone();
            let sh = shared_uni.clone();
            let wk = wake_uni.clone();
            tokio::spawn(async move {
                let t0 = Instant::now();
                if let Ok(item) = recv_uni_stream(uni).await {
                    match item {
                        UniStreamItem::VideoStream(mut vstream) => {
                            // Strictly sequential ordered frame delivery (zero out-of-order glitches!)
                            while let Ok(frame) = read_video_stream_frame(&mut vstream).await {
                                if tx.send(frame).is_err() {
                                    break;
                                }
                            }
                        }
                        UniStreamItem::Video(frame) => {
                            let _ = tx.try_send(frame);
                        }
                        UniStreamItem::Audio(audio) => {
                            ap.set_muted(mf.load(Ordering::Relaxed));
                            ap.push_frame(&audio);
                        }
                        UniStreamItem::File { file_name, data } => {
                            let total = data.len() as u64;
                            let secs = t0.elapsed().as_secs_f32().max(0.01);
                            let mbps = (total as f32 / (1024.0 * 1024.0)) / secs;
                            match save_downloaded_file(&file_name, &data) {
                                Ok(saved_path) => {
                                    *sh.file_transfer.lock() = Some(FileTransferProgress {
                                        file_name: file_name.clone(),
                                        is_upload: false,
                                        bytes_done: total,
                                        total_bytes: total,
                                        speed_mbps: mbps,
                                        finished: true,
                                        updated_at: Instant::now(),
                                    });
                                    sh.set_toast(format!(
                                        "已下载到本机: {} ({:.2} MB · {:.1} MB/s)",
                                        saved_path.display(),
                                        total as f64 / (1024.0 * 1024.0),
                                        mbps
                                    ));
                                    wk();
                                }
                                Err(e) => {
                                    sh.set_toast(format!("保存下载文件失败: {e}"));
                                    wk();
                                }
                            }
                        }
                    }
                }
            });
        }
    });

    // Task 2: Receive low-latency QUIC video datagrams (LAN / P2P)
    let conn_dg = conn.clone();
    let enc_tx_dg = enc_tx.clone();
    let ctrl_tx_dg = ctrl_tx.clone();
    let dg_task = tokio::spawn(async move {
        let mut reassembler = FrameReassembler::new();
        while let Ok(dgram) = conn_dg.read_datagram().await {
            match reassembler.push_chunk(&dgram) {
                ReassembleResult::Complete(frame) => {
                    let _ = enc_tx_dg.try_send(frame);
                }
                ReassembleResult::FrameDropped { completed, .. } => {
                    let _ = ctrl_tx_dg.send(ControlMessage::RequestKeyFrame);
                    if let Some(frame) = completed {
                        let _ = enc_tx_dg.try_send(frame);
                    }
                }
                ReassembleResult::Incomplete => {}
            }
        }
    });

    // Task 3: Periodic RTT Ping
    let ctrl_tx_ping = ctrl_tx.clone();
    let ping_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            let _ = ctrl_tx_ping.send(ControlMessage::Ping {
                client_ts_us: now_us(),
            });
        }
    });

    // Main loop: read control messages from host or stop on disconnect
    loop {
        tokio::select! {
            _ = &mut stop_rx => {
                conn.close(0u32.into(), b"user disconnect");
                break;
            }
            msg = read_control(&mut ctrl_recv) => {
                match msg {
                    Ok(ControlMessage::Pong { client_ts_us, .. }) => {
                        let rtt_us = now_us().saturating_sub(client_ts_us);
                        shared.stats.lock().rtt_ms = rtt_us as f32 / 1000.0;
                        wake_ui();
                    }
                    Ok(ControlMessage::HostStats { capture_us, encode_us, bitrate_kbps, fps, transport }) => {
                        let mut st = shared.stats.lock();
                        st.capture_ms = capture_us as f32 / 1000.0;
                        st.encode_ms = encode_us as f32 / 1000.0;
                        st.bitrate_kbps = bitrate_kbps;
                        st.host_fps = fps;
                        st.transport = Some(transport);
                        wake_ui();
                    }
                    Ok(ControlMessage::ScreenChanged { width, height, active_codec, .. }) => {
                        let mut cs = shared.conn_state.lock();
                        if let ConnectionState::Connected {
                            ref mut screen_width,
                            ref mut screen_height,
                            active_codec: ref mut ac,
                            ..
                        } = *cs
                        {
                            *screen_width = width;
                            *screen_height = height;
                            *ac = active_codec;
                        }
                        wake_ui();
                    }
                    Ok(ControlMessage::ClipboardText { text }) => {
                        *last_clipboard.lock() = text.clone();
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            let _ = cb.set_text(text);
                        }
                    }
                    Ok(ControlMessage::ClipboardImage {
                        width,
                        height,
                        zstd_rgba,
                    }) => {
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
                                shared.set_toast(format!("已同步主机截图 ({width}×{height})"));
                                wake_ui();
                            }
                        }
                    }
                    Ok(ControlMessage::FileReceived { file_name, size_bytes, .. }) => {
                        let mb = size_bytes as f64 / (1024.0 * 1024.0);
                        shared.set_toast(format!(
                            "已发送到主机桌面: {file_name} ({mb:.2} MB)"
                        ));
                        wake_ui();
                    }
                    Ok(ControlMessage::CursorShape { shape }) => {
                        *shared.cursor_shape.lock() = shape;
                        wake_ui();
                    }
                    Ok(ControlMessage::DirListing {
                        path,
                        parent_path,
                        entries,
                        error,
                    }) => {
                        *shared.remote_dir.lock() = RemoteDirState {
                            path,
                            parent_path,
                            entries,
                            error,
                            loading: false,
                        };
                        wake_ui();
                    }
                    Ok(_) => {}
                    Err(e) => {
                        session_alive.store(false, Ordering::Relaxed);
                        uni_task.abort();
                        dg_task.abort();
                        ping_task.abort();
                        ctrl_send_task.abort();
                        file_upload_task.abort();
                        anyhow::bail!("与主机连接已断开: {e}");
                    }
                }
            }
        }
    }

    session_alive.store(false, Ordering::Relaxed);
    uni_task.abort();
    dg_task.abort();
    ping_task.abort();
    ctrl_send_task.abort();
    file_upload_task.abort();
    Ok(())
}

fn save_downloaded_file(file_name: &str, data: &[u8]) -> Result<PathBuf> {
    let base_name = std::path::Path::new(file_name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download.bin");
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = home.join("Downloads").join("PrismDesk");
    std::fs::create_dir_all(&dir)?;
    let mut dst = dir.join(base_name);
    if dst.exists() {
        let stem = dst
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("download");
        let ext = dst.extension().and_then(|s| s.to_str()).unwrap_or("");
        for i in 1..1000 {
            let candidate = if ext.is_empty() {
                dir.join(format!("{stem}_{i}"))
            } else {
                dir.join(format!("{stem}_{i}.{ext}"))
            };
            if !candidate.exists() {
                dst = candidate;
                break;
            }
        }
    }
    std::fs::write(&dst, data)?;
    Ok(dst)
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn fnv1a_bytes(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    // Sample every 16 bytes for ultra-fast <0.1ms hashing of multi-megabyte screenshots
    let step = if data.len() > 65536 { 16 } else { 1 };
    let mut i = 0;
    while i < data.len() {
        h ^= data[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += step;
    }
    h ^ (data.len() as u64)
}
