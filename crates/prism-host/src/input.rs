use prism_proto::{InputEvent, MouseButton};
use std::collections::HashSet;

#[derive(Clone, Copy)]
struct PointerBounds {
    origin: [f64; 2],
    size: [f64; 2],
}

impl PointerBounds {
    #[cfg(windows)]
    fn for_monitor(monitor: u32) -> Option<Self> {
        let (x, y, w, h) = crate::display::monitor_rect(monitor)?;
        Some(Self {
            origin: [x as f64, y as f64],
            size: [w as f64, h as f64],
        })
    }

    #[cfg(target_os = "macos")]
    fn for_monitor(monitor: u32) -> Option<Self> {
        extern "C" {
            fn prism_display_bounds(index: u32, bounds: *mut f64) -> bool;
        }
        let mut bounds = [0.0; 4];
        if !unsafe { prism_display_bounds(monitor, bounds.as_mut_ptr()) } {
            return None;
        }
        let [x, y, width, height] = bounds;
        Some(Self {
            origin: [x, y],
            size: [width, height],
        })
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn for_monitor(_: u32) -> Option<Self> {
        None
    }

    fn point(self, x: f32, y: f32) -> [f64; 2] {
        std::array::from_fn(|i| {
            let pos = f64::from([x, y][i]) * self.size[i];
            self.origin[i] + pos.clamp(0.0, (self.size[i] - 1.0).max(0.0))
        })
    }
}

#[test]
fn pointer_uses_selected_display_origin_and_never_crosses_its_boundary() {
    let screen = PointerBounds {
        origin: [-1710., -80.],
        size: [1710., 1112.],
    };
    assert_eq!(screen.point(0.5, 0.5), [-855., 476.]);
    assert_eq!(screen.point(1., 1.), [-1., 1031.]);
    assert_eq!(screen.point(-1., 2.), [-1710., 1031.]);
}

/// Injects remote keyboard & mouse events into the host OS while tracking pressed keys/buttons
/// so nothing is ever left stuck when the client loses focus or disconnects.
pub struct InputInjector {
    bounds: Option<PointerBounds>,
    pressed_keys: HashSet<(u16, bool)>,
    pressed_buttons: HashSet<u8>,
}

impl InputInjector {
    pub fn new(monitor: u32) -> Self {
        Self {
            bounds: PointerBounds::for_monitor(monitor),
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
        }
    }

    pub fn select_monitor(&mut self, monitor: u32) {
        self.bounds = PointerBounds::for_monitor(monitor);
    }

    pub fn handle_event(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::Key {
                scancode,
                extended,
                pressed,
            } => {
                if pressed {
                    self.pressed_keys.insert((scancode, extended));
                } else {
                    self.pressed_keys.remove(&(scancode, extended));
                }
                os_inject_key(scancode, extended, pressed);
            }
            InputEvent::MouseMoveAbs { x, y } => {
                if let Some(bounds) = self.bounds {
                    let [px, py] = bounds.point(x, y);
                    os_inject_mouse_abs(px, py);
                }
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                #[cfg(target_os = "macos")]
                if let Some(bounds) = self.bounds {
                    mac_input::inject_mouse_rel(dx, dy, bounds);
                }
                #[cfg(not(target_os = "macos"))]
                os_inject_mouse_rel(dx, dy);
            }
            InputEvent::MouseButton { button, pressed } => {
                let code = button_id(button);
                if pressed {
                    self.pressed_buttons.insert(code);
                } else {
                    self.pressed_buttons.remove(&code);
                }
                os_inject_mouse_button(button, pressed);
            }
            InputEvent::MouseWheel { dx, dy } => {
                os_inject_mouse_wheel(dx, dy);
            }
            InputEvent::ReleaseAll => {
                self.release_all();
            }
        }
    }

    pub fn release_all(&mut self) {
        let keys: Vec<_> = self.pressed_keys.drain().collect();
        for (scancode, extended) in keys {
            os_inject_key(scancode, extended, false);
        }
        let btns: Vec<_> = self.pressed_buttons.drain().collect();
        for code in btns {
            if let Some(btn) = id_to_button(code) {
                os_inject_mouse_button(btn, false);
            }
        }
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn button_id(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 3,
        MouseButton::Back => 4,
        MouseButton::Forward => 5,
    }
}

fn id_to_button(id: u8) -> Option<MouseButton> {
    match id {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Right),
        3 => Some(MouseButton::Middle),
        4 => Some(MouseButton::Back),
        5 => Some(MouseButton::Forward),
        _ => None,
    }
}

