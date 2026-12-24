//! Native macOS input through Core Graphics event posting.
//!
//! The legacy path executes JXA through `osascript` and calls
//! `CGEventPost` from JavaScript. This module posts the same Core Graphics
//! events directly from Rust, keeping the pointer/button/key sequence in one
//! process and releasing held input on every error path.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::thread;
use std::time::Duration;

use objc2_core_foundation::CGPoint;

use crate::{MouseButton, ScrollDirection};

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
type CGEventTapLocation = u32;
type CGEventType = u32;
type CGMouseButton = u32;
type CGScrollEventUnit = u32;

const K_CG_HID_EVENT_TAP: CGEventTapLocation = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: CGEventType = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: CGEventType = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: CGEventType = 4;
const K_CG_EVENT_MOUSE_MOVED: CGEventType = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: CGEventType = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: CGEventType = 7;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: CGEventType = 27;
const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: CGEventType = 26;

const K_CG_MOUSE_BUTTON_LEFT: CGMouseButton = 0;
const K_CG_MOUSE_BUTTON_RIGHT: CGMouseButton = 1;
const K_CG_MOUSE_BUTTON_CENTER: CGMouseButton = 2;

const K_CG_SCROLL_EVENT_UNIT_LINE: CGScrollEventUnit = 1;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

const DRAG_STEPS: i32 = 8;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: *const c_void);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: CGEventType,
        mouse_cursor_position: CGPoint,
        mouse_button: CGMouseButton,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: CGScrollEventUnit,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(event: CGEventRef, length: usize, string: *const u16);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventPost(tap: CGEventTapLocation, event: CGEventRef);
}

struct Event(CGEventRef);

impl Drop for Event {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a Core Foundation object created by the
            // matching CGEventCreate* call and owned exclusively by this
            // wrapper.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn click_types(button: MouseButton) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
    match button {
        MouseButton::Left => (
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            K_CG_EVENT_LEFT_MOUSE_UP,
            K_CG_EVENT_LEFT_MOUSE_DRAGGED,
            K_CG_MOUSE_BUTTON_LEFT,
        ),
        MouseButton::Right => (
            K_CG_EVENT_RIGHT_MOUSE_DOWN,
            K_CG_EVENT_RIGHT_MOUSE_UP,
            K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
            K_CG_MOUSE_BUTTON_RIGHT,
        ),
        MouseButton::Middle => (
            K_CG_EVENT_OTHER_MOUSE_DOWN,
            K_CG_EVENT_OTHER_MOUSE_UP,
            K_CG_EVENT_OTHER_MOUSE_DRAGGED,
            K_CG_MOUSE_BUTTON_CENTER,
        ),
    }
}

fn mouse_event(kind: CGEventType, x: i32, y: i32, button: CGMouseButton) -> Result<Event, String> {
    // SAFETY: the FFI function accepts a null source and returns either null
    // or a +1 Core Graphics event owned by the returned wrapper.
    let raw = unsafe {
        CGEventCreateMouseEvent(
            std::ptr::null_mut(),
            kind,
            CGPoint::new(x as f64, y as f64),
            button,
        )
    };
    if raw.is_null() {
        return Err("Core Graphics could not create a mouse event".to_string());
    }
    Ok(Event(raw))
}

fn post_mouse(kind: CGEventType, x: i32, y: i32, button: CGMouseButton) -> Result<(), String> {
    let event = mouse_event(kind, x, y, button)?;
    // SAFETY: `event` is a valid CGEvent and the HID tap accepts posted input.
    unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
    Ok(())
}

/// Posts the release for a button that may have been pressed. If `release`
/// fails, the caller must report an uncertain input state.
struct ButtonGuard {
    active: bool,
    up_type: CGEventType,
    button: CGMouseButton,
    x: i32,
    y: i32,
}

impl ButtonGuard {
    fn new(up_type: CGEventType, button: CGMouseButton, x: i32, y: i32) -> Self {
        Self {
            active: true,
            up_type,
            button,
            x,
            y,
        }
    }

    fn release(&mut self) -> Result<(), String> {
        post_mouse(self.up_type, self.x, self.y, self.button)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for ButtonGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = post_mouse(self.up_type, self.x, self.y, self.button);
        }
    }
}

