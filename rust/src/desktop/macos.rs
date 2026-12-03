// SPDX-License-Identifier: MIT

pub mod app;

use std::io;

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::runloop::CFRunLoop;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};
use core_graphics::geometry::CGPoint;

use crate::drag_route::{DESTINATION_CLEANUP_MARKER, DESTINATION_START_MARKER, NativeAction};
use crate::input::{Button, Input, Key, Screen};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
}

pub fn input_permissions(request: bool) -> (bool, bool) {
    // Apple owns the global key. The options dictionary stays alive for the FFI call.
    let accessibility = unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::from(request))]);
        AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) != 0
    };
    // Asking here only opens the macOS authorization prompt for this app.
    let monitoring = unsafe {
        if request {
            CGRequestListenEventAccess()
        } else {
            CGPreflightListenEventAccess()
        }
    };
    (accessibility, monitoring)
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Captured {
    Input {
        event: Input,
        x: i32,
        y: i32,
        source_pid: u32,
        tag: u64,
        number: i32,
        now_ns: u64,
    },
    DestinationAvailable(bool),
    AnnotatedDown {
        tag: u64,
        source: u32,
        target: u32,
        window: u32,
    },
    AnnotatedBalance {
        generation: u32,
        target: u32,
        window: u32,
    },
    Disabled,
}

pub fn uptime_ms() -> u64 {
    uptime_ns() / 1_000_000
}

fn uptime_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_UPTIME_RAW has the same origin as AppKit's system uptime.
    unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

pub fn place_cursor(x: i32, y: i32) -> io::Result<()> {
    CGDisplay::warp_mouse_cursor_position(CGPoint::new(x.into(), y.into()))
        .map_err(|error| io::Error::other(format!("Core Graphics cursor warp failed ({error})")))
}

pub fn screen() -> io::Result<Screen> {
    let bounds = CGDisplay::main().bounds();
    Screen::new(bounds.size.width as u32, bounds.size.height as u32)
        .ok_or_else(|| io::Error::other("invalid Mac primary screen bounds"))
}

/// Runs the event tap on this thread until its run loop stops. The callback
/// needs to return immediately; it must not wait for network I/O.
pub fn run_capture(
    with_destination: bool,
    handle: impl Fn(Captured) -> NativeAction,
) -> io::Result<()> {
    use CGEventType::*;
    if !with_destination {
        return capture_hid(&handle);
    }
    // The HID callback sees the source. This additional tap sees the actual
    // destination chosen by WindowServer after the tagged event is routed.
    CGEventTap::with_enabled(
        CGEventTapLocation::AnnotatedSession,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        vec![LeftMouseDown, LeftMouseUp],
        |_proxy, kind, event| {
            if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
                handle(Captured::DestinationAvailable(false));
                return CallbackResult::Keep;
            }
            let field = |key| event.get_integer_value_field(key);
            let tag = field(EventField::EVENT_SOURCE_USER_DATA) as u64;
            let action = match (kind, (tag >> 32) as u32) {
                (LeftMouseDown, DESTINATION_START_MARKER) => Some(Captured::AnnotatedDown {
                    tag, source: field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID) as u32,
                    target: field(EventField::EVENT_TARGET_UNIX_PROCESS_ID) as u32,
                    window: field(EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT) as u32,
                }),
                (LeftMouseUp, DESTINATION_CLEANUP_MARKER) => Some(Captured::AnnotatedBalance {
                    generation: tag as u32, target: field(EventField::EVENT_TARGET_UNIX_PROCESS_ID) as u32,
                    window: field(EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT) as u32,
                }),
                _ => None,
            };
            if action.is_some_and(|action| handle(action) == NativeAction::Suppress) {
                CallbackResult::Drop
            } else {
                CallbackResult::Keep
            }
        },
        || {
            handle(Captured::DestinationAvailable(true));
            capture_hid(&handle)
        },
    ).map_err(|()| io::Error::new(io::ErrorKind::PermissionDenied, "macOS refused the destination event tap"))?
}

fn capture_hid(handle: &impl Fn(Captured) -> NativeAction) -> io::Result<()> {
    use CGEventType::*;
    CGEventTap::with_enabled(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        vec![
            MouseMoved,
            LeftMouseDragged,
            RightMouseDragged,
            OtherMouseDragged,
            LeftMouseDown,
            LeftMouseUp,
            RightMouseDown,
            RightMouseUp,
            OtherMouseDown,
            OtherMouseUp,
            ScrollWheel,
            KeyDown,
            KeyUp,
            FlagsChanged,
        ],
        |_proxy, kind, event| {
            if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
                handle(Captured::Disabled);
                CFRunLoop::get_current().stop();
                return CallbackResult::Keep;
            }
            let Some(input) = convert(kind, event) else {
                return CallbackResult::Keep;
            };
            let point = event.location();
            match handle(Captured::Input {
                event: input,
                x: point.x as i32,
                y: point.y as i32,
                source_pid: event.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID)
                    as u32,
                tag: event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) as u64,
                number: event.get_integer_value_field(EventField::MOUSE_EVENT_NUMBER) as i32,
                now_ns: uptime_ns(),
            }) {
                NativeAction::Deliver => CallbackResult::Keep,
                NativeAction::Suppress => CallbackResult::Drop,
                NativeAction::Hover => {
                    event.set_type(MouseMoved);
                    CallbackResult::Keep
                }
                NativeAction::Drag(number) => {
                    event.set_type(LeftMouseDragged);
                    event
                        .set_integer_value_field(EventField::MOUSE_EVENT_NUMBER, i64::from(number));
                    CallbackResult::Keep
                }
                NativeAction::BalanceRelease(generation) => {
                    let tag = (u64::from(DESTINATION_CLEANUP_MARKER) << 32) | u64::from(generation);
                    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, tag as i64);
                    CallbackResult::Keep
                }
            }
        },
        CFRunLoop::run_current,
    )
    .map_err(|()| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "macOS refused input capture",
        )
    })
}

