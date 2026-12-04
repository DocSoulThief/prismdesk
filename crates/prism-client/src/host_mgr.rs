//! Manages local `prism-host` and optional `prism-server` background processes
//! from the unified PrismDesk GUI, with persistent fixed ID/password and Tailscale detection.

use parking_lot::Mutex;
use prism_proto::format_peer_id;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostUiConfig {
    pub peer_id: u64,
    pub password: String,
    pub bind_port: u16,
    pub run_local_server: bool,
    pub server_addr: String,
    pub view_only: bool,
    pub test_pattern: bool,
    #[serde(default = "default_true")]
    pub auto_start_host: bool,
}

fn default_true() -> bool {
    true
}

impl Default for HostUiConfig {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        let peer_id = 100_000_000 + ((seed.wrapping_mul(2654435761)) % 899_999_999);
        Self {
            peer_id,
            password: format!("prism-{:04}", (seed % 9000) + 1000),
            bind_port: 19445,
            run_local_server: false,
            server_addr: String::new(),
            view_only: false,
            test_pattern: false,
            auto_start_host: true,
        }
    }
}

impl HostUiConfig {
    pub fn config_path() -> PathBuf {
        #[cfg(windows)]
        if let Ok(app) = std::env::var("APPDATA") {
            return PathBuf::from(app).join("PrismDesk").join("host_config.json");
        }
        if let Ok(home) = std::env::var("HOME") {
            #[cfg(target_os = "macos")]
            return PathBuf::from(home)
                .join("Library/Application Support/PrismDesk/host_config.json");
            #[cfg(not(target_os = "macos"))]
            return PathBuf::from(home).join(".config/prismdesk/host_config.json");
        }
        PathBuf::from("prismdesk_host_config.json")
    }

    /// Load persistent fixed ID & shared password from disk, or create and persist a new one once.
    pub fn load_or_create() -> Self {
        let path = Self::config_path();
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&text) {
                return cfg;
            }
        }
        let fresh = Self::default();
        fresh.save();
        fresh
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(&path, json);
        }
    }
}

pub struct HostServiceManager {
    host_child: Option<Child>,
    server_child: Option<Child>,
    #[cfg(target_os = "macos")]
    embedded_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(target_os = "macos")]
    embedded_thread: Option<std::thread::JoinHandle<()>>,
    pub running: bool,
    pub status_text: String,
    pub lan_ips: Vec<String>,
    pub tailscale_ip: Option<String>,
    pub ipv6_addr: Option<String>,
    pub logs: Arc<Mutex<Vec<String>>>,
}

