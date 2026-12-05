//! Multi-monitor enumeration, adaptive resolution switching, privacy screen curtain,
//! and elevated Windows startup service helper.

use anyhow::Result;
use prism_proto::MonitorInfo;

/// Enumerate active desktop monitors (including virtual displays such as IddCx / GameViewer).
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    {
        win_impl::enumerate_monitors()
    }
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGGetActiveDisplayList(
                max_displays: u32,
                active_displays: *mut u32,
                display_count: *mut u32,
            ) -> i32;
            fn CGMainDisplayID() -> u32;
            fn CGDisplayPixelsWide(display: u32) -> usize;
            fn CGDisplayPixelsHigh(display: u32) -> usize;
        }
        let mut ids = [0u32; 8];
        let mut count = 0u32;
        let main_id = unsafe { CGMainDisplayID() };
        let rc = unsafe { CGGetActiveDisplayList(8, ids.as_mut_ptr(), &mut count) };
        if rc == 0 && count > 0 {
            let mut out = Vec::with_capacity(count as usize);
            for (idx, &d) in ids[..count as usize].iter().enumerate() {
                let w = unsafe { CGDisplayPixelsWide(d) }.max(640) as u32;
                let h = unsafe { CGDisplayPixelsHigh(d) }.max(480) as u32;
                let primary = d == main_id;
                out.push(MonitorInfo {
                    index: idx as u32,
                    name: if primary {
                        format!("Mac 主屏 ({w}×{h})")
                    } else {
                        format!("Mac 显示器 {} ({w}×{h})", idx + 1)
                    },
                    width: w,
                    height: h,
                    is_primary: primary,
                });
            }
            return out;
        }
        let (w, h) = unsafe {
            (
                CGDisplayPixelsWide(main_id).max(640) as u32,
                CGDisplayPixelsHigh(main_id).max(480) as u32,
            )
        };
        vec![MonitorInfo {
            index: 0,
            name: format!("Mac 显示器 ({w}×{h})"),
            width: w,
            height: h,
            is_primary: true,
        }]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        vec![MonitorInfo {
            index: 0,
            name: "Virtual Monitor 1".into(),
            width: 1920,
            height: 1080,
            is_primary: true,
        }]
    }
}

/// Manages temporary adaptive resolution changes and physical monitor privacy curtain,
/// automatically restoring the host's original display state when dropped!
pub struct DisplaySessionGuard {
    #[cfg(windows)]
    changed_device: Option<Vec<u16>>,
    privacy_active: bool,
}

impl DisplaySessionGuard {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            changed_device: None,
            privacy_active: false,
        }
    }

    pub fn set_display_mode(
        &mut self,
        monitor_index: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<()> {
        #[cfg(windows)]
        {
            if width == 0 || height == 0 {
                self.restore_display_mode();
                return Ok(());
            }
            let dev = win_impl::set_display_mode(monitor_index, width, height, refresh_hz)?;
            self.changed_device = Some(dev);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (monitor_index, width, height, refresh_hz);
            Ok(())
        }
    }

    pub fn restore_display_mode(&mut self) {
        #[cfg(windows)]
        {
            if let Some(dev) = self.changed_device.take() {
                win_impl::restore_display_mode(&dev);
            }
        }
    }

    pub fn set_privacy_screen(&mut self, enabled: bool) {
        self.privacy_active = enabled;
        #[cfg(windows)]
        {
            win_impl::set_monitor_power(enabled);
        }
    }
}

impl Drop for DisplaySessionGuard {
    fn drop(&mut self) {
        self.restore_display_mode();
        if self.privacy_active {
            self.set_privacy_screen(false);
        }
    }
}

/// Install or uninstall an elevated logon Scheduled Task so `prism-host` starts with
/// Administrator privileges (allowing remote control over UAC prompts and Lock Screen).
pub fn install_elevated_service(
    server: Option<&str>,
    peer_id: u64,
    password: &str,
) -> Result<()> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        let mut args = format!("--id {peer_id} --password {password}");
        if let Some(s) = server {
            args.push_str(&format!(" --server {s}"));
        }
        let tr = format!("\"{}\" {}", exe.display(), args);
        let status = std::process::Command::new("schtasks")
            .args([
                "/Create",
                "/TN",
                "PrismDeskHostService",
                "/TR",
                &tr,
                "/SC",
                "ONLOGON",
                "/RL",
                "HIGHEST",
                "/F",
            ])
            .status()?;
        if !status.success() {
            anyhow::bail!("schtasks 注册开机高权限服务失败（请以管理员身份运行）");
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (server, peer_id, password);
        anyhow::bail!("仅 Windows 支持系统服务注册")
    }
}

