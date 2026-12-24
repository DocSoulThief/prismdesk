use crate::audio::AudioPlayer;
use crate::decoder::{DecodedFrame, VideoDecoderEngine};
use crate::response::{ResponseTimes, ResponseTracker, INPUT_PROBE};
use anyhow::Result;
use parking_lot::Mutex;
use prism_net::{
    connect_client, read_control, read_video_stream_frame, recv_uni_stream, send_file_bytes,
    write_control, ConnectTarget, UniStreamItem,
};
use prism_proto::{
    hash_password, AuthRequest, ControlMessage, CursorShapeKind, DisplayModes, EncodedFrame,
    FrameReassembler, InputEvent, MonitorInfo, ReassembleResult, RemoteFileEntry, StreamConfig,
    TransportMode, VideoCodec,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

#[derive(Debug, Clone)]
pub enum DisplayControl {
    Legacy,
    Loading,
    Ready(Arc<DisplayModes>),
}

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
        display: DisplayControl,
        audio_available: bool,
    },
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct TelemetryStats {
    pub rtt_ms: f32,
    pub host_fps: f32,
    pub decode_fps: f32,
    pub present_fps: f32,
    pub refresh_supported: bool,
    pub max_fps: u16,
    pub limit_fps: u16,
    pub limit_kbps: u32,
    rate_since: Option<Instant>,
    decoded: u32,
    presented: u32,
    pub bitrate_kbps: u32,
    pub capture_ms: Option<f32>,
    pub encode_ms: Option<f32>,
    pub first_decode_ms: Option<f32>,
    pub first_present_ms: Option<f32>,
    connecting_since: Option<Instant>,
    pub input_response: Option<ResponseTimes>,
    pub decode_to_present_ms: Option<f32>,
    pub frame_width: u32,
    pub frame_height: u32,
    pub pixel_format: &'static str,
    pub color_range: &'static str,
    pub upload_ms: Option<f32>,
    pub transport: Option<TransportMode>,
}

impl TelemetryStats {
    // Count video submissions, not HUD repaints. Sample on the UI clock so
    // both counters also reach zero while a desktop sends no new frames.
    pub fn sample_rates(&mut self, now: Instant) -> bool {
        let start = self.rate_since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(*start);
        if elapsed < Duration::from_secs(1) {
            return false;
        }
        self.decode_fps = self.decoded as f32 / elapsed.as_secs_f32();
        self.present_fps = self.presented as f32 / elapsed.as_secs_f32();
        self.decoded = 0;
        self.presented = 0;
        *start = now;
        true
    }

    pub fn presented(&mut self, decoded_at: Instant) {
        self.presented += 1;
        if let Some(start) = self.connecting_since.take() {
            self.first_present_ms = Some(start.elapsed().as_secs_f32() * 1000.0);
        }
        self.decode_to_present_ms = Some(decoded_at.elapsed().as_secs_f32() * 1000.0);
    }
}

