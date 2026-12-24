//! Multi-monitor enumeration, adaptive resolution switching, privacy screen curtain,
//! and elevated Windows startup service helper.

use anyhow::Result;
use prism_proto::{DisplayMode, DisplayModes, MonitorInfo};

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

pub fn display_modes(monitor_index: u32, can_change: bool) -> DisplayModes {
    #[cfg(windows)]
    {
        if let Some(options) = win_impl::available_modes(monitor_index, can_change) {
            return options;
        }
        DisplayModes {
            monitor_index,
            current: None,
            supported: Vec::new(),
        }
    }
    #[cfg(target_os = "macos")]
    {
        mac_vdisplay_modes(monitor_index, can_change)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = can_change;
        DisplayModes {
            monitor_index,
            current: None,
            supported: Vec::new(),
        }
    }
}

#[cfg(target_os = "macos")]
fn mac_vdisplay_modes(monitor_index: u32, can_change: bool) -> DisplayModes {
    let monitors = enumerate_monitors();
    let current = monitors
        .iter()
        .find(|m| m.index == monitor_index)
        .or_else(|| monitors.first())
        .map(|m| DisplayMode {
            width: m.width,
            height: m.height,
            refresh_hz: 60,
        });
    if !can_change {
        return DisplayModes {
            monitor_index,
            current,
            supported: Vec::new(),
        };
    }
    let mut supported = vec![
        DisplayMode { width: 2560, height: 1440, refresh_hz: 120 },
        DisplayMode { width: 2560, height: 1440, refresh_hz: 60 },
        DisplayMode { width: 1920, height: 1080, refresh_hz: 120 },
        DisplayMode { width: 1920, height: 1080, refresh_hz: 60 },
    ];
    if let Some(cur) = current {
        if !supported.contains(&cur) {
            supported.push(cur);
        }
    }
    DisplayModes {
        monitor_index,
        current,
        supported,
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn prism_mac_vdisplay_create(
        width: u32,
        height: u32,
        refresh_hz: u32,
        out_display_id: *mut u32,
    ) -> i32;
    fn prism_mac_vdisplay_destroy();
}

/// Restore each display to its original mode when the session ends.
pub struct DisplaySessionGuard {
    #[cfg(windows)]
    modes: win_impl::SessionModes,
    #[cfg(target_os = "macos")]
    virtual_monitor_index: Option<u32>,
    privacy_active: bool,
}

impl DisplaySessionGuard {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            modes: win_impl::SessionModes::default(),
            #[cfg(target_os = "macos")]
            virtual_monitor_index: None,
            privacy_active: false,
        }
    }

    pub fn active_monitor_override(&self) -> Option<u32> {
        #[cfg(target_os = "macos")]
        {
            self.virtual_monitor_index
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    pub fn set_display_mode(
        &mut self,
        monitor_index: u32,
        width: u32,
        height: u32,
        refresh_hz: u32,
    ) -> Result<DisplayMode> {
        #[cfg(windows)]
        {
            self.modes.set(
                monitor_index,
                DisplayMode {
                    width,
                    height,
                    refresh_hz,
                },
            )
        }
        #[cfg(target_os = "macos")]
        {
            let _ = monitor_index;
            if width == 0 && height == 0 {
                unsafe { prism_mac_vdisplay_destroy() };
                self.virtual_monitor_index = None;
                let primary = enumerate_monitors().into_iter().next().unwrap_or(MonitorInfo {
                    index: 0,
                    name: "Mac".into(),
                    width: 2560,
                    height: 1664,
                    is_primary: true,
                });
                return Ok(DisplayMode {
                    width: primary.width,
                    height: primary.height,
                    refresh_hz: 60,
                });
            }
            let hz = if refresh_hz == 0 { 120 } else { refresh_hz.clamp(30, 144) };
            let mut display_id = 0u32;
            let idx = unsafe { prism_mac_vdisplay_create(width, height, hz, &mut display_id) };
            if idx < 0 {
                anyhow::bail!("Mac 虚拟显示器创建失败（{width}×{height} @ {hz}Hz）");
            }
            self.virtual_monitor_index = Some(idx as u32);
            Ok(DisplayMode {
                width,
                height,
                refresh_hz: hz,
            })
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (monitor_index, width, height, refresh_hz);
            anyhow::bail!("此主机不支持更改系统分辨率，请使用本地缩放")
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
        if self.privacy_active {
            self.set_privacy_screen(false);
        }
        #[cfg(target_os = "macos")]
        if self.virtual_monitor_index.take().is_some() {
            unsafe { prism_mac_vdisplay_destroy() };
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
pub(crate) use win_impl::{find_active_device_name, monitor_rect};

#[cfg(windows)]
mod win_impl {
    use anyhow::Result;
    use prism_proto::{DisplayMode, DisplayModes, MonitorInfo};
    use std::collections::BTreeMap;
    use tracing::{info, warn};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsW, CDS_TYPE,
        DEVMODEW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE,
        DISP_CHANGE_SUCCESSFUL, DM_DISPLAYFREQUENCY, DM_PELSWIDTH, DM_PELSHEIGHT,
        CDS_TEST, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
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

    fn read_mode(device: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        unsafe { EnumDisplaySettingsW(PCWSTR(device.as_ptr()), index, &mut dm) }
            .as_bool()
            .then_some(dm)
    }

    fn current_mode(device: &[u16]) -> Result<DisplayMode> {
        let dm = read_mode(device, ENUM_CURRENT_SETTINGS)
            .ok_or_else(|| anyhow::anyhow!("无法读取主机当前显示模式"))?;
        Ok(DisplayMode {
            width: dm.dmPelsWidth,
            height: dm.dmPelsHeight,
            refresh_hz: dm.dmDisplayFrequency,
        })
    }

    pub(crate) fn monitor_rect(index: u32) -> Option<(i32, i32, u32, u32)> {
        let name = find_active_device_name(index)?;
        let dm = read_mode(&name, ENUM_CURRENT_SETTINGS)?;
        let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
        Some((pos.x, pos.y, dm.dmPelsWidth, dm.dmPelsHeight))
    }

    fn change_mode(device: &[u16], mode: DisplayMode, flags: CDS_TYPE) -> Result<()> {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmPelsWidth: mode.width,
            dmPelsHeight: mode.height,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            ..Default::default()
        };
        if mode.refresh_hz >= 2 {
            dm.dmFields |= DM_DISPLAYFREQUENCY;
            dm.dmDisplayFrequency = mode.refresh_hz;
        }
        let result = unsafe {
            ChangeDisplaySettingsExW(PCWSTR(device.as_ptr()), Some(&dm), None, flags, None)
        };
        if result != DISP_CHANGE_SUCCESSFUL {
            anyhow::bail!(
                "主机无法切换到 {}×{}（系统返回 {}）",
                mode.width,
                mode.height,
                result.0
            );
        }
        Ok(())
    }

    pub fn available_modes(index: u32, can_change: bool) -> Option<DisplayModes> {
        let device = find_active_device_name(index)?;
        let current = current_mode(&device).ok()?;
        let mut options = DisplayModes {
            monitor_index: index,
            current: Some(current),
            supported: Vec::new(),
        };
        if !can_change {
            return Some(options);
        }

        // Keep the desktop refresh rate independent of the stream's FPS limit.
        let mut rates = BTreeMap::<(u32, u32), Vec<u32>>::new();
        for index in 0.. {
            let Some(dm) = read_mode(&device, ENUM_DISPLAY_SETTINGS_MODE(index)) else {
                break;
            };
            if dm.dmBitsPerPel == 32 && dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
                rates
                    .entry((dm.dmPelsWidth, dm.dmPelsHeight))
                    .or_default()
                    .push(dm.dmDisplayFrequency);
            }
        }
        for ((width, height), mut hz) in rates.into_iter().rev() {
            hz.sort_unstable_by_key(|rate| (rate.abs_diff(current.refresh_hz), *rate));
            hz.dedup();
            for refresh_hz in hz {
                let mode = DisplayMode {
                    width,
                    height,
                    refresh_hz,
                };
                if change_mode(&device, mode, CDS_TEST).is_ok() {
                    options.supported.push(mode);
                    break;
                }
            }
        }
        Some(options)
    }

    // Serialize display changes and prevent two sessions from restoring
    // one another's temporary mode on the same device.
    static CLAIMED: parking_lot::Mutex<Vec<Vec<u16>>> = parking_lot::Mutex::new(Vec::new());

    #[derive(Default)]
    pub struct SessionModes {
        originals: BTreeMap<Vec<u16>, DisplayMode>,
    }

    impl SessionModes {
        pub fn set(&mut self, index: u32, mut mode: DisplayMode) -> Result<DisplayMode> {
            let device = find_active_device_name(index)
                .ok_or_else(|| anyhow::anyhow!("找不到主机显示器 #{index}"))?;
            let mut claimed = CLAIMED.lock();
            if claimed.contains(&device) && !self.originals.contains_key(&device) {
                anyhow::bail!("另一会话正在使用此显示器的临时分辨率");
            }
            if mode.width == 0 || mode.height == 0 {
                if let Some(original) = self.originals.get(&device) {
                    change_mode(&device, *original, CDS_TYPE(0))?;
                    self.originals.remove(&device);
                    claimed.retain(|d| d != &device);
                }
                return current_mode(&device);
            }

            let current = current_mode(&device)?;
            if current == mode {
                return Ok(current);
            }
            if change_mode(&device, mode, CDS_TEST).is_err() {
                // Older clients may request a refresh rate that is unavailable.
                mode.refresh_hz = 0;
                change_mode(&device, mode, CDS_TEST)?;
            }
            change_mode(&device, mode, CDS_TYPE(0))?;
            if !self.originals.contains_key(&device) {
                claimed.push(device.clone());
                self.originals.insert(device.clone(), current);
            }
            current_mode(&device)
        }
    }

    impl Drop for SessionModes {
        fn drop(&mut self) {
            let mut claimed = CLAIMED.lock();
            for (device, original) in &self.originals {
                if let Err(e) = change_mode(device, *original, CDS_TYPE(0)) {
                    warn!(error = %e, "Could not restore session display mode");
                }
                claimed.retain(|d| d != device);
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

    pub(crate) fn find_active_device_name(target_idx: u32) -> Option<Vec<u16>> {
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
                if read_mode(&dd.DeviceName, ENUM_CURRENT_SETTINGS).is_none() {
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