#[cfg(windows)]
fn os_inject_key(scancode: u16, extended: bool, pressed: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VIRTUAL_KEY,
    };

    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }

    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scancode,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(windows)]
fn os_inject_mouse_abs(x: f64, y: f64) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };

    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let absolute = |point: f64, start, extent| {
        let origin = unsafe { GetSystemMetrics(start) };
        let size = unsafe { GetSystemMetrics(extent) }.max(1);
        // A fractional normalized coordinate may fall just below a pixel boundary.
        let pixel = (point - f64::from(origin) + 0.001).floor() + 0.5;
        (pixel * 65536.0 / f64::from(size)).clamp(0.0, 65535.0) as i32
    };
    let dx = absolute(x, SM_XVIRTUALSCREEN, SM_CXVIRTUALSCREEN);
    let dy = absolute(y, SM_YVIRTUALSCREEN, SM_CYVIRTUALSCREEN);

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(windows)]
fn os_inject_mouse_rel(dx: i32, dy: i32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(windows)]
fn os_inject_mouse_button(button: MouseButton, pressed: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    };

    let (flags, mouse_data) = match (button, pressed) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
    };

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(windows)]
fn os_inject_mouse_wheel(dx: f32, dy: f32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };

    let mut inputs = Vec::with_capacity(2);
    if dy.abs() > 0.001 {
        let delta = (dy * 120.0).round() as i32 as u32;
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if dx.abs() > 0.001 {
        let delta = (dx * 120.0).round() as i32 as u32;
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: delta,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_input {
    use prism_proto::MouseButton;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const K_CG_SESSION_EVENT_TAP: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;

    const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
    const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
    const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

    static LAST_X_BITS: AtomicU64 = AtomicU64::new(0);
    static LAST_Y_BITS: AtomicU64 = AtomicU64::new(0);
    static LEFT_DOWN: AtomicBool = AtomicBool::new(false);
    static RIGHT_DOWN: AtomicBool = AtomicBool::new(false);
    static MOD_FLAGS: AtomicU64 = AtomicU64::new(0);
    static LAST_CLICK_MS: AtomicU64 = AtomicU64::new(0);
    static CLICK_COUNT: AtomicU64 = AtomicU64::new(1);

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
        fn CGEventCreateMouseEvent(
            source: *mut c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventCreateScrollWheelEvent(
            source: *mut c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
        ) -> *mut c_void;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut c_void);
    }

    fn current_point() -> CGPoint {
        CGPoint {
            x: f64::from_bits(LAST_X_BITS.load(Ordering::Relaxed)),
            y: f64::from_bits(LAST_Y_BITS.load(Ordering::Relaxed)),
        }
    }

    pub fn inject_mouse_abs(x: f64, y: f64) {
        unsafe {
            let pt = CGPoint { x, y };
            LAST_X_BITS.store(pt.x.to_bits(), Ordering::Relaxed);
            LAST_Y_BITS.store(pt.y.to_bits(), Ordering::Relaxed);
            let dragging = LEFT_DOWN.load(Ordering::Relaxed) || RIGHT_DOWN.load(Ordering::Relaxed);
            if !dragging {
                let _ = CGWarpMouseCursorPosition(pt);
            }
            let ev_type = if LEFT_DOWN.load(Ordering::Relaxed) {
                K_CG_EVENT_LEFT_MOUSE_DRAGGED
            } else if RIGHT_DOWN.load(Ordering::Relaxed) {
                K_CG_EVENT_RIGHT_MOUSE_DRAGGED
            } else {
                K_CG_EVENT_MOUSE_MOVED
            };
            let ev = CGEventCreateMouseEvent(std::ptr::null_mut(), ev_type, pt, 0);
            if !ev.is_null() {
                CGEventSetFlags(ev, MOD_FLAGS.load(Ordering::Relaxed));
                CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    pub(super) fn inject_mouse_rel(dx: i32, dy: i32, bounds: super::PointerBounds) {
        let [x, y] = bounds.origin;
        let [w, h] = bounds.size;
        let cur = current_point();
        inject_mouse_abs(
            (cur.x + f64::from(dx)).clamp(x, x + w - 1.0),
            (cur.y + f64::from(dy)).clamp(y, y + h - 1.0),
        );
    }

    pub fn inject_mouse_button(button: MouseButton, pressed: bool) {
        let (ev_type, btn_code) = match (button, pressed) {
            (MouseButton::Left, true) => {
                LEFT_DOWN.store(true, Ordering::Relaxed);
                (K_CG_EVENT_LEFT_MOUSE_DOWN, 0)
            }
            (MouseButton::Left, false) => {
                LEFT_DOWN.store(false, Ordering::Relaxed);
                (K_CG_EVENT_LEFT_MOUSE_UP, 0)
            }
            (MouseButton::Right, true) => {
                RIGHT_DOWN.store(true, Ordering::Relaxed);
                (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1)
            }
            (MouseButton::Right, false) => {
                RIGHT_DOWN.store(false, Ordering::Relaxed);
                (K_CG_EVENT_RIGHT_MOUSE_UP, 1)
            }
            (MouseButton::Middle, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
            (MouseButton::Middle, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
            (MouseButton::Back, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 3),
            (MouseButton::Back, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 3),
            (MouseButton::Forward, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 4),
            (MouseButton::Forward, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 4),
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        if matches!(button, MouseButton::Left) && pressed {
            let prev = LAST_CLICK_MS.swap(now_ms, Ordering::Relaxed);
            if now_ms.saturating_sub(prev) <= 400 {
                let c = (CLICK_COUNT.load(Ordering::Relaxed) + 1).min(3);
                CLICK_COUNT.store(c, Ordering::Relaxed);
            } else {
                CLICK_COUNT.store(1, Ordering::Relaxed);
            }
        }
        let click_state = if matches!(button, MouseButton::Left) {
            CLICK_COUNT.load(Ordering::Relaxed) as i64
        } else {
            1
        };
        unsafe {
            let ev =
                CGEventCreateMouseEvent(std::ptr::null_mut(), ev_type, current_point(), btn_code);
            if !ev.is_null() {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
                CGEventSetFlags(ev, MOD_FLAGS.load(Ordering::Relaxed));
                CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    pub fn inject_mouse_wheel(dx: f32, dy: f32) {
        let wy = (dy * 36.0).round() as i32;
        let wx = (dx * 36.0).round() as i32;
        if wy == 0 && wx == 0 {
            return;
        }
        unsafe {
            let ev = CGEventCreateScrollWheelEvent(
                std::ptr::null_mut(),
                K_CG_SCROLL_EVENT_UNIT_PIXEL,
                2,
                wy,
                wx,
            );
            if !ev.is_null() {
                CGEventSetFlags(ev, MOD_FLAGS.load(Ordering::Relaxed));
                CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    pub fn inject_key(scancode: u16, extended: bool, pressed: bool) {
        let Some(vk) = scancode_to_mac_vk(scancode, extended) else {
            return;
        };
        // Track active modifier flags so Cmd+C/V, Shift+letter, Option, Control work natively!
        let mod_bit = match vk {
            56 | 60 => Some(K_CG_EVENT_FLAG_MASK_SHIFT),
            59 | 62 => Some(K_CG_EVENT_FLAG_MASK_CONTROL),
            58 | 61 => Some(K_CG_EVENT_FLAG_MASK_ALTERNATE),
            55 | 54 => Some(K_CG_EVENT_FLAG_MASK_COMMAND),
            _ => None,
        };
        if let Some(bit) = mod_bit {
            if pressed {
                MOD_FLAGS.fetch_or(bit, Ordering::Relaxed);
            } else {
                MOD_FLAGS.fetch_and(!bit, Ordering::Relaxed);
            }
        }
        unsafe {
            let ev = CGEventCreateKeyboardEvent(std::ptr::null_mut(), vk, pressed);
            if !ev.is_null() {
                CGEventSetFlags(ev, MOD_FLAGS.load(Ordering::Relaxed));
                CGEventPost(K_CG_SESSION_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    /// Map PC Set-1 hardware scan codes to macOS Carbon/CGKeyCode virtual keycodes.
    fn scancode_to_mac_vk(sc: u16, ext: bool) -> Option<u16> {
        if ext {
            return match sc {
                0x48 => Some(126), // Up
                0x50 => Some(125), // Down
                0x4B => Some(123), // Left
                0x4D => Some(124), // Right
                0x47 => Some(115), // Home
                0x4F => Some(119), // End
                0x49 => Some(116), // PageUp
                0x51 => Some(121), // PageDown
                0x53 => Some(117), // Forward Delete
                0x1C => Some(76),  // Numpad Enter
                0x1D => Some(62),  // Right Ctrl
                0x38 => Some(61),  // Right Option/Alt
                0x5B => Some(55),  // Left Command
                0x5C => Some(54),  // Right Command
                _ => None,
            };
        }
        match sc {
            0x01 => Some(53),  // Esc
            0x02 => Some(18),  // 1
            0x03 => Some(19),  // 2
            0x04 => Some(20),  // 3
            0x05 => Some(21),  // 4
            0x06 => Some(23),  // 5
            0x07 => Some(22),  // 6
            0x08 => Some(26),  // 7
            0x09 => Some(28),  // 8
            0x0A => Some(25),  // 9
            0x0B => Some(29),  // 0
            0x0C => Some(27),  // -
            0x0D => Some(24),  // =
            0x0E => Some(51),  // Backspace
            0x0F => Some(48),  // Tab
            0x10 => Some(12),  // Q
            0x11 => Some(13),  // W
            0x12 => Some(14),  // E
            0x13 => Some(15),  // R
            0x14 => Some(17),  // T
            0x15 => Some(16),  // Y
            0x16 => Some(32),  // U
            0x17 => Some(34),  // I
            0x18 => Some(31),  // O
            0x19 => Some(35),  // P
            0x1A => Some(33),  // [
            0x1B => Some(30),  // ]
            0x1C => Some(36),  // Enter
            0x1D => Some(59),  // Left Ctrl
            0x1E => Some(0),   // A
            0x1F => Some(1),   // S
            0x20 => Some(2),   // D
            0x21 => Some(3),   // F
            0x22 => Some(5),   // G
            0x23 => Some(4),   // H
            0x24 => Some(38),  // J
            0x25 => Some(40),  // K
            0x26 => Some(37),  // L
            0x27 => Some(41),  // ;
            0x28 => Some(39),  // '
            0x29 => Some(50),  // `
            0x2A => Some(56),  // Left Shift
            0x2B => Some(42),  // \
            0x2C => Some(6),   // Z
            0x2D => Some(7),   // X
            0x2E => Some(8),   // C
            0x2F => Some(9),   // V
            0x30 => Some(11),  // B
            0x31 => Some(45),  // N
            0x32 => Some(46),  // M
            0x33 => Some(43),  // ,
            0x34 => Some(47),  // .
            0x35 => Some(44),  // /
            0x36 => Some(60),  // Right Shift
            0x38 => Some(58),  // Left Option/Alt
            0x39 => Some(49),  // Space
            0x3A => Some(57),  // CapsLock
            0x3B => Some(122), // F1
            0x3C => Some(120), // F2
            0x3D => Some(99),  // F3
            0x3E => Some(118), // F4
            0x3F => Some(96),  // F5
            0x40 => Some(97),  // F6
            0x41 => Some(98),  // F7
            0x42 => Some(100), // F8
            0x43 => Some(101), // F9
            0x44 => Some(109), // F10
            0x57 => Some(103), // F11
            0x58 => Some(111), // F12
            _ => None,
        }
    }
}

#[cfg(target_os = "macos")]
fn os_inject_key(scancode: u16, extended: bool, pressed: bool) {
    mac_input::inject_key(scancode, extended, pressed);
}
#[cfg(target_os = "macos")]
fn os_inject_mouse_abs(x: f64, y: f64) {
    mac_input::inject_mouse_abs(x, y);
}
#[cfg(target_os = "macos")]
fn os_inject_mouse_button(button: MouseButton, pressed: bool) {
    mac_input::inject_mouse_button(button, pressed);
}
#[cfg(target_os = "macos")]
fn os_inject_mouse_wheel(dx: f32, dy: f32) {
    mac_input::inject_mouse_wheel(dx, dy);
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_inject_key(_scancode: u16, _extended: bool, _pressed: bool) {}
#[cfg(not(any(windows, target_os = "macos")))]
fn os_inject_mouse_abs(_x: f64, _y: f64) {}
#[cfg(not(any(windows, target_os = "macos")))]
fn os_inject_mouse_rel(_dx: i32, _dy: i32) {}
#[cfg(not(any(windows, target_os = "macos")))]
fn os_inject_mouse_button(_button: MouseButton, _pressed: bool) {}
#[cfg(not(any(windows, target_os = "macos")))]
fn os_inject_mouse_wheel(_dx: f32, _dy: f32) {}

#[cfg(test)]
mod tests {
    use super::PointerBounds;

    #[test]
    fn absolute_motion_targets_the_selected_display_in_desktop_coordinates() {
        let retina = PointerBounds {
            origin: [-1710.0, 80.0],
            size: [1710.0, 1112.0],
        };
        assert_eq!(retina.point(0.0, 0.0), [-1710.0, 80.0]);
        assert_eq!(retina.point(0.5, 0.5), [-855.0, 636.0]);
        assert_eq!(retina.point(1.0, 1.0), [-1.0, 1191.0]);
    }
}
