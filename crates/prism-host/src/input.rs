use prism_proto::{InputEvent, MouseButton};
use std::collections::HashSet;

/// Injects remote keyboard & mouse events into the host OS while tracking pressed keys/buttons
/// so nothing is ever left stuck when the client loses focus or disconnects.
pub struct InputInjector {
    pressed_keys: HashSet<(u16, bool)>,
    pressed_buttons: HashSet<u8>,
}

impl Default for InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl InputInjector {
    pub fn new() -> Self {
        Self {
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
        }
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
                os_inject_mouse_abs(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
            }
            InputEvent::MouseMoveRel { dx, dy } => {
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
fn os_inject_mouse_abs(nx: f32, ny: f32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };

    let dx = (nx * 65535.0).round() as i32;
    let dy = (ny * 65535.0).round() as i32;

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

#[cfg(not(windows))]
fn os_inject_key(_scancode: u16, _extended: bool, _pressed: bool) {}
#[cfg(not(windows))]
fn os_inject_mouse_abs(_nx: f32, _ny: f32) {}
#[cfg(not(windows))]
fn os_inject_mouse_rel(_dx: i32, _dy: i32) {}
#[cfg(not(windows))]
fn os_inject_mouse_button(_button: MouseButton, _pressed: bool) {}
#[cfg(not(windows))]
fn os_inject_mouse_wheel(_dx: f32, _dy: f32) {}