pub fn click(x: i32, y: i32, button: MouseButton, clicks: u32) -> Result<String, String> {
    if clicks == 0 {
        return Err("click count must be at least one".to_string());
    }
    let (down, up, _, code) = click_types(button);
    post_mouse(K_CG_EVENT_MOUSE_MOVED, x, y, 0)?;
    for click in 1..=clicks {
        post_mouse(down, x, y, code)?;
        let mut guard = ButtonGuard::new(up, code, x, y);
        thread::sleep(Duration::from_millis(20));
        guard.release()?;
        if click < clicks {
            thread::sleep(Duration::from_millis(50));
        }
    }
    Ok(format!("clicked {clicks} time(s) at {x},{y}"))
}

pub fn pointer_move(x: i32, y: i32) -> Result<String, String> {
    post_mouse(K_CG_EVENT_MOUSE_MOVED, x, y, 0)?;
    Ok(format!("moved to {x},{y}"))
}

/// Core Graphics wheel signs are inverted from the document words: a
/// positive vertical delta scrolls down, a positive horizontal delta scrolls
/// left.
fn wheel_deltas(direction: ScrollDirection) -> (i32, i32) {
    match direction {
        ScrollDirection::Up => (1, 0),
        ScrollDirection::Down => (-1, 0),
        ScrollDirection::Left => (0, 1),
        ScrollDirection::Right => (0, -1),
    }
}

pub fn scroll(x: i32, y: i32, direction: ScrollDirection, amount: i32) -> Result<String, String> {
    let (vertical, horizontal) = wheel_deltas(direction);
    post_mouse(K_CG_EVENT_MOUSE_MOVED, x, y, 0)?;
    for _ in 0..amount.max(0) {
        // SAFETY: the FFI function accepts a null source and returns either
        // null or a +1 Core Graphics event owned by the returned wrapper.
        let raw = unsafe {
            CGEventCreateScrollWheelEvent2(
                std::ptr::null_mut(),
                K_CG_SCROLL_EVENT_UNIT_LINE,
                2,
                vertical,
                horizontal,
                0,
            )
        };
        if raw.is_null() {
            return Err("Core Graphics could not create a scroll event".to_string());
        }
        let event = Event(raw);
        // SAFETY: `event` is a valid CGEvent and the HID tap accepts wheel
        // events.
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
    }
    Ok(format!("scrolled at {x},{y}"))
}

pub fn drag(from_x: i32, from_y: i32, to_x: i32, to_y: i32) -> Result<String, String> {
    drag_with_options(from_x, from_y, to_x, to_y, None, None)
}

/// Drag with optional total duration and intermediate motion steps. The
/// release guard covers every error path after the press.
pub fn drag_with_options(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    duration_ms: Option<u64>,
    steps: Option<u32>,
) -> Result<String, String> {
    let (down, up, dragged, code) = click_types(MouseButton::Left);
    post_mouse(K_CG_EVENT_MOUSE_MOVED, from_x, from_y, 0)?;
    post_mouse(down, from_x, from_y, code)?;
    let mut guard = ButtonGuard::new(up, code, to_x, to_y);
    let steps = steps
        .unwrap_or(if duration_ms.is_some() {
            12
        } else {
            DRAG_STEPS as u32
        })
        .clamp(1, crate::types::MAX_DRAG_STEPS) as i32;
    let initial = if duration_ms.is_some() {
        Duration::ZERO
    } else {
        Duration::from_millis(50)
    };
    let per_step = duration_ms
        .map(|ms| {
            Duration::from_millis(
                ms.min(crate::types::MAX_DRAG_DURATION_MS) / u64::from(steps as u32),
            )
        })
        .unwrap_or_else(|| Duration::from_millis(10));
    if !initial.is_zero() {
        thread::sleep(initial);
    }
    for step in 1..=steps {
        let x = from_x + ((to_x - from_x) * step / steps);
        let y = from_y + ((to_y - from_y) * step / steps);
        post_mouse(dragged, x, y, code)?;
        if !per_step.is_zero() {
            thread::sleep(per_step);
        }
    }
    guard.release()?;
    Ok(format!("dragged from {from_x},{from_y} to {to_x},{to_y}"))
}