impl HostServiceManager {
    pub fn new() -> Self {
        Self {
            host_child: None,
            server_child: None,
            #[cfg(target_os = "macos")]
            embedded_stop: None,
            #[cfg(target_os = "macos")]
            embedded_thread: None,
            running: false,
            status_text: "未启动".to_string(),
            lan_ips: detect_lan_ipv4s(),
            tailscale_ip: detect_tailscale_ipv4(),
            ipv6_addr: detect_global_ipv6(),
            logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn refresh_network_addrs(&mut self) {
        self.lan_ips = detect_lan_ipv4s();
        self.tailscale_ip = detect_tailscale_ipv4();
        self.ipv6_addr = detect_global_ipv6();
    }

    pub fn refresh_status(&mut self) {
        if let Some(ref mut child) = self.host_child {
            if let Ok(Some(code)) = child.try_wait() {
                self.running = false;
                self.status_text = format!("被控服务已退出 ({code})");
                self.host_child = None;
                self.stop_server();
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(ref th) = self.embedded_thread {
            if th.is_finished() {
                let _ = self.embedded_thread.take().map(|h| h.join());
                self.embedded_stop = None;
                self.running = false;
                self.status_text = "内置被控服务已退出".to_string();
            }
        }
    }

    pub fn start(&mut self, cfg: &HostUiConfig) {
        cfg.save();
        self.stop();
        self.refresh_network_addrs();
        self.logs.lock().clear();

        // On macOS, run the host directly IN-PROCESS inside the GUI `PrismDesk.app` process so
        // ScreenCaptureKit & CGEventPost share the exact active WindowServer + TCC permission token
        // and never leave orphaned child processes holding UDP 19445!
        #[cfg(target_os = "macos")]
        {
            let bind: std::net::SocketAddr = format!("[::]:{}", cfg.bind_port)
                .parse()
                .unwrap_or_else(|_| ([0, 0, 0, 0], cfg.bind_port).into());
            let server = cfg.server_addr.trim().parse().ok();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let logs_ref = self.logs.clone();
            let log_cb = Arc::new(move |line: String| {
                let mut g = logs_ref.lock();
                g.push(line);
                if g.len() > 80 {
                    let n = g.len() - 80;
                    g.drain(0..n);
                }
            });
            let handle = prism_host::spawn_embedded_host(
                prism_host::EmbeddedHostConfig {
                    bind,
                    peer_id: cfg.peer_id,
                    password: cfg.password.clone(),
                    server,
                    view_only: cfg.view_only,
                    test_pattern: cfg.test_pattern,
                },
                stop.clone(),
                log_cb,
            );
            self.embedded_stop = Some(stop);
            self.embedded_thread = Some(handle);
            self.running = true;
            self.status_text = format!(
                "运行中 (内置引擎) · ID {} · 端口 {}",
                format_peer_id(cfg.peer_id),
                cfg.bind_port
            );
            info!(peer_id = cfg.peer_id, "Started in-process macOS prism-host service");
            return;
        }

        let (host_exe, prepend_daemon_flag) = if cfg!(target_os = "macos") {
            match std::env::current_exe() {
                Ok(exe) => (exe, true),
                Err(_) => {
                    self.status_text = "未找到 PrismDesk 可执行文件".into();
                    return;
                }
            }
        } else {
            let Some(exe) = find_sibling_exe("prism-host") else {
                self.status_text = "未找到 prism-host 可执行文件".into();
                return;
            };
            (exe, false)
        };

        let effective_server = if cfg.run_local_server {
            if let Some(srv_exe) = find_sibling_exe("prism-server") {
                let mut cmd = Command::new(&srv_exe);
                cmd.args(["--bind", "0.0.0.0:19444"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                hide_console(&mut cmd);
                match cmd.spawn() {
                    Ok(mut child) => {
                        if let Some(out) = child.stdout.take() {
                            spawn_log_reader(out, self.logs.clone(), "[Server] ");
                        }
                        self.server_child = Some(child);
                        Some("127.0.0.1:19444".to_string())
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to start local prism-server");
                        self.push_log(format!("[Server] 启动失败: {e}"));
                        None
                    }
                }
            } else {
                self.push_log("[Server] 未找到 prism-server，跳过内置信令服".into());
                None
            }
        } else if !cfg.server_addr.trim().is_empty() {
            Some(cfg.server_addr.trim().to_string())
        } else {
            None
        };

        let mut cmd = Command::new(&host_exe);
        if prepend_daemon_flag {
            cmd.arg("--host-daemon");
        }
        cmd.args([
            "--bind",
            &format!("[::]:{}", cfg.bind_port),
            "--id",
            &cfg.peer_id.to_string(),
            "--password",
            &cfg.password,
        ]);
        if let Some(ref srv) = effective_server {
            cmd.args(["--server", srv]);
        }
        if cfg.view_only {
            cmd.arg("--view-only");
        }
        if cfg.test_pattern {
            cmd.arg("--test-pattern");
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        hide_console(&mut cmd);

        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(out) = child.stdout.take() {
                    spawn_log_reader(out, self.logs.clone(), "");
                }
                if let Some(err) = child.stderr.take() {
                    spawn_log_reader(err, self.logs.clone(), "[ERR] ");
                }
                self.host_child = Some(child);
                self.running = true;
                self.status_text = format!(
                    "运行中 · ID {} · 端口 {}",
                    format_peer_id(cfg.peer_id),
                    cfg.bind_port
                );
                info!(peer_id = cfg.peer_id, "Started background prism-host service");
            }
            Err(e) => {
                self.status_text = format!("启动失败: {e}");
                self.stop_server();
            }
        }
    }

    pub fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(stop) = self.embedded_stop.take() {
                stop.store(true, std::sync::atomic::Ordering::Release);
            }
            if let Some(th) = self.embedded_thread.take() {
                let _ = th.join();
            }
        }
        if let Some(mut c) = self.host_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.stop_server();
        self.running = false;
        self.status_text = "已停止".to_string();
    }

    fn stop_server(&mut self) {
        if let Some(mut c) = self.server_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn push_log(&self, line: String) {
        let mut logs = self.logs.lock();
        logs.push(line);
        if logs.len() > 80 {
            let drop_n = logs.len() - 80;
            logs.drain(0..drop_n);
        }
    }

    #[cfg(windows)]
    pub fn open_windows_firewall(&self) {
        let script = "New-NetFirewallRule -DisplayName 'PrismDesk UDP' -Direction Inbound -Protocol UDP -LocalPort 19444-19445 -Profile Any -Action Allow -ErrorAction SilentlyContinue; New-NetFirewallRule -DisplayName 'PrismDesk ICMP' -Direction Inbound -Protocol ICMPv4 -IcmpType 8 -Profile Any -Action Allow -ErrorAction SilentlyContinue";
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile -Command \"{script}\"'"
                ),
            ])
            .spawn();
        self.push_log("[防火墙] 已弹出管理员授权窗口以放行 UDP 19444-19445".into());
    }

    #[cfg(windows)]
    pub fn install_windows_service(&self, cfg: &HostUiConfig) {
        cfg.save();
        if let Some(host_exe) = find_sibling_exe("prism-host") {
            let mut arg_str = format!(
                "--install-service --id {} --password {}",
                cfg.peer_id, cfg.password
            );
            if !cfg.run_local_server && !cfg.server_addr.trim().is_empty() {
                arg_str.push_str(&format!(" --server {}", cfg.server_addr.trim()));
            }
            let _ = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "Start-Process '{}' -Verb RunAs -ArgumentList '{}'",
                        host_exe.display(),
                        arg_str
                    ),
                ])
                .spawn();
            self.push_log("[服务] 已请求管理员权限注册开机高权限服务（支持 UAC 与锁屏控制）".into());
        }
    }
}

