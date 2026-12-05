//! Native Windows system tray icon (`Shell_NotifyIconW`) for UU-Remote-style silent background residency.
//! Zero extra crate dependencies; runs on a dedicated Win32 message thread and emits `UserEvent`s to winit.

#[cfg(windows)]
pub fn spawn_windows_tray<F>(on_show: F, on_exit: impl Fn() + Send + Sync + 'static)
where
    F: Fn() + Send + Sync + 'static,
{
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    static SHOW_CB: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    static EXIT_CB: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    let _ = SHOW_CB.set(Box::new(on_show));
    let _ = EXIT_CB.set(Box::new(on_exit));

    const WM_USER: u32 = 0x0400;
    const WM_TRAYICON: u32 = WM_USER + 42;
    const WM_DESTROY: u32 = 0x0002;
    const WM_LBUTTONUP: isize = 0x0202;
    const WM_LBUTTONDBLCLK: isize = 0x0203;
    const WM_RBUTTONUP: isize = 0x0205;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;
    const IMAGE_ICON: u32 = 1;
    const LR_LOADFROMFILE: u32 = 0x0010;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const MF_STRING: u32 = 0x0000_0000;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const TPM_RIGHTALIGN: u32 = 0x0008;
    const TPM_BOTTOMALIGN: u32 = 0x0020;
    const TPM_RETURNCMD: u32 = 0x0100;
    const CMD_SHOW: u32 = 1001;
    const CMD_EXIT: u32 = 1002;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: extern "system" fn(isize, u32, usize, isize) -> isize,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        h_br_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        h_wnd: isize,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: isize,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *const c_void,
        ) -> isize;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(lp_msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn LoadImageW(
            h_inst: isize,
            name: *const u16,
            typ: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> isize;
        fn LoadIconW(h_inst: isize, name: *const u16) -> isize;
        fn CreatePopupMenu() -> isize;
        fn AppendMenuW(h_menu: isize, u_flags: u32, u_id: usize, lp_new_item: *const u16) -> i32;
        fn DestroyMenu(h_menu: isize) -> i32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn TrackPopupMenu(
            h_menu: isize,
            u_flags: u32,
            x: i32,
            y: i32,
            n_reserved: i32,
            hwnd: isize,
            prc_rect: *const c_void,
        ) -> i32;
        fn PostQuitMessage(exit_code: i32);
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
    }

    extern "system" fn tray_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        unsafe {
            match msg {
                WM_TRAYICON => {
                    if lparam == WM_LBUTTONUP || lparam == WM_LBUTTONDBLCLK {
                        if let Some(cb) = SHOW_CB.get() {
                            cb();
                        }
                    } else if lparam == WM_RBUTTONUP {
                        let menu = CreatePopupMenu();
                        if menu != 0 {
                            let show_txt: Vec<u16> =
                                "显示 PrismDesk 主界面\0".encode_utf16().collect();
                            let exit_txt: Vec<u16> =
                                "退出 PrismDesk（停止被控服务）\0".encode_utf16().collect();
                            AppendMenuW(menu, MF_STRING, CMD_SHOW as usize, show_txt.as_ptr());
                            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                            AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, exit_txt.as_ptr());

                            let mut pt = Point { x: 0, y: 0 };
                            GetCursorPos(&mut pt);
                            SetForegroundWindow(hwnd);
                            let cmd = TrackPopupMenu(
                                menu,
                                TPM_RIGHTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                                pt.x,
                                pt.y,
                                0,
                                hwnd,
                                ptr::null(),
                            ) as u32;
                            DestroyMenu(menu);

                            if cmd == CMD_SHOW {
                                if let Some(cb) = SHOW_CB.get() {
                                    cb();
                                }
                            } else if cmd == CMD_EXIT {
                                if let Some(cb) = EXIT_CB.get() {
                                    cb();
                                }
                            }
                        }
                    }
                    0
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    std::thread::spawn(move || unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let cls_name: Vec<u16> = "PrismDeskTrayWindowClass\0".encode_utf16().collect();
        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: tray_wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: 0,
            h_cursor: 0,
            h_br_background: 0,
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: cls_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            cls_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinst,
            ptr::null(),
        );
        if hwnd == 0 {
            return;
        }

        // Load embedded PrismDesk PE icon first, then external PrismDesk.ico, then fallback
        let mut hicon = LoadImageW(hinst, 1 as *const u16, IMAGE_ICON, 32, 32, LR_DEFAULTSIZE);
        if hicon == 0 {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let ico = dir.join("PrismDesk.ico");
                    if ico.is_file() {
                        let mut wide: Vec<u16> = ico.to_string_lossy().encode_utf16().collect();
                        wide.push(0);
                        hicon = LoadImageW(
                            0,
                            wide.as_ptr(),
                            IMAGE_ICON,
                            32,
                            32,
                            LR_LOADFROMFILE | LR_DEFAULTSIZE,
                        );
                    }
                }
            }
        }
        if hicon == 0 {
            hicon = LoadIconW(0, 32512 as *const u16); // IDI_APPLICATION
        }

        let mut tip = [0u16; 128];
        for (i, ch) in "PrismDesk 远程桌面 (后台运行中)".encode_utf16().enumerate().take(127) {
            tip[i] = ch;
        }

        let mut nid = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            h_wnd: hwnd,
            u_id: 1,
            u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            u_callback_message: WM_TRAYICON,
            h_icon: hicon,
            sz_tip: tip,
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_version: 0,
            sz_info_title: [0u16; 64],
            dw_info_flags: 0,
        };
        Shell_NotifyIconW(NIM_ADD, &mut nid);

        let mut msg = std::mem::zeroed::<Msg>();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Shell_NotifyIconW(NIM_DELETE, &mut nid);
    });
}

#[cfg(target_os = "macos")]
pub fn init_macos_menu_bar_tray<F1, F2>(on_show: F1, on_exit: F2)
where
    F1: Fn() + Send + Sync + 'static,
    F2: Fn() + Send + Sync + 'static,
{
    use std::sync::OnceLock;
    static ON_SHOW: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    static ON_EXIT: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    let _ = ON_SHOW.set(Box::new(on_show));
    let _ = ON_EXIT.set(Box::new(on_exit));

    extern "C" fn tramp_show() {
        if let Some(cb) = ON_SHOW.get() {
            cb();
        }
    }
    extern "C" fn tramp_exit() {
        if let Some(cb) = ON_EXIT.get() {
            cb();
        }
    }
    extern "C" {
        fn prism_mac_tray_init(on_show: extern "C" fn(), on_exit: extern "C" fn());
    }
    unsafe {
        prism_mac_tray_init(tramp_show, tramp_exit);
    }
}

#[cfg(target_os = "macos")]
pub fn activate_macos_app() {
    extern "C" {
        fn prism_mac_activate_app();
    }
    unsafe {
        prism_mac_activate_app();
    }
}