pub struct ReadyFrame {
    pub frame: DecodedFrame,
    pub decoded_at: Instant,
    pub host_us: u64,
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
    input_tracker: Mutex<ResponseTracker>,
    pub latest_frame: Mutex<Option<ReadyFrame>>,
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
            input_tracker: Mutex::new(ResponseTracker::default()),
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
            let sent_at = Instant::now();
            if tx.send(ControlMessage::Input(ev)).is_ok() {
                if let Some(marker) = self.input_tracker.lock().begin(ev, sent_at) {
                    let _ = tx.send(ControlMessage::Ping { client_ts_us: marker });
                }
            }
        }
    }

    pub fn presented(&self, decoded_at: Instant, host_us: u64) {
        let sample = self.input_tracker.lock().presented(host_us, Instant::now());
        let mut stats = self.stats.lock();
        stats.presented(decoded_at);
        if sample.is_some() {
            stats.input_response = sample;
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
    pub adaptive_fps: bool,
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
    let connecting_since = Instant::now();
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
        let reason = auth_resp.reason.as_deref().unwrap_or("身份认证失败");
        // Older hosts report this state only as a raw ScreenCaptureKit diagnostic.
        if reason.contains("ScreenCaptureKit failed (preflight=1 wait=0 displays=0 err=none)") {
            anyhow::bail!("Mac 暂无可采集的屏幕，请确认屏幕已唤醒且 Mac 已解锁后重试");
        }
        anyhow::bail!("{reason}");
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

    let refresh_supported = prism_net::supports_adaptive_refresh(&conn);
    if refresh_supported {
        write_control(
            &mut ctrl_send,
            &ControlMessage::SetStreamPolicy {
                config: params.preferred_config,
                adaptive: params.adaptive_fps,
            },
        )
        .await?;
    }
    *shared.latest_frame.lock() = None;
    *shared.input_tracker.lock() = ResponseTracker::default();
    *shared.stats.lock() = TelemetryStats {
        connecting_since: Some(connecting_since),
        transport: Some(transport),
        refresh_supported,
        max_fps: params.preferred_config.target_fps,
        limit_fps: params.preferred_config.target_fps,
        rate_since: Some(Instant::now()),
        ..TelemetryStats::default()
    };

    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
    *shared.ctrl_tx.lock() = Some(ctrl_tx.clone());
    let initial_codec = auth_resp.active_codec;
    let initial_width = auth_resp.screen_width;
    let initial_height = auth_resp.screen_height;

    *shared.conn_state.lock() = ConnectionState::Connected {
        host_name: auth_resp.host_name,
        transport,
        screen_width: auth_resp.screen_width,
        screen_height: auth_resp.screen_height,
        active_codec: auth_resp.active_codec,
        available_codecs: auth_resp.available_codecs,
        monitors: auth_resp.monitors,
        display: if prism_net::supports_display_modes(&conn) {
            DisplayControl::Loading
        } else {
            DisplayControl::Legacy
        },
        audio_available: auth_resp.audio_available,
    };
    wake_ui();

    // Control outbound channel
    let ctrl_send_task = tokio::spawn(async move {
        // recv_many returns as soon as one message is ready. Collapse only
        // already queued hover positions, preserving drag samples and clicks.
        let mut batch = Vec::with_capacity(64);
        let mut held = 0u8;
        while ctrl_rx.recv_many(&mut batch, 64).await != 0 {
            for (index, msg) in batch.iter().enumerate() {
                if skip_hover(msg, batch.get(index + 1), &mut held) {
                    continue;
                }
                if write_control(&mut ctrl_send, msg).await.is_err() {
                    return;
                }
            }
            batch.clear();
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

    // Decode on a dedicated thread and publish the newest completed frame.
    // Keep just one waiting compressed frame. Never drop a reference frame,
    // and never block a Tokio worker needed by control and input.
    let (enc_tx, mut enc_rx) = mpsc::channel::<EncodedFrame>(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let shared_dec = shared.clone();
    let wake_dec = wake_ui.clone();
    let decoder_alive = session_alive.clone();
    let decoder_thread = std::thread::spawn(move || {
        let sh_cb = shared_dec.clone();
        let wk_cb = wake_dec.clone();
        let first_input_at = Arc::new(OnceLock::<Instant>::new());
        let first_input_for_callback = first_input_at.clone();
        let first_frame = OnceLock::new();

        let on_frame: crate::decoder::FrameCallback = Arc::new(move |frame, host_us| {
            if !decoder_alive.load(Ordering::Relaxed) {
                return;
            }
            let decoded_at = Instant::now();
            let (fw, fh, pix_fmt, col_range) = match &frame {
                DecodedFrame::Yuv444 { width, height, .. } => {
                    (*width, *height, "YUV444 (4:4:4)", "BT.709 Full (0–255)")
                }
                DecodedFrame::Rgba8 { width, height, .. } => {
                    (*width, *height, "RGBA8 无损", "sRGB Full (0–255)")
                }
                DecodedFrame::Bgra8 { width, height, .. } => {
                    (*width, *height, "BGRA8 原生", "sRGB Full (0–255)")
                }
                #[cfg(target_os = "macos")]
                DecodedFrame::MetalSurface(pb) => {
                    (pb.width, pb.height, "BGRA8 零拷贝 (IOSurface)", "sRGB Full (0–255)")
                }
            };
            {
                let mut st = sh_cb.stats.lock();
                st.decoded += 1;
                st.frame_width = fw;
                st.frame_height = fh;
                st.pixel_format = pix_fmt;
                st.color_range = col_range;
            }
            publish_ready_frame(&sh_cb.latest_frame, ReadyFrame { frame, decoded_at, host_us });

            first_frame.get_or_init(|| {
                if let Some(started_at) = first_input_for_callback.get() {
                    let ms = decoded_at.duration_since(*started_at).as_secs_f32() * 1000.0;
                    sh_cb.stats.lock().first_decode_ms = Some(ms);
                    info!(first_decode_ms = ms, "Decoded the first video frame");
                }
            });
            wk_cb();
        });

        let mut decoder = VideoDecoderEngine::new(on_frame);
        decoder.prewarm(initial_codec, initial_width, initial_height);
        while let Some(encoded) = enc_rx.blocking_recv() {
            first_input_at.get_or_init(Instant::now);
            if let Err(e) = decoder.decode(&encoded) {
                error!(error = %e, "Video decode error");
                shared_dec.send_control(ControlMessage::RequestKeyFrame);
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
    let mut shutdown_uni = shutdown_rx.clone();
    let uni_task = tokio::spawn(async move {
        loop {
            let uni = tokio::select! {
                _ = shutdown_uni.changed() => break,
                res = conn_uni.accept_uni() => match res {
                    Ok(u) => u,
                    Err(_) => break,
                },
            };
            let tx = enc_tx_uni.clone();
            let ap = audio_uni.clone();
            let mf = muted_flag.clone();
            let sh = shared_uni.clone();
            let wk = wake_uni.clone();
            let mut sd = shutdown_uni.clone();
            tokio::spawn(async move {
                let t0 = Instant::now();
                let item = tokio::select! {
                    _ = sd.changed() => return,
                    res = recv_uni_stream(uni) => match res {
                        Ok(item) => item,
                        Err(_) => return,
                    },
                };
                match item {
                    UniStreamItem::VideoStream(mut vstream) => {
                        // Strictly sequential ordered frame delivery with async backpressure
                        loop {
                            let frame = tokio::select! {
                                _ = sd.changed() => break,
                                res = read_video_stream_frame(&mut vstream) => match res {
                                    Ok(f) => f,
                                    Err(_) => break,
                                },
                            };
                            if !send_video_frame_async(&tx, frame, &mut sd).await {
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
            });
        }
    });

    // Task 2: Receive low-latency QUIC video datagrams (LAN / P2P)
    let conn_dg = conn.clone();
    let enc_tx_dg = enc_tx.clone();
    let ctrl_tx_dg = ctrl_tx.clone();
    drop(enc_tx);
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
                    Ok(ControlMessage::RefreshStatus { max_fps, limit_fps, limit_kbps, .. }) if refresh_supported => {
                        let mut stats = shared.stats.lock();
                        stats.max_fps = max_fps;
                        stats.limit_fps = limit_fps;
                        stats.limit_kbps = limit_kbps;
                        drop(stats);
                        wake_ui();
                    }
                    Ok(ControlMessage::Pong { client_ts_us, host_ts_us })
                        if client_ts_us & INPUT_PROBE != 0 => {
                        let sample = shared.input_tracker.lock().ack(client_ts_us, host_ts_us, Instant::now());
                        if sample.is_some() {
                            shared.stats.lock().input_response = sample;
                            wake_ui();
                        }
                    }
                    Ok(ControlMessage::Pong { client_ts_us, .. }) => {
                        let rtt_us = now_us().saturating_sub(client_ts_us);
                        shared.stats.lock().rtt_ms = rtt_us as f32 / 1000.0;
                        wake_ui();
                    }
                    Ok(ControlMessage::HostStats { capture_us, encode_us, bitrate_kbps, fps, transport }) => {
                        let mut st = shared.stats.lock();
                        st.capture_ms = (capture_us != 0).then_some(capture_us as f32 / 1000.0);
                        st.encode_ms = (encode_us != 0).then_some(encode_us as f32 / 1000.0);
                        st.bitrate_kbps = bitrate_kbps;
                        st.host_fps = fps;
                        st.transport = Some(transport);
                        wake_ui();
                    }
                    Ok(ControlMessage::DisplayModes(options)) => {
                        if let ConnectionState::Connected { display, .. } = &mut *shared.conn_state.lock() {
                            *display = DisplayControl::Ready(Arc::new(options));
                        }
                        wake_ui();
                    }
                    Ok(ControlMessage::DisplayModeResult { monitor_index, result }) => {
                        match result {
                            Ok(mode) => {
                                if let ConnectionState::Connected {
                                    display: DisplayControl::Ready(options), ..
                                } = &mut *shared.conn_state.lock()
                                {
                                    if options.monitor_index == monitor_index {
                                        Arc::make_mut(options).current = Some(mode);
                                    }
                                }
                                shared.set_toast(format!(
                                    "主机显示模式为 {}×{} · {} Hz",
                                    mode.width, mode.height, mode.refresh_hz
                                ));
                            }
                            Err(message) => shared.set_toast(message),
                        }
                        wake_ui();
                    }
                    Ok(ControlMessage::ScreenChanged { width, height, active_codec, .. }) => {
                        // Video and control are independent streams. The only new
                        // keyframe on an idle desktop may already be ready to render.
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
                        let _ = shutdown_tx.send(true);
                        uni_task.abort();
                        dg_task.abort();
                        ping_task.abort();
                        ctrl_send_task.abort();
                        file_upload_task.abort();
                        drop(decoder_thread);
                        anyhow::bail!("与主机连接已断开: {e}");
                    }
                }
            }
        }
    }

    session_alive.store(false, Ordering::Relaxed);
    let _ = shutdown_tx.send(true);
    uni_task.abort();
    dg_task.abort();
    ping_task.abort();
    ctrl_send_task.abort();
    file_upload_task.abort();
    drop(decoder_thread);
    Ok(())
}

/// Publish a newly decoded frame into `slot`.
/// When two lossless `Rgba8` delta frames coalesce before render on the same resolution,
/// accumulate their dirty rectangles so no partial update is lost; fall back to full-frame
/// upload (`dirty_rects = None`) if dimensions change, either frame is full, or rect count exceeds 64.
fn publish_ready_frame(slot: &Mutex<Option<ReadyFrame>>, mut next: ReadyFrame) {
    let mut guard = slot.lock();
    if let Some(prev) = guard.take() {
        if let (
            DecodedFrame::Rgba8 {
                width: pw,
                height: ph,
                dirty_rects: prev_rects,
                ..
            },
            DecodedFrame::Rgba8 {
                width: nw,
                height: nh,
                dirty_rects: ref mut next_rects,
                ..
            },
        ) = (prev.frame, &mut next.frame)
        {
            if pw == *nw && ph == *nh {
                match (prev_rects, next_rects.take()) {
                    (Some(mut acc), Some(cur)) => {
                        for r in cur {
                            if !acc.contains(&r) {
                                acc.push(r);
                            }
                        }
                        if acc.len() <= 64 {
                            *next_rects = Some(acc);
                        } else {
                            *next_rects = None;
                        }
                    }
                    // Either frame requires a full upload -> keep full-frame upload
                    _ => {
                        *next_rects = None;
                    }
                }
            } else {
                // Resolution changed -> force full-frame upload
                *next_rects = None;
            }
        }
    }
    *guard = Some(next);
}

/// Async backpressure send into the bounded decoder queue; returns `false` on shutdown or closed receiver.
async fn send_video_frame_async(
    tx: &mpsc::Sender<EncodedFrame>,
    frame: EncodedFrame,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        _ = shutdown.changed() => false,
        res = tx.send(frame) => res.is_ok(),
    }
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

fn skip_hover(msg: &ControlMessage, next: Option<&ControlMessage>, held: &mut u8) -> bool {
    match msg {
        ControlMessage::Input(InputEvent::MouseButton { button, pressed }) => {
            let mask = 1 << *button as u8;
            if *pressed {
                *held |= mask;
            } else {
                *held &= !mask;
            }
        }
        ControlMessage::Input(InputEvent::ReleaseAll) => *held = 0,
        ControlMessage::Input(InputEvent::MouseMoveAbs { .. }) if *held == 0 => {
            return matches!(
                next,
                Some(ControlMessage::Input(InputEvent::MouseMoveAbs { .. }))
            );
        }
        _ => {}
    }
    false
}

#[test]
fn fps_counts_only_new_video_and_expires_during_idle() {
    let start = Instant::now();
    let mut stats = TelemetryStats::default();
    assert!(!stats.sample_rates(start));
    stats.decoded = 90;
    for _ in 0..60 {
        stats.presented(start);
    }
    assert!(stats.sample_rates(start + Duration::from_secs(1)));
    assert_eq!((stats.decode_fps, stats.present_fps), (90.0, 60.0));
    assert!(stats.sample_rates(start + Duration::from_secs(2)));
    assert_eq!((stats.decode_fps, stats.present_fps), (0.0, 0.0));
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

#[cfg(test)]
mod tests {
    use super::*;
    use prism_proto::{ColorSpace, VideoCodec};

    #[test]
    fn sampled_input_precedes_marker_and_waits_for_a_new_submission() {
        let shared = SharedSessionState::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        *shared.ctrl_tx.lock() = Some(tx);
        let wheel = InputEvent::MouseWheel { dx: 0., dy: 2. };
        shared.send_input(wheel);
        assert!(matches!(rx.try_recv(), Ok(ControlMessage::Input(ev)) if ev == wheel));
        let ControlMessage::Ping { client_ts_us } = rx.try_recv().unwrap() else {
            panic!("missing timing marker");
        };
        assert_ne!(client_ts_us & INPUT_PROBE, 0);
        shared.stats.lock().connecting_since = Some(Instant::now());
        shared.input_tracker.lock().ack(client_ts_us, 90, Instant::now());
        shared.presented(Instant::now(), 80);
        assert!(shared.stats.lock().input_response.is_none());
        let first = shared.stats.lock().first_present_ms.unwrap();
        shared.presented(Instant::now(), 100);
        let stats = shared.stats.lock();
        assert_eq!(stats.input_response.unwrap().count, 1);
        assert_eq!(stats.first_present_ms, Some(first));
        assert_eq!(stats.rtt_ms, 0.);
    }

    #[test]
    fn queued_hover_moves_coalesce_without_crossing_clicks_or_dragging() {
        let position = ControlMessage::Input(InputEvent::MouseMoveAbs { x: 0.3, y: 0.4 });
        let button = |pressed| ControlMessage::Input(InputEvent::MouseButton {
            button: prism_proto::MouseButton::Left,
            pressed,
        });
        let mut held = 0;
        assert!(skip_hover(&position, Some(&position), &mut held));
        assert!(!skip_hover(&position, Some(&button(true)), &mut held));
        assert!(!skip_hover(&button(true), Some(&position), &mut held));
        assert!(!skip_hover(&position, Some(&position), &mut held));
        assert!(!skip_hover(&button(false), Some(&position), &mut held));
        assert!(skip_hover(&position, Some(&position), &mut held));
        assert!(!skip_hover(&position, None, &mut held));
    }

    fn dummy_frame(seq: u32, width: u32, height: u32) -> EncodedFrame {
        EncodedFrame {
            frame_id: seq,
            timestamp_us: seq as u64 * 16_666,
            codec: VideoCodec::HevcHardware,
            color_space: ColorSpace::Yuv444FullBt709,
            width,
            height,
            is_keyframe: seq == 0,
            data: vec![0u8; 64],
        }
    }

    #[test]
    fn full_video_queue_does_not_block_control_messages() {
        // Strictest possible test: single-worker Tokio runtime (blocking send would deadlock control!)
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build single-worker tokio runtime");

        rt.block_on(async {
            let (enc_tx, mut enc_rx) = mpsc::channel::<EncodedFrame>(2);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

            // Fill bounded queue to capacity (2)
            assert!(send_video_frame_async(&enc_tx, dummy_frame(0, 1920, 1080), &mut shutdown_rx.clone()).await);
            assert!(send_video_frame_async(&enc_tx, dummy_frame(1, 1920, 1080), &mut shutdown_rx.clone()).await);

            // Spawn a video task that attempts to push frame #2 into the full queue (must yield, not block)
            let tx_vid = enc_tx.clone();
            let mut sd_vid = shutdown_rx.clone();
            let video_task = tokio::spawn(async move {
                send_video_frame_async(&tx_vid, dummy_frame(2, 1920, 1080), &mut sd_vid).await
            });

            // Yield once so video_task parks on async backpressure
            tokio::task::yield_now().await;

            // Control channel must remain completely responsive while video queue is full
            let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlMessage>();
            let t0 = Instant::now();
            for i in 0..20u64 {
                ctrl_tx
                    .send(ControlMessage::Ping { client_ts_us: i })
                    .expect("send control ping");
            }
            let mut received = 0usize;
            while received < 20 {
                let msg = tokio::time::timeout(Duration::from_millis(100), ctrl_rx.recv())
                    .await
                    .expect("control recv must not time out under video backpressure");
                assert!(matches!(msg, Some(ControlMessage::Ping { .. })));
                received += 1;
            }
            assert!(
                t0.elapsed() < Duration::from_millis(100),
                "control messages stalled under full video queue: {:?}",
                t0.elapsed()
            );

            // Cleanly unblock by consuming one frame, then verifying ordered delivery
            let f0 = enc_rx.recv().await.expect("frame 0");
            assert_eq!(f0.frame_id, 0);
            assert!(video_task.await.expect("video_task join"));
            let f1 = enc_rx.recv().await.expect("frame 1");
            let f2 = enc_rx.recv().await.expect("frame 2");
            assert_eq!((f1.frame_id, f2.frame_id), (1, 2));
            let _ = shutdown_tx.send(true);
        });
    }

    #[test]
    fn disconnect_while_queue_full_exits_sender_and_decoder_thread_cleanly() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let (enc_tx, mut enc_rx) = mpsc::channel::<EncodedFrame>(2);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

            // Dedicated OS decoder thread pauses briefly before draining, simulating a slow decode
            let (pause_tx, pause_rx) = std::sync::mpsc::channel::<()>();
            let decoder_handle = std::thread::spawn(move || {
                let _ = pause_rx.recv_timeout(Duration::from_millis(200));
                let mut count = 0usize;
                while let Some(_f) = enc_rx.blocking_recv() {
                    count += 1;
                }
                count
            });

            // Fill queue to capacity and park a 3rd send on async backpressure
            assert!(send_video_frame_async(&enc_tx, dummy_frame(0, 2560, 1440), &mut shutdown_rx.clone()).await);
            assert!(send_video_frame_async(&enc_tx, dummy_frame(1, 2560, 1440), &mut shutdown_rx.clone()).await);
            let tx_vid = enc_tx.clone();
            let mut sd_vid = shutdown_rx.clone();
            drop(enc_tx);

            let video_task = tokio::spawn(async move {
                send_video_frame_async(&tx_vid, dummy_frame(2, 2560, 1440), &mut sd_vid).await
            });
            tokio::task::yield_now().await;

            // Trigger disconnect while queue is full
            let _ = shutdown_tx.send(true);
            let sent = tokio::time::timeout(Duration::from_millis(100), video_task)
                .await
                .expect("video task must exit promptly on disconnect")
                .expect("join");
            assert!(!sent, "blocked send should be cancelled by disconnect");

            // Release decoder thread and confirm it exits cleanly after draining buffered frames
            let _ = pause_tx.send(());
            let decoded = decoder_handle.join().expect("decoder thread must exit cleanly");
            assert_eq!(decoded, 2);
        });
    }

    #[test]
    fn reconnect_and_monitor_switch_preserve_sequential_delivery() {
        let shared = SharedSessionState::new();
        *shared.conn_state.lock() = ConnectionState::Connected {
            host_name: "TestHost".into(),
            transport: TransportMode::DirectLan,
            screen_width: 2560,
            screen_height: 1664,
            active_codec: VideoCodec::HevcHardware,
            available_codecs: vec![VideoCodec::HevcHardware],
            monitors: vec![],
            display: DisplayControl::Legacy,
            audio_available: false,
        };

        // Simulate disconnect + reconnect state reset
        shared.disconnect();
        assert!(matches!(*shared.conn_state.lock(), ConnectionState::Disconnected));

        *shared.conn_state.lock() = ConnectionState::Connected {
            host_name: "TestHost".into(),
            transport: TransportMode::DirectLan,
            screen_width: 2560,
            screen_height: 1664,
            active_codec: VideoCodec::HevcHardware,
            available_codecs: vec![VideoCodec::HevcHardware],
            monitors: vec![],
            display: DisplayControl::Legacy,
            audio_available: false,
        };

        // Simulate monitor switch (ScreenChanged) + new VideoStream feeding the same decoder thread
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let (enc_tx, mut enc_rx) = mpsc::channel::<EncodedFrame>(2);
            let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

            let consumer = std::thread::spawn(move || {
                let mut dims = Vec::new();
                while let Some(f) = enc_rx.blocking_recv() {
                    dims.push((f.frame_id, f.width, f.height));
                }
                dims
            });

            // Stream 1: primary monitor 2560x1664
            let mut sd1 = shutdown_rx.clone();
            assert!(send_video_frame_async(&enc_tx, dummy_frame(0, 2560, 1664), &mut sd1).await);
            assert!(send_video_frame_async(&enc_tx, dummy_frame(1, 2560, 1664), &mut sd1).await);

            // ControlMessage::ScreenChanged updates connected monitor dimensions
            if let ConnectionState::Connected {
                ref mut screen_width,
                ref mut screen_height,
                ..
            } = *shared.conn_state.lock()
            {
                *screen_width = 1920;
                *screen_height = 1080;
            }

            // Stream 2: secondary monitor 1920x1080
            let mut sd2 = shutdown_rx.clone();
            assert!(send_video_frame_async(&enc_tx, dummy_frame(2, 1920, 1080), &mut sd2).await);
            drop(enc_tx);

            let dims = consumer.join().expect("consumer join");
            assert_eq!(dims, vec![(0, 2560, 1664), (1, 2560, 1664), (2, 1920, 1080)]);
            if let ConnectionState::Connected {
                screen_width,
                screen_height,
                ..
            } = *shared.conn_state.lock()
            {
                assert_eq!((screen_width, screen_height), (1920, 1080));
            } else {
                panic!("expected Connected state after monitor switch");
            }
        });
    }

    #[test]
    fn coalesced_lossless_frames_accumulate_dirty_rects_and_recover_on_resize() {
        use prism_proto::DirtyRect;

        let slot: Mutex<Option<ReadyFrame>> = Mutex::new(None);
        let r1 = DirtyRect { x: 0, y: 0, width: 64, height: 64 };
        let r2 = DirtyRect { x: 128, y: 64, width: 64, height: 64 };

        // Frame 1 delta
        publish_ready_frame(
            &slot,
            ReadyFrame {
                frame: DecodedFrame::Rgba8 {
                    width: 256,
                    height: 256,
                    rgba: vec![1u8; 256 * 256 * 4],
                    dirty_rects: Some(vec![r1]),
                },
                decoded_at: Instant::now(),
                host_us: 0,
            },
        );
        // Frame 2 delta arrives before renderer consumes Frame 1 -> dirty rects must accumulate!
        publish_ready_frame(
            &slot,
            ReadyFrame {
                frame: DecodedFrame::Rgba8 {
                    width: 256,
                    height: 256,
                    rgba: vec![2u8; 256 * 256 * 4],
                    dirty_rects: Some(vec![r2]),
                },
                decoded_at: Instant::now(),
                host_us: 0,
            },
        );
        if let Some(ReadyFrame {
            frame: DecodedFrame::Rgba8 { dirty_rects, .. },
            ..
        }) = slot.lock().as_ref()
        {
            let rects = dirty_rects.as_ref().expect("accumulated dirty rects");
            assert_eq!(rects.len(), 2);
            assert!(rects.contains(&r1));
            assert!(rects.contains(&r2));
        } else {
            panic!("expected Rgba8 frame");
        }

        // Frame 3 switches resolution (monitor switch) -> must fall back to full-frame upload (None)
        publish_ready_frame(
            &slot,
            ReadyFrame {
                frame: DecodedFrame::Rgba8 {
                    width: 320,
                    height: 240,
                    rgba: vec![3u8; 320 * 240 * 4],
                    dirty_rects: Some(vec![r1]),
                },
                decoded_at: Instant::now(),
                host_us: 0,
            },
        );
        if let Some(ReadyFrame {
            frame: DecodedFrame::Rgba8 { dirty_rects, .. },
            ..
        }) = slot.lock().as_ref()
        {
            assert!(dirty_rects.is_none(), "resolution change must trigger full-frame upload");
        } else {
            panic!("expected Rgba8 frame");
        };
    }
}