fn convert(kind: CGEventType, event: &CGEvent) -> Option<Input> {
    use CGEventType::*;
    let value = |field| event.get_integer_value_field(field);
    let delta = |field| value(field).clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    let mouse = |button, down| Some(Input::Button { button, down });
    match kind {
        MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => {
            Some(Input::Move {
                dx: delta(EventField::MOUSE_EVENT_DELTA_X).into(),
                dy: delta(EventField::MOUSE_EVENT_DELTA_Y).into(),
            })
        }
        LeftMouseDown | LeftMouseUp => mouse(Button::Left, matches!(kind, LeftMouseDown)),
        RightMouseDown | RightMouseUp => mouse(Button::Right, matches!(kind, RightMouseDown)),
        OtherMouseDown | OtherMouseUp => {
            let button = match value(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
                2 => Button::Middle,
                3 => Button::Back,
                4 => Button::Forward,
                _ => return None,
            };
            mouse(button, matches!(kind, OtherMouseDown))
        }
        ScrollWheel => Some(Input::Scroll {
            x: delta(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
            y: delta(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
        }),
        KeyDown | KeyUp => Some(Input::Key {
            key: physical_key(value(EventField::KEYBOARD_EVENT_KEYCODE))?,
            down: matches!(kind, KeyDown),
        }),
        FlagsChanged => {
            let key = physical_key(value(EventField::KEYBOARD_EVENT_KEYCODE))?;
            let mask = modifier_mask(key)?;
            Some(Input::Key {
                key,
                down: event.get_flags().bits() & mask != 0,
            })
        }
        _ => None,
    }
}

fn physical_key(code: i64) -> Option<Key> {
    // Carbon ANSI virtual key codes indexed by USB HID usages a-z and 1-0.
    const LETTERS: [i64; 26] = [
        0, 11, 8, 2, 14, 3, 5, 4, 34, 38, 40, 37, 46, 45, 31, 35, 12, 15, 1, 17, 32, 9, 13, 7, 16,
        6,
    ];
    const NUMBERS: [i64; 10] = [18, 19, 20, 21, 23, 22, 26, 28, 25, 29];
    const MODIFIERS: [i64; 8] = [59, 56, 58, 55, 62, 60, 61, 54];
    if let Some(i) = LETTERS.iter().position(|key| *key == code) {
        return Some(Key(4 + i as u16));
    }
    if let Some(i) = NUMBERS.iter().position(|key| *key == code) {
        return Some(Key(30 + i as u16));
    }
    if let Some(i) = MODIFIERS.iter().position(|key| *key == code) {
        return Some(Key(224 + i as u16));
    }
    Some(Key(match code {
        36 => 40,
        53 => 41,
        51 => 42,
        48 => 43,
        49 => 44,
        27 => 45,
        24 => 46,
        33 => 47,
        30 => 48,
        42 => 49,
        41 => 51,
        39 => 52,
        50 => 53,
        43 => 54,
        47 => 55,
        44 => 56,
        122 => 58,
        120 => 59,
        99 => 60,
        118 => 61,
        96 => 62,
        97 => 63,
        98 => 64,
        100 => 65,
        101 => 66,
        109 => 67,
        103 => 68,
        111 => 69,
        115 => 74,
        116 => 75,
        117 => 76,
        119 => 77,
        121 => 78,
        124 => 79,
        123 => 80,
        125 => 81,
        126 => 82,
        _ => return None,
    }))
}

fn modifier_mask(Key(usage): Key) -> Option<u64> {
    // AppKit's NX_* device masks distinguish the two sides of a modifier.
    const MODIFIERS: [u64; 8] = [0x1, 0x2, 0x20, 0x8, 0x2000, 0x4, 0x40, 0x10];
    match usage {
        224..=231 => Some(MODIFIERS[(usage - 224) as usize]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_physical_modifier_side_and_ansi_position() {
        assert_eq!(physical_key(0), Some(Key(4)));
        assert_eq!(physical_key(59), Some(Key(224)));
        assert_eq!(physical_key(62), Some(Key(228)));
        assert_ne!(modifier_mask(Key(224)), modifier_mask(Key(228)));
        assert_eq!(physical_key(123), Some(Key(80)));
        assert_eq!(physical_key(-1), None);
    }
}