fn post_keyboard(
    key_code: u16,
    key_down: bool,
    flags: u64,
    unicode: Option<&[u16]>,
) -> Result<(), String> {
    // SAFETY: the FFI function accepts a null source and returns either null
    // or a +1 Core Graphics event owned by the returned wrapper.
    let raw = unsafe { CGEventCreateKeyboardEvent(std::ptr::null_mut(), key_code, key_down) };
    if raw.is_null() {
        return Err("Core Graphics could not create a keyboard event".to_string());
    }
    let event = Event(raw);
    // SAFETY: `event` is valid and flags are a plain bitmask.
    unsafe { CGEventSetFlags(event.0, flags) };
    if let Some(units) = unicode {
        if !units.is_empty() {
            // SAFETY: `units` lives for the call and the length matches its
            // UTF-16 element count.
            unsafe { CGEventKeyboardSetUnicodeString(event.0, units.len(), units.as_ptr()) };
        }
    }
    // SAFETY: `event` is a valid CGEvent and the HID tap accepts keyboard
    // events.
    unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
    Ok(())
}

const MAX_UNITS_PER_EVENT: usize = 20;

/// Split text into UTF-16 keyboard payloads without cutting a surrogate pair
/// across two events. A split pair would deliver neither character: macOS
/// receives an unpaired high or low surrogate.
fn unicode_event_chunks(text: &str) -> Vec<Vec<u16>> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let mut end = (start + MAX_UNITS_PER_EVENT).min(units.len());
        if end < units.len()
            && end > start
            && (0xD800..=0xDBFF).contains(&units[end - 1])
            && (0xDC00..=0xDFFF).contains(&units[end])
        {
            end -= 1;
        }
        chunks.push(units[start..end].to_vec());
        start = end;
    }
    chunks
}

pub fn type_text(text: &str) -> Result<String, String> {
    type_text_with_options(text, false, None)
}