impl Drop for HostServiceManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_log_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    logs: Arc<Mutex<Vec<String>>>,
    prefix: &'static str,
) {
    std::thread::spawn(move || {
        let br = BufReader::new(reader);
        for line in br.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut guard = logs.lock();
            guard.push(format!("{prefix}{trimmed}"));
            if guard.len() > 80 {
                let drop_n = guard.len() - 80;
                guard.drain(0..drop_n);
            }
        }
    });
}

fn find_sibling_exe(base: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    };

    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let direct = dir.join(&exe_name);
            if direct.is_file() {
                return Some(direct);
            }
        }
    }
    let rel = PathBuf::from("target/release").join(&exe_name);
    if rel.is_file() {
        return Some(rel);
    }
    let dbg = PathBuf::from("target/debug").join(&exe_name);
    if dbg.is_file() {
        return Some(dbg);
    }
    None
}

fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Detect Tailscale CGNAT IP (`100.64.0.0/10`) by probing Tailscale's MagicDNS endpoint `100.100.100.100:53`.
fn detect_tailscale_ipv4() -> Option<String> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("100.100.100.100:53").ok()?;
    if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
        let oct = v4.ip().octets();
        // RFC 6598 CGNAT range used by Tailscale: 100.64.0.0/10 (second octet 64..=127)
        if oct[0] == 100 && (64..=127).contains(&oct[1]) {
            return Some(v4.ip().to_string());
        }
    }
    None
}

fn detect_lan_ipv4s() -> Vec<String> {
    let mut out = Vec::new();
    for target in ["10.255.255.1:80", "192.168.1.1:80", "172.16.0.1:80"] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    let ip = *v4.ip();
                    let oct = ip.octets();
                    let is_fake_tun = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19);
                    let is_tailscale = oct[0] == 100 && (64..=127).contains(&oct[1]);
                    if !ip.is_loopback() && !ip.is_unspecified() && !is_fake_tun && !is_tailscale {
                        let s = ip.to_string();
                        if !out.contains(&s) {
                            out.push(s);
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        out.push("127.0.0.1".to_string());
    }
    out
}

fn detect_global_ipv6() -> Option<String> {
    let sock = std::net::UdpSocket::bind("[::]:0").ok()?;
    if sock.connect("[2400:3200::1]:53").is_ok()
        || sock.connect("[2001:4860:4860::8888]:53").is_ok()
    {
        if let Ok(std::net::SocketAddr::V6(v6)) = sock.local_addr() {
            let ip = *v6.ip();
            let seg0 = ip.segments()[0];
            if (0x2000..=0x3fff).contains(&seg0) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

/// Returns `(screen_recording_granted, accessibility_granted)` on macOS.
/// Always `(true, true)` on non-macOS platforms.
pub fn macos_permission_status() -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        unsafe { (CGPreflightScreenCaptureAccess(), AXIsProcessTrusted()) }
    }
    #[cfg(not(target_os = "macos"))]
    {
        (true, true)
    }
}

/// Trigger native macOS Screen Recording permission prompt and open System Settings pane.
pub fn request_macos_screen_permission() {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGRequestScreenCaptureAccess() -> bool;
        }
        unsafe {
            let _ = CGRequestScreenCaptureAccess();
        }
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
            .spawn();
    }
}

/// Open macOS System Settings -> Privacy & Security -> Accessibility so user can allow remote mouse/keyboard control.
pub fn open_macos_accessibility_settings() {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn();
    }
}