/// Wake a powered-off physical monitor (e.g. after Windows idle display timeout).
pub fn wake_monitor() {
    #[cfg(windows)]
    win_impl::set_monitor_power(false);
}

/// Detect the current Windows system cursor shape for 0ms client-side hardware cursor sync.
pub fn detect_host_cursor_shape() -> prism_proto::CursorShapeKind {
    #[cfg(windows)]
    {
        win_impl::detect_cursor_shape()
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn prism_mac_cursor_shape() -> i32;
        }
        match unsafe { prism_mac_cursor_shape() } {
            1 => prism_proto::CursorShapeKind::Pointer,
            2 => prism_proto::CursorShapeKind::Text,
            3 => prism_proto::CursorShapeKind::Crosshair,
            5 => prism_proto::CursorShapeKind::ResizeNs,
            6 => prism_proto::CursorShapeKind::ResizeEw,
            11 => prism_proto::CursorShapeKind::NotAllowed,
            _ => prism_proto::CursorShapeKind::Default,
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        prism_proto::CursorShapeKind::Default
    }
}

pub fn uninstall_elevated_service() -> Result<()> {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("schtasks")
            .args(["/Delete", "/TN", "PrismDeskHostService", "/F"])
            .status();
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
mod win_impl {
    use anyhow::Result;
    use prism_proto::MonitorInfo;
    use tracing::{info, warn};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsW, CDS_TYPE,
        DEVMODEW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSWIDTH, DM_PELSHEIGHT,
        ENUM_CURRENT_SETTINGS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SendNotifyMessageW, HWND_BROADCAST, SC_MONITORPOWER, WM_SYSCOMMAND,
    };

    pub fn enumerate_monitors() -> Vec<MonitorInfo> {
        let mut out = Vec::new();
        let mut dev_idx = 0u32;
        let mut active_idx = 0u32;

        unsafe {
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &mut dd, 0).as_bool() {
                    break;
                }
                dev_idx += 1;

                if (dd.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0 {
                    continue;
                }

                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if EnumDisplaySettingsW(
                    PCWSTR(dd.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dm,
                )
                .as_bool()
                {
                    let dev_str = utf16_to_string(&dd.DeviceString);
                    let is_primary = (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0;
                    out.push(MonitorInfo {
                        index: active_idx,
                        name: format!(
                            "显示器 {} ({} {}x{}@{}Hz)",
                            active_idx + 1,
                            dev_str,
                            dm.dmPelsWidth,
                            dm.dmPelsHeight,
                            dm.dmDisplayFrequency
                        ),
                        width: dm.dmPelsWidth,
                        height: dm.dmPelsHeight,
                        is_primary,
                    });
                    active_idx += 1;
                }
            }
        }
        out
    }

    pub fn set_display_mode(
        monitor_index: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<Vec<u16>> {
        let dev_name = find_active_device_name(monitor_index)
            .ok_or_else(|| anyhow::anyhow!("未找到显示器 #{monitor_index}"))?;

        unsafe {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            dm.dmPelsWidth = width;
            dm.dmPelsHeight = height;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            if refresh_hz >= 30 {
                dm.dmDisplayFrequency = refresh_hz;
                dm.dmFields |= DM_DISPLAYFREQUENCY;
            }

            let ret = ChangeDisplaySettingsExW(
                PCWSTR(dev_name.as_ptr()),
                Some(&dm),
                None,
                CDS_TYPE(0),
                None,
            );
            if ret != DISP_CHANGE_SUCCESSFUL {
                // Retry without forcing refresh rate in case monitor doesn't advertise exact Hz
                dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
                let ret2 = ChangeDisplaySettingsExW(
                    PCWSTR(dev_name.as_ptr()),
                    Some(&dm),
                    None,
                    CDS_TYPE(0),
                    None,
                );
                if ret2 != DISP_CHANGE_SUCCESSFUL {
                    anyhow::bail!(
                        "切换显示器分辨率到 {}x{} 失败（该显示器可能不支持此分辨率，代码: {:?}）",
                        width,
                        height,
                        ret2
                    );
                }
            }
            info!(monitor_index, width, height, refresh_hz, "Host display resolution updated");
        }
        Ok(dev_name)
    }

    pub fn restore_display_mode(dev_name: &[u16]) {
        unsafe {
            let ret = ChangeDisplaySettingsExW(
                PCWSTR(dev_name.as_ptr()),
                None,
                None,
                CDS_TYPE(0),
                None,
            );
            if ret != DISP_CHANGE_SUCCESSFUL {
                warn!(?ret, "Restore display mode returned non-zero");
            } else {
                info!("Restored host original display resolution");
            }
        }
    }

    pub fn set_monitor_power(turn_off: bool) {
        unsafe {
            // 2 = Monitor Power Off (privacy curtain), -1 = Power On
            let state = if turn_off { 2isize } else { -1isize };
            let _ = SendNotifyMessageW(
                HWND_BROADCAST,
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(state),
            );
            info!(turn_off, "Updated physical host monitor privacy power state");
        }
    }

    pub fn detect_cursor_shape() -> prism_proto::CursorShapeKind {
        use prism_proto::CursorShapeKind;
        use std::sync::OnceLock;

        #[repr(C)]
        struct Point {
            x: i32,
            y: i32,
        }
        #[repr(C)]
        struct CursorInfo {
            cb_size: u32,
            flags: u32,
            h_cursor: isize,
            pt_screen_pos: Point,
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetCursorInfo(pci: *mut CursorInfo) -> i32;
            fn LoadCursorW(h_instance: isize, lp_cursor_name: *const u16) -> isize;
        }

        const CURSOR_SHOWING: u32 = 0x0000_0001;
        static STANDARD_CURSORS: OnceLock<[(isize, CursorShapeKind); 12]> = OnceLock::new();
        let table = STANDARD_CURSORS.get_or_init(|| unsafe {
            let load = |id: usize| LoadCursorW(0, id as *const u16);
            [
                (load(32512), CursorShapeKind::Default),    // IDC_ARROW
                (load(32513), CursorShapeKind::Text),       // IDC_IBEAM
                (load(32649), CursorShapeKind::Pointer),    // IDC_HAND
                (load(32515), CursorShapeKind::Crosshair),  // IDC_CROSS
                (load(32646), CursorShapeKind::Move),       // IDC_SIZEALL
                (load(32645), CursorShapeKind::ResizeNs),   // IDC_SIZENS
                (load(32644), CursorShapeKind::ResizeEw),   // IDC_SIZEWE
                (load(32643), CursorShapeKind::ResizeNesw), // IDC_SIZENESW
                (load(32642), CursorShapeKind::ResizeNwse), // IDC_SIZENWSE
                (load(32514), CursorShapeKind::Wait),       // IDC_WAIT
                (load(32650), CursorShapeKind::Progress),   // IDC_APPSTARTING
                (load(32648), CursorShapeKind::NotAllowed), // IDC_NO
            ]
        });

        let mut ci = CursorInfo {
            cb_size: std::mem::size_of::<CursorInfo>() as u32,
            flags: 0,
            h_cursor: 0,
            pt_screen_pos: Point { x: 0, y: 0 },
        };
        unsafe {
            if GetCursorInfo(&mut ci) == 0 {
                return CursorShapeKind::Default;
            }
        }
        if (ci.flags & CURSOR_SHOWING) == 0 || ci.h_cursor == 0 {
            return CursorShapeKind::Hidden;
        }
        for &(handle, kind) in table {
            if handle != 0 && handle == ci.h_cursor {
                return kind;
            }
        }
        CursorShapeKind::Default
    }

    fn find_active_device_name(target_idx: u32) -> Option<Vec<u16>> {
        let mut dev_idx = 0u32;
        let mut active_idx = 0u32;
        unsafe {
            loop {
                let mut dd = DISPLAY_DEVICEW {
                    cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                    ..Default::default()
                };
                if !EnumDisplayDevicesW(PCWSTR::null(), dev_idx, &mut dd, 0).as_bool() {
                    break;
                }
                dev_idx += 1;
                if (dd.StateFlags & DISPLAY_DEVICE_ACTIVE) == 0 {
                    continue;
                }
                if active_idx == target_idx {
                    return Some(dd.DeviceName.to_vec());
                }
                active_idx += 1;
            }
        }
        None
    }

    fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }
}