/// Type text, optionally selecting existing content first and delaying
/// between typed characters.
pub fn type_text_with_options(
    text: &str,
    replace: bool,
    interval_ms: Option<u64>,
) -> Result<String, String> {
    if replace {
        key_press(&["cmd".to_string(), "a".to_string()])?;
        if text.is_empty() {
            key_press(&["backspace".to_string()])?;
            return Ok("replaced the text".to_string());
        }
    } else if text.is_empty() {
        return Ok("typed the text".to_string());
    }
    let interval = Duration::from_millis(
        interval_ms
            .unwrap_or(0)
            .min(crate::types::MAX_TYPE_INTERVAL_MS),
    );
    if interval.is_zero() {
        for chunk in unicode_event_chunks(text) {
            post_keyboard(0, true, 0, Some(&chunk))?;
            post_keyboard(0, false, 0, Some(&chunk))?;
        }
    } else {
        for ch in text.chars() {
            let mut units = [0u16; 2];
            let encoded = ch.encode_utf16(&mut units);
            post_keyboard(0, true, 0, Some(encoded))?;
            post_keyboard(0, false, 0, Some(encoded))?;
            thread::sleep(interval);
        }
    }
    Ok("typed the text".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Modifier {
    Command,
    Shift,
    Option,
    Control,
}

impl Modifier {
    fn key_code(self) -> u16 {
        match self {
            Self::Command => 55,
            Self::Shift => 56,
            Self::Option => 58,
            Self::Control => 59,
        }
    }

    fn flag(self) -> u64 {
        match self {
            Self::Command => K_CG_EVENT_FLAG_MASK_COMMAND,
            Self::Shift => K_CG_EVENT_FLAG_MASK_SHIFT,
            Self::Option => K_CG_EVENT_FLAG_MASK_ALTERNATE,
            Self::Control => K_CG_EVENT_FLAG_MASK_CONTROL,
        }
    }
}

fn resolve_modifier(name: &str) -> Option<Modifier> {
    let canonical = crate::canonical_key(name).to_ascii_lowercase();
    match canonical.as_str() {
        "cmd" | "command" => Some(Modifier::Command),
        "shift" => Some(Modifier::Shift),
        "option" | "alt" => Some(Modifier::Option),
        "ctrl" | "control" => Some(Modifier::Control),
        _ => None,
    }
}

/// US-layout virtual key codes for printable shortcuts and named keys.
fn resolve_key_code(name: &str) -> Option<u16> {
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "return" | "enter" => 36,
        "tab" => 48,
        "space" | " " => 49,
        "backspace" | "delete" => 51,
        "escape" | "esc" => 53,
        "home" => 115,
        "pageup" | "page_up" => 116,
        "end" => 119,
        "pagedown" | "page_down" => 121,
        "left" | "arrowleft" | "arrow_left" => 123,
        "right" | "arrowright" | "arrow_right" => 124,
        "down" | "arrowdown" | "arrow_down" => 125,
        "up" | "arrowup" | "arrow_up" => 126,
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "=" => 24,
        "9" => 25,
        "7" => 26,
        "-" => 27,
        "8" => 28,
        "0" => 29,
        "]" => 30,
        "o" => 31,
        "u" => 32,
        "[" => 33,
        "i" => 34,
        "p" => 35,
        "l" => 37,
        "j" => 38,
        "'" => 39,
        "k" => 40,
        ";" => 41,
        "\\" => 42,
        "," => 43,
        "/" => 44,
        "n" => 45,
        "m" => 46,
        "." => 47,
        "`" => 50,
        _ => return None,
    };
    Some(code)
}

fn plan_key_chord(keys: &[String]) -> Result<(Vec<Modifier>, u16), String> {
    if keys.is_empty() {
        return Err("a key press with no keys".to_string());
    }
    let mut modifiers: Vec<Modifier> = Vec::new();
    let mut primary: Option<u16> = None;
    for key in keys {
        if let Some(modifier) = resolve_modifier(key) {
            if !modifiers.contains(&modifier) {
                modifiers.push(modifier);
            }
            continue;
        }
        let code = resolve_key_code(key)
            .ok_or_else(|| format!("unknown macOS key {key:?} for native input"))?;
        if primary.is_some() {
            return Err("native macOS key press supports one non-modifier key".to_string());
        }
        primary = Some(code);
    }
    let primary = primary.ok_or_else(|| "a chord needs a non-modifier key".to_string())?;
    Ok((modifiers, primary))
}

pub fn key_press(keys: &[String]) -> Result<String, String> {
    let (modifiers, primary) = plan_key_chord(keys)?;

    let mut flags = 0u64;
    let mut pressed: Vec<Modifier> = Vec::new();
    for modifier in &modifiers {
        flags |= modifier.flag();
        if let Err(error) = post_keyboard(modifier.key_code(), true, flags, None) {
            let release_error = release_modifiers(&pressed, &mut flags);
            return Err(match release_error {
                Some(release) => format!("{error}; modifier release failed: {release}"),
                None => error,
            });
        }
        pressed.push(*modifier);
    }
    let result = (|| -> Result<(), String> {
        thread::sleep(Duration::from_millis(10));
        post_keyboard(primary, true, flags, None)?;
        post_keyboard(primary, false, flags, None)
    })();
    let release_error = release_modifiers(&pressed, &mut flags);
    result?;
    if let Some(error) = release_error {
        return Err(format!("key pressed but modifier release failed: {error}"));
    }
    Ok(format!("pressed {}", keys.join("+")))
}

fn release_modifiers(modifiers: &[Modifier], flags: &mut u64) -> Option<String> {
    let mut error = None;
    for modifier in modifiers.iter().rev() {
        *flags &= !modifier.flag();
        if let Err(failed) = post_keyboard(modifier.key_code(), false, *flags, None) {
            error.get_or_insert(failed);
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_shortcuts_map_to_us_virtual_key_codes() {
        assert_eq!(resolve_key_code("c"), Some(8));
        assert_eq!(resolve_key_code("v"), Some(9));
        assert_eq!(resolve_key_code("Return"), Some(36));
        assert_eq!(resolve_key_code("ESC"), Some(53));
        assert_eq!(resolve_key_code("not-a-key"), None);
    }

    #[test]
    fn modifiers_map_to_their_platform_flags_and_codes() {
        assert_eq!(resolve_modifier("cmd"), Some(Modifier::Command));
        assert_eq!(resolve_modifier("alt"), Some(Modifier::Option));
        assert_eq!(Modifier::Command.key_code(), 55);
        assert_eq!(Modifier::Command.flag(), K_CG_EVENT_FLAG_MASK_COMMAND);
        assert_eq!(resolve_modifier("meta-but-not-shortcut"), None);
    }

    #[test]
    fn a_chord_is_validated_before_any_event_is_posted() {
        let invalid = voca(["cmd", "not-a-key"]);
        assert!(key_press(&invalid).is_err());
        let modifiers_only = vec!["cmd".to_string(), "shift".to_string()];
        assert!(key_press(&modifiers_only).is_err());
    }

    fn voca<const N: usize>(items: [&str; N]) -> Vec<String> {
        items.into_iter().map(str::to_string).collect()
    }

    #[test]
    fn wheel_deltas_match_core_graphics_signs() {
        assert_eq!(wheel_deltas(ScrollDirection::Up), (1, 0));
        assert_eq!(wheel_deltas(ScrollDirection::Down), (-1, 0));
        assert_eq!(wheel_deltas(ScrollDirection::Left), (0, 1));
        assert_eq!(wheel_deltas(ScrollDirection::Right), (0, -1));
    }

    #[test]
    fn unicode_chunks_never_split_a_surrogate_pair() {
        for text in [
            "",
            "short",
            &"a".repeat(20),
            &format!("{}😀{}", "a".repeat(19), "b".repeat(5)),
            &"😀".repeat(25),
        ] {
            let chunks = unicode_event_chunks(text);
            assert!(chunks
                .iter()
                .all(|chunk| chunk.len() <= MAX_UNITS_PER_EVENT));
            for chunk in &chunks {
                assert!(
                    !(0xD800..=0xDBFF).contains(&chunk[chunk.len() - 1]),
                    "chunk ends in an unpaired high surrogate: {chunk:?}"
                );
            }
            let units: Vec<u16> = chunks.iter().flatten().copied().collect();
            assert_eq!(String::from_utf16(&units).unwrap(), text);
        }
    }

    #[test]
    fn key_chord_planning_resolves_modifiers_and_rejects_ambiguous_chords() {
        let (modifiers, primary) = plan_key_chord(&voca(["cmd", "shift", "s"])).unwrap();
        assert_eq!(modifiers, vec![Modifier::Command, Modifier::Shift]);
        assert_eq!(primary, resolve_key_code("s").unwrap());

        let (modifiers, _) = plan_key_chord(&voca(["cmd", "command", "c"])).unwrap();
        assert_eq!(modifiers, vec![Modifier::Command]);

        assert!(plan_key_chord(&[]).is_err());
        assert!(plan_key_chord(&voca(["cmd", "shift"])).is_err());
        assert!(plan_key_chord(&voca(["a", "b"])).is_err());
        assert!(plan_key_chord(&voca(["cmd", "not-a-key"])).is_err());
    }

    #[test]
    fn mouse_buttons_map_to_distinct_down_up_and_drag_events() {
        let left = click_types(MouseButton::Left);
        let right = click_types(MouseButton::Right);
        let middle = click_types(MouseButton::Middle);
        assert_eq!(
            (left.0, left.1, left.2, left.3),
            (
                K_CG_EVENT_LEFT_MOUSE_DOWN,
                K_CG_EVENT_LEFT_MOUSE_UP,
                K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_LEFT
            )
        );
        assert_eq!(
            (right.0, right.1, right.2, right.3),
            (
                K_CG_EVENT_RIGHT_MOUSE_DOWN,
                K_CG_EVENT_RIGHT_MOUSE_UP,
                K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_RIGHT
            )
        );
        assert_eq!(
            (middle.0, middle.1, middle.2, middle.3),
            (
                K_CG_EVENT_OTHER_MOUSE_DOWN,
                K_CG_EVENT_OTHER_MOUSE_UP,
                K_CG_EVENT_OTHER_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_CENTER
            )
        );
    }
}
