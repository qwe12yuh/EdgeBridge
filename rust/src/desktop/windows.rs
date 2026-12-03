// SPDX-License-Identifier: MIT

use std::io;
use std::mem::size_of;

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SetCursorPos,
};

use crate::input::{Button, Input, Key, Screen};
use crate::relay::Destination;

// Every event emitted here carries the same extra information, so a native
// event hook can distinguish our injected input from local physical input.
const EDGE_BRIDGE_EVENT: usize = 0x4542_5247;

pub struct Desktop;

impl Destination for Desktop {
    fn cursor(&mut self) -> io::Result<(i32, i32)> {
        cursor_position()
    }
    fn place(&mut self, x: i32, y: i32) -> io::Result<()> {
        place_cursor(x, y)
    }
    fn apply(&mut self, input: Input) -> io::Result<()> {
        apply(input)
    }
}

pub fn screen() -> io::Result<Screen> {
    // Primary-screen dimensions use the same coordinate space as GetCursorPos.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if width <= 0 || height <= 0 {
        return Err(io::Error::other("Windows primary screen not available"));
    }
    Screen::new(width as u32, height as u32)
        .ok_or_else(|| io::Error::other("invalid Windows primary screen bounds"))
}

pub fn cursor_position() -> io::Result<(i32, i32)> {
    let mut point = POINT { x: 0, y: 0 };
    // The output pointer is writable for a POINT and lives for the call.
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((point.x, point.y))
}

pub fn place_cursor(x: i32, y: i32) -> io::Result<()> {
    // SetCursorPos accepts integer coordinates in the active input desktop.
    if unsafe { SetCursorPos(x, y) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn apply(input: Input) -> io::Result<()> {
    match input {
        Input::Move { dx, dy } => send(mouse(dx, dy, 0, MOUSEEVENTF_MOVE)),
        Input::Button { button, down } => {
            let (flags, data) = button_message(button, down);
            send(mouse(0, 0, data, flags))
        }
        Input::Scroll { x, y } => {
            if x != 0 {
                send(mouse(0, 0, (i32::from(x) * 120) as u32, MOUSEEVENTF_HWHEEL))?;
            }
            if y != 0 {
                send(mouse(0, 0, (i32::from(y) * 120) as u32, MOUSEEVENTF_WHEEL))?;
            }
            Ok(())
        }
        Input::Key { key, down } => {
            let scan = scan_code(key).ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "unmapped physical key")
            })?;
            let mut flags = KEYEVENTF_SCANCODE;
            if scan & 0xe000 != 0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                flags |= KEYEVENTF_KEYUP;
            }
            send(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: scan & 0xff,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: EDGE_BRIDGE_EVENT,
                    },
                },
            })
        }
    }
}

fn send(event: INPUT) -> io::Result<()> {
    // The union variant agrees with r#type and the argument is a single INPUT.
    if unsafe { SendInput(1, &event, size_of::<INPUT>() as i32) } != 1 {
        return Err(io::Error::other("Windows did not accept the input event"));
    }
    Ok(())
}

fn mouse(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: EDGE_BRIDGE_EVENT,
            },
        },
    }
}

fn button_message(button: Button, down: bool) -> (MOUSE_EVENT_FLAGS, u32) {
    match (button, down) {
        (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (Button::Back, true) => (MOUSEEVENTF_XDOWN, 1),
        (Button::Back, false) => (MOUSEEVENTF_XUP, 1),
        (Button::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
        (Button::Forward, false) => (MOUSEEVENTF_XUP, 2),
    }
}

fn scan_code(Key(usage): Key) -> Option<u16> {
    // Windows scan-code set 1. Entries follow USB HID usages a-z, then 1-0.
    const LETTERS: [u16; 26] = [
        0x1e, 0x30, 0x2e, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1f, 0x14, 0x16, 0x2f, 0x11, 0x2d, 0x15, 0x2c,
    ];
    const MODIFIERS: [u16; 8] = [0x1d, 0x2a, 0x38, 0xe05b, 0xe01d, 0x36, 0xe038, 0xe05c];
    let scan = match usage {
        4..=29 => LETTERS[(usage - 4) as usize],
        30..=39 => usage - 28,
        40 => 0x1c,
        41 => 0x01,
        42 => 0x0e,
        43 => 0x0f,
        44 => 0x39,
        45 => 0x0c,
        46 => 0x0d,
        47 => 0x1a,
        48 => 0x1b,
        49 => 0x2b,
        51 => 0x27,
        52 => 0x28,
        53 => 0x29,
        54 => 0x33,
        55 => 0x34,
        56 => 0x35,
        57 => 0x3a,
        58..=67 => usage + 1,
        68 => 0x57,
        69 => 0x58,
        73 => 0xe052,
        74 => 0xe047,
        75 => 0xe049,
        76 => 0xe053,
        77 => 0xe04f,
        78 => 0xe051,
        79 => 0xe04d,
        80 => 0xe04b,
        81 => 0xe050,
        82 => 0xe048,
        224..=231 => MODIFIERS[(usage - 224) as usize],
        _ => return None,
    };
    Some(scan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_physical_keys_and_button_sides() {
        assert_eq!(scan_code(Key(4)), Some(0x1e));
        assert_eq!(scan_code(Key(224)), Some(0x1d));
        assert_eq!(scan_code(Key(228)), Some(0xe01d));
        assert_eq!(scan_code(Key(80)), Some(0xe04b));
        assert_eq!(scan_code(Key(0)), None);
        assert_eq!(
            button_message(Button::Left, true),
            (MOUSEEVENTF_LEFTDOWN, 0)
        );
        assert_eq!(
            button_message(Button::Right, true),
            (MOUSEEVENTF_RIGHTDOWN, 0)
        );
        assert_eq!(button_message(Button::Back, false), (MOUSEEVENTF_XUP, 1));
    }
}
