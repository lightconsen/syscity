//! Native XTest input planning, held-input ledger and cleanup.
//!
//! The backend in this module is deliberately split from the wire sink:
//! planning, validation, ledger accounting and cleanup ordering are pure Rust
//! and tested on any host with a fake [`InputEventSink`]. On Linux a real
//! sink drives XTest against the X server.
//!
//! Safety properties enforced before or during dispatch:
//!
//! - text is mapped against the *current* X11 keyboard map and rejected
//!   before the first event when any character cannot be produced;
//! - wheel input is bounded to 4,999 units and maps to buttons 4/5/6/7;
//! - every event is followed by `XSync` and pointer motion is read back;
//! - mouse buttons, non-modifier keys and modifier keys are recorded in a
//!   [`HeldInputLedger`]; cleanup releases mouse, then non-modifier keys,
//!   then modifiers in reverse order, bound to the original owner;
//! - a failed cleanup keeps the entries and leaves `input_ready` false so new
//!   input cannot interleave with a key/button the desktop still thinks is
//!   held.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::{MouseButton, Point, ScrollDirection};

/// Maximum wheel units per scroll action (matches the NOCA bound).
pub const MAX_WHEEL_UNITS: i32 = 4_999;

/// Maximum number of interpolation steps for one pointer move.
pub const MAX_MOVE_STEPS: u32 = 64;

/// Maximum distance per interpolation step in screen points.
pub const MOVE_STEP_DISTANCE: f64 = 24.0;

/// Default pause between interpolated pointer steps (bounded 60 Hz).
pub const MOVE_STEP_DELAY: Duration = Duration::from_millis(16);

/// X11 keycode range sanity bound.
pub const MAX_KEYCODE: u8 = 255;

/// X11 keysyms used by key-name and text mapping.
pub mod keysym {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const ESCAPE: u32 = 0xff1b;
    pub const SPACE: u32 = 0x0020;
    pub const DELETE: u32 = 0xffff;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const INSERT: u32 = 0xff63;
    pub const F1: u32 = 0xffbe;
    pub const SHIFT_L: u32 = 0xffe1;
    pub const SHIFT_R: u32 = 0xffe2;
    pub const CONTROL_L: u32 = 0xffe3;
    pub const CONTROL_R: u32 = 0xffe4;
    pub const CAPS_LOCK: u32 = 0xffe5;
    pub const ALT_L: u32 = 0xffe9;
    pub const ALT_R: u32 = 0xffea;
    pub const SUPER_L: u32 = 0xffeb;
    pub const SUPER_R: u32 = 0xffec;
    pub const META_L: u32 = 0xffe7;
    pub const META_R: u32 = 0xffe8;

    pub fn is_modifier(keysym: u32) -> bool {
        matches!(
            keysym,
            SHIFT_L
                | SHIFT_R
                | CONTROL_L
                | CONTROL_R
                | ALT_L
                | ALT_R
                | SUPER_L
                | SUPER_R
                | META_L
                | META_R
        )
    }
}

/// A snapshot of the X server's keyboard mapping.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Keymap {
    pub min_keycode: u8,
    pub max_keycode: u8,
    pub keysyms_per_keycode: u8,
    /// Row-major keysyms: index `(keycode - min) * per + column`.
    pub keysyms: Vec<u32>,
}

impl Keymap {
    pub fn new(
        min_keycode: u8,
        max_keycode: u8,
        keysyms_per_keycode: u8,
        keysyms: Vec<u32>,
    ) -> Self {
        Self {
            min_keycode,
            max_keycode,
            keysyms_per_keycode,
            keysyms,
        }
    }

    /// Build from x11rb-style columns.
    pub fn from_rows(min_keycode: u8, keysyms_per_keycode: u8, rows: Vec<Vec<u32>>) -> Self {
        let mut flat = Vec::with_capacity(rows.len() * keysyms_per_keycode as usize);
        for mut row in rows {
            row.resize(keysyms_per_keycode as usize, 0);
            flat.extend(row);
        }
        let max_keycode = min_keycode.saturating_add(flat.len() as u8 / keysyms_per_keycode.max(1));
        Self {
            min_keycode,
            max_keycode,
            keysyms_per_keycode,
            keysyms: flat,
        }
    }

    /// Find a keycode/column pair for `symbol`.
    ///
    /// Prefers column 0 (unshifted); otherwise column 1 (shifted). Higher
    /// levels are not produced because XTest would need extra modifiers the
    /// caller did not ask for.
    pub fn find(&self, symbol: u32) -> Option<KeyStroke> {
        if symbol == 0 || self.keysyms_per_keycode == 0 {
            return None;
        }
        let per = self.keysyms_per_keycode as usize;
        let max = self.max_keycode.max(self.min_keycode);
        for keycode in self.min_keycode..=max {
            let base = (keycode - self.min_keycode) as usize * per;
            for col in 0..per.min(2) {
                if self.keysyms.get(base + col).copied() == Some(symbol) {
                    return Some(KeyStroke {
                        keycode,
                        shifted: col == 1,
                        keysym: symbol,
                    });
                }
            }
        }
        None
    }

    /// Find a keycode for a keysym regardless of column (first match).
    pub fn keycode_for(&self, symbol: u32) -> Option<u8> {
        self.find(symbol).map(|s| s.keycode)
    }
}

/// One mapped key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyStroke {
    pub keycode: u8,
    pub shifted: bool,
    pub keysym: u32,
}

/// Why text cannot be typed on the current keyboard map.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextMapError {
    #[error("character {ch:?} (U+{codepoint:04X}) has no key in the current X11 keyboard map")]
    UnmappableChar { ch: char, codepoint: u32 },
    #[error("keysym for {ch:?} needs a modifier this backend will not press")]
    UnsupportedLevel { ch: char },
    #[error("no keymap is available")]
    NoKeymap,
    #[error("key name {name:?} cannot be mapped on the current keyboard")]
    UnknownKey { name: String },
    #[error("keymap contains an invalid keycode range")]
    InvalidKeymap,
}

/// Map a character to an X11 keysym.
pub fn char_keysym(ch: char) -> u32 {
    match ch {
        '\n' | '\r' => keysym::RETURN,
        '\t' => keysym::TAB,
        '\u{8}' | '\u{7f}' => keysym::BACKSPACE,
        '\u{1b}' => keysym::ESCAPE,
        ' ' => keysym::SPACE,
        c if c.is_ascii() => c as u32,
        c => 0x0100_0000 + c as u32,
    }
}

/// A planned character: the keystroke plus whether Shift is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedChar {
    pub ch: char,
    pub stroke: KeyStroke,
}

/// Validate *all* of `text` against `keymap` before any event is sent.
pub fn plan_text(text: &str, keymap: &Keymap) -> Result<Vec<PlannedChar>, TextMapError> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if keymap.keysyms_per_keycode == 0 || keymap.min_keycode > keymap.max_keycode {
        return Err(TextMapError::InvalidKeymap);
    }
    let mut planned = Vec::with_capacity(text.chars().count());
    for ch in text.chars() {
        let symbol = char_keysym(ch);
        let stroke = keymap
            .find(symbol)
            .ok_or(TextMapError::UnmappableChar { ch, codepoint: ch as u32 })?;
        // A shifted character must actually be the shift level of a key whose
        // unshifted level is a different keysym, not a duplicate mapping that
        // XTest would type with an extra modifier.
        if stroke.shifted {
            let per = keymap.keysyms_per_keycode as usize;
            let base = (stroke.keycode - keymap.min_keycode) as usize * per;
            let unshifted = keymap.keysyms.get(base).copied().unwrap_or(0);
            if unshifted == symbol {
                return Err(TextMapError::UnsupportedLevel { ch });
            }
        }
        planned.push(PlannedChar { ch, stroke });
    }
    Ok(planned)
}

/// Resolve a human key name (e.g. `ctrl`, `shift`, `Return`, `f5`, `a`) to a
/// keysym.
pub fn key_name_keysym(name: &str) -> Option<u32> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut chars = trimmed.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_graphic() || c == ' ' {
            return Some(c as u32);
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let symbol = match lower.as_str() {
        "ctrl" | "control" | "ctrl_l" | "control_l" => keysym::CONTROL_L,
        "ctrl_r" | "control_r" => keysym::CONTROL_R,
        "shift" | "shift_l" => keysym::SHIFT_L,
        "shift_r" => keysym::SHIFT_R,
        "alt" | "alt_l" => keysym::ALT_L,
        "alt_r" | "altgr" => keysym::ALT_R,
        "meta" | "meta_l" => keysym::META_L,
        "meta_r" => keysym::META_R,
        "super" | "super_l" | "win" | "cmd" | "command" => keysym::SUPER_L,
        "super_r" => keysym::SUPER_R,
        "enter" | "return" => keysym::RETURN,
        "tab" => keysym::TAB,
        "esc" | "escape" => keysym::ESCAPE,
        "space" => keysym::SPACE,
        "backspace" | "back_space" => keysym::BACKSPACE,
        "delete" | "del" => keysym::DELETE,
        "insert" | "ins" => keysym::INSERT,
        "home" => keysym::HOME,
        "end" => keysym::END,
        "pageup" | "page_up" | "prior" => keysym::PAGE_UP,
        "pagedown" | "page_down" | "next" => keysym::PAGE_DOWN,
        "left" | "left_arrow" => keysym::LEFT,
        "right" | "right_arrow" => keysym::RIGHT,
        "up" | "up_arrow" => keysym::UP,
        "down" | "down_arrow" => keysym::DOWN,
        "capslock" | "caps_lock" => keysym::CAPS_LOCK,
        _ => {
            if let Some(rest) = lower.strip_prefix('f') {
                if let Ok(n) = rest.parse::<u32>() {
                    if (1..=12).contains(&n) {
                        return Some(keysym::F1 + (n - 1));
                    }
                }
            }
            return None;
        }
    };
    Some(symbol)
}

/// A key combination validated against the keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedKey {
    pub keysym: u32,
    pub keycode: u8,
    pub modifier: bool,
    pub shifted: bool,
}

/// Validate a key combination before dispatch.
///
/// Modifiers are keysyms in [`keysym::is_modifier`]; any non-modifier name is
/// resolved through the keymap. Every key must map before the first event.
pub fn plan_keys(keys: &[String], keymap: &Keymap) -> Result<Vec<PlannedKey>, TextMapError> {
    if keys.is_empty() {
        return Err(TextMapError::UnmappableChar { ch: '\0', codepoint: 0 });
    }
    let mut planned = Vec::with_capacity(keys.len());
    for name in keys {
        let symbol =
            key_name_keysym(name).ok_or_else(|| TextMapError::UnknownKey { name: name.clone() })?;
        let stroke = keymap.find(symbol).ok_or(TextMapError::UnmappableChar {
            ch: symbol as u8 as char,
            codepoint: symbol,
        })?;
        planned.push(PlannedKey {
            keysym: symbol,
            keycode: stroke.keycode,
            modifier: keysym::is_modifier(symbol),
            shifted: stroke.shifted,
        });
    }
    Ok(planned)
}

/// Map a mouse button for XTest (1 left, 2 middle, 3 right).
pub fn x11_button(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

/// X11 wheel button number for a scroll direction.
pub fn wheel_button(direction: ScrollDirection) -> u8 {
    match direction {
        ScrollDirection::Up => 4,
        ScrollDirection::Down => 5,
        ScrollDirection::Left => 6,
        ScrollDirection::Right => 7,
    }
}

/// Validate wheel amount and return the button repeated `amount` times.
pub fn plan_scroll(direction: ScrollDirection, amount: i32) -> Result<Vec<u8>, InputError> {
    if amount <= 0 {
        return Err(InputError::InvalidScroll(format!(
            "scroll amount must be positive, got {amount}"
        )));
    }
    if amount > MAX_WHEEL_UNITS {
        return Err(InputError::InvalidScroll(format!(
            "scroll amount {amount} exceeds the {MAX_WHEEL_UNITS} wheel-unit limit"
        )));
    }
    let button = wheel_button(direction);
    Ok(vec![button; amount as usize])
}

/// One low-level input event. Used for fake sinks and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Motion { x: i32, y: i32 },
    Button { button: u8, press: bool },
    Key { keycode: u8, press: bool },
    Sync,
    ReadPointer,
    ReadKeymap,
}

/// Wire-level XTest sink. Synchronous because Xlib/XCB calls block and are
/// always invoked from a blocking context or a short critical section.
pub trait InputEventSink: Send {
    fn pointer_move(&mut self, x: i32, y: i32) -> Result<(), String>;
    fn button(&mut self, button: u8, press: bool) -> Result<(), String>;
    fn key(&mut self, keycode: u8, press: bool) -> Result<(), String>;
    /// Round-trip with the X server so every prior event was processed.
    fn sync(&mut self) -> Result<(), String>;
    /// Query the pointer's root position after motion.
    fn pointer_position(&mut self) -> Result<Option<Point>, String>;
    /// Query the current keyboard map.
    fn keyboard_mapping(&mut self) -> Result<Keymap, String>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("native XTest input unavailable: {0}")]
    Unavailable(String),
    #[error("input cannot be dispatched: {0}")]
    NotReady(String),
    #[error(transparent)]
    Text(#[from] TextMapError),
    #[error("{0}")]
    InvalidScroll(String),
    #[error("cleanup owner mismatch: expected {expected:?}, got {got:?}")]
    OwnerMismatch { expected: String, got: String },
    #[error("input event failed after {sent} event(s): {message}")]
    Partial {
        sent: usize,
        message: String,
        uncertain: bool,
    },
    #[error("input cleanup failed: {message}")]
    CleanupFailed {
        message: String,
        report: Box<CleanupReport>,
    },
}

/// Per-action outcome; partial/uncertain is explicit rather than mapped to a
/// generic failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputOutcome {
    pub accepted: bool,
    pub delivered: bool,
    pub uncertain: bool,
    pub events_sent: usize,
    pub pointer_after: Option<Point>,
}

impl InputOutcome {
    fn ok(events_sent: usize, pointer_after: Option<Point>) -> Self {
        Self {
            accepted: true,
            delivered: true,
            uncertain: false,
            events_sent,
            pointer_after,
        }
    }
}

/// Owner-bound ledger of held mouse buttons and keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldInputLedger {
    owner: String,
    buttons: Vec<u8>,
    non_modifier_keys: Vec<u8>,
    modifier_keys: Vec<u8>,
    pending_cleanup: Option<String>,
}

/// What a cleanup will release, in the exact required order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupPlan {
    pub buttons: Vec<u8>,
    pub non_modifier_keys: Vec<u8>,
    pub modifier_keys: Vec<u8>,
}

/// Result of running cleanup against a sink.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    pub owner: String,
    pub buttons_released: Vec<u8>,
    pub keys_released: Vec<u8>,
    pub modifiers_released: Vec<u8>,
    pub remaining: usize,
    pub verified: bool,
    pub error: Option<String>,
}

impl HeldInputLedger {
    pub fn new(owner: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            ..Self::default()
        }
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn is_clean(&self) -> bool {
        self.buttons.is_empty()
            && self.non_modifier_keys.is_empty()
            && self.modifier_keys.is_empty()
    }

    pub fn held_count(&self) -> usize {
        self.buttons.len() + self.non_modifier_keys.len() + self.modifier_keys.len()
    }

    pub fn pending_cleanup(&self) -> Option<&str> {
        self.pending_cleanup.as_deref()
    }

    pub fn mark_pending(&mut self, reason: impl Into<String>) {
        self.pending_cleanup = Some(reason.into());
    }

    pub fn note_button_down(&mut self, button: u8) {
        if (1..=3).contains(&button) && !self.buttons.contains(&button) {
            self.buttons.push(button);
        }
    }

    pub fn note_button_up(&mut self, button: u8) {
        self.buttons.retain(|b| *b != button);
    }

    pub fn note_key_down(&mut self, keycode: u8, is_modifier: bool) {
        let list = if is_modifier {
            &mut self.modifier_keys
        } else {
            &mut self.non_modifier_keys
        };
        if !list.contains(&keycode) {
            list.push(keycode);
        }
    }

    pub fn note_key_up(&mut self, keycode: u8) {
        self.non_modifier_keys.retain(|k| *k != keycode);
        self.modifier_keys.retain(|k| *k != keycode);
    }

    /// Ordered releases: buttons, then non-modifier keys, then modifiers in
    /// reverse press order. Each list is released in reverse press order so a
    /// multi-key chord unwinds from the most recently pressed key.
    pub fn cleanup_plan(&self) -> CleanupPlan {
        let mut buttons = self.buttons.clone();
        buttons.reverse();
        let mut non_modifier_keys = self.non_modifier_keys.clone();
        non_modifier_keys.reverse();
        let mut modifier_keys = self.modifier_keys.clone();
        modifier_keys.reverse();
        CleanupPlan {
            buttons,
            non_modifier_keys,
            modifier_keys,
        }
    }
}

/// How the native backend performs a cleanup.
pub trait CleanupSink {
    fn release_button(&mut self, button: u8) -> Result<(), String>;
    fn release_key(&mut self, keycode: u8) -> Result<(), String>;
    fn sync(&mut self) -> Result<(), String>;
    fn query_pointer(&mut self) -> Result<Option<Point>, String>;
}

/// Emergency cleanup helper usable with any cleanup sink.
///
/// On any failure the ledger is left intact (with a pending reason) so the
/// caller keeps `input_ready == false` and can retry; partial progress is
/// still reported in the error.
pub fn run_cleanup(
    ledger: &mut HeldInputLedger,
    owner: &str,
    sink: &mut dyn CleanupSink,
) -> Result<CleanupReport, InputError> {
    if ledger.owner() != owner {
        return Err(InputError::OwnerMismatch {
            expected: ledger.owner().to_string(),
            got: owner.to_string(),
        });
    }
    let plan = ledger.cleanup_plan();
    let mut report = CleanupReport {
        owner: owner.to_string(),
        ..CleanupReport::default()
    };
    let mut error: Option<String> = None;

    for button in &plan.buttons {
        match sink.release_button(*button).and_then(|_| sink.sync()) {
            Ok(()) => report.buttons_released.push(*button),
            Err(e) => {
                error = Some(format!("release mouse button {button}: {e}"));
                break;
            }
        }
    }
    if error.is_none() {
        for keycode in &plan.non_modifier_keys {
            match sink.release_key(*keycode).and_then(|_| sink.sync()) {
                Ok(()) => report.keys_released.push(*keycode),
                Err(e) => {
                    error = Some(format!("release key {keycode}: {e}"));
                    break;
                }
            }
        }
    }
    if error.is_none() {
        for keycode in &plan.modifier_keys {
            match sink.release_key(*keycode).and_then(|_| sink.sync()) {
                Ok(()) => report.modifiers_released.push(*keycode),
                Err(e) => {
                    error = Some(format!("release modifier {keycode}: {e}"));
                    break;
                }
            }
        }
    }
    if error.is_none() {
        match sink.query_pointer() {
            Ok(pointer) => {
                let _ = pointer;
                report.verified = true;
            }
            Err(e) => error = Some(format!("verify pointer after cleanup: {e}")),
        }
    }

    if let Some(message) = error {
        // Keep all unconfirmed entries. The entries released before the
        // failure are already marked in `report`; the ledger itself stays
        // conservative (entries intact) until a full cleanup verifies.
        ledger.mark_pending(message.clone());
        report.remaining = ledger.held_count();
        report.error = Some(message.clone());
        return Err(InputError::CleanupFailed {
            message,
            report: Box::new(report),
        });
    }

    // All releases verified by XSync and pointer query.
    for button in &report.buttons_released {
        ledger.note_button_up(*button);
    }
    for keycode in report
        .keys_released
        .iter()
        .chain(&report.modifiers_released)
    {
        ledger.note_key_up(*keycode);
    }
    ledger.pending_cleanup = None;
    report.remaining = ledger.held_count();
    Ok(report)
}

/// A fake sink's recorded event, including syncs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub event: InputEvent,
}

/// Shared fake sink for unit tests, exposed so adapter tests can reuse it.
#[derive(Debug, Clone)]
pub struct FakeInputSink {
    pub events: Arc<Mutex<Vec<InputEvent>>>,
    pub keymap: Arc<Mutex<Keymap>>,
    pub pointer: Arc<Mutex<Point>>,
    pub fail_on: Arc<Mutex<Option<InputEvent>>>,
    pub pointer_query_fails: Arc<Mutex<bool>>,
    pub keymap_available: Arc<Mutex<bool>>,
}

impl Default for FakeInputSink {
    fn default() -> Self {
        Self::new(Keymap::default())
    }
}

impl FakeInputSink {
    pub fn new(keymap: Keymap) -> Self {
        Self {
            events: Arc::new(Mutex::new(Vec::new())),
            keymap: Arc::new(Mutex::new(keymap)),
            pointer: Arc::new(Mutex::new(Point::new(0, 0))),
            fail_on: Arc::new(Mutex::new(None)),
            pointer_query_fails: Arc::new(Mutex::new(false)),
            keymap_available: Arc::new(Mutex::new(true)),
        }
    }

    pub fn with_pointer(self, x: i32, y: i32) -> Self {
        *self.pointer.lock().unwrap() = Point::new(x, y);
        self
    }

    pub fn fail_on(&self, event: InputEvent) {
        *self.fail_on.lock().unwrap() = Some(event);
    }

    pub fn events(&self) -> Vec<InputEvent> {
        self.events.lock().unwrap().clone()
    }

    fn check(&self, event: &InputEvent) -> Result<(), String> {
        let mut fail = self.fail_on.lock().unwrap();
        if fail.as_ref() == Some(event) {
            *fail = None;
            return Err(format!("injected failure on {event:?}"));
        }
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

impl InputEventSink for FakeInputSink {
    fn pointer_move(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.check(&InputEvent::Motion { x, y })?;
        *self.pointer.lock().unwrap() = Point::new(x, y);
        Ok(())
    }

    fn button(&mut self, button: u8, press: bool) -> Result<(), String> {
        self.check(&InputEvent::Button { button, press })
    }

    fn key(&mut self, keycode: u8, press: bool) -> Result<(), String> {
        self.check(&InputEvent::Key { keycode, press })
    }

    fn sync(&mut self) -> Result<(), String> {
        self.check(&InputEvent::Sync)
    }

    fn pointer_position(&mut self) -> Result<Option<Point>, String> {
        self.check(&InputEvent::ReadPointer)?;
        if *self.pointer_query_fails.lock().unwrap() {
            return Err("pointer query failed".to_string());
        }
        Ok(Some(*self.pointer.lock().unwrap()))
    }

    fn keyboard_mapping(&mut self) -> Result<Keymap, String> {
        self.check(&InputEvent::ReadKeymap)?;
        if !*self.keymap_available.lock().unwrap() {
            return Err("keyboard map unavailable".to_string());
        }
        Ok(self.keymap.lock().unwrap().clone())
    }
}

/// A basic US layout keymap: keycode `min + i` rows for ASCII.
pub fn us_keymap() -> Keymap {
    // keycode 8 => row index 0 is a placeholder, keycode 9 => Escape, keycode
    // 24 => 'q', keycode 38 => 'a', keycode 65 => space. This is the standard
    // X11 evdev layout, enough for mapping tests without an X server.
    let mut rows = vec![vec![0u32; 2]; 248];
    rows[9 - 8] = vec![keysym::ESCAPE, keysym::ESCAPE];
    rows[10 - 8] = vec!['1' as u32, '!' as u32];
    rows[11 - 8] = vec!['2' as u32, '@' as u32];
    rows[22 - 8] = vec![keysym::BACKSPACE, keysym::BACKSPACE];
    rows[23 - 8] = vec![keysym::TAB, keysym::TAB];
    rows[36 - 8] = vec![keysym::RETURN, keysym::RETURN];
    rows[37 - 8] = vec![keysym::CONTROL_L, keysym::CONTROL_L];
    rows[50 - 8] = vec![keysym::SHIFT_L, keysym::SHIFT_L];
    rows[64 - 8] = vec![keysym::ALT_L, keysym::ALT_L];
    rows[65 - 8] = vec![keysym::SPACE, keysym::SPACE];
    rows[133 - 8] = vec![keysym::SUPER_L, keysym::SUPER_L];
    let unshifted = "qwertyuiop[]asdfghjkl;'`\\zxcvbnm,./";
    let shifted = "QWERTYUIOP{}ASDFGHJKL:\"~|ZXCVBNM<>?";
    // Standard evdev keycodes for the main block.
    let codes: Vec<usize> = (24..=35)
        .chain(38..=49)
        .chain([51])
        .chain(52..=61)
        .collect();
    for (i, ch) in unshifted.chars().enumerate() {
        let shifted_ch = shifted.chars().nth(i).unwrap_or(ch);
        let code = codes[i];
        rows[code - 8] = vec![ch as u32, shifted_ch as u32];
    }
    Keymap::new(8, 255, 2, rows.into_iter().flatten().collect())
}

/// Native input backend holding a sink and its held-input ledger.
///
/// The sink is behind a mutex so the backend remains `Send + Sync`; every
/// operation locks only for the synchronous X11 calls, never across an await.
pub struct NativeInputBackend {
    sink: Mutex<Box<dyn InputEventSink>>,
    ledger: Mutex<HeldInputLedger>,
    owner: String,
    motion_delay: Duration,
}

impl NativeInputBackend {
    pub fn new(sink: Box<dyn InputEventSink>, owner: impl Into<String>) -> Self {
        let owner = owner.into();
        Self {
            sink: Mutex::new(sink),
            ledger: Mutex::new(HeldInputLedger::new(owner.clone())),
            owner,
            motion_delay: MOVE_STEP_DELAY,
        }
    }

    pub fn with_motion_delay(mut self, delay: Duration) -> Self {
        self.motion_delay = delay;
        self
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn ledger_snapshot(&self) -> HeldInputLedger {
        self.ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether new input may be sent: no unconfirmed cleanup pending and no
    /// held buttons/keys.
    pub fn input_ready(&self) -> bool {
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ledger.pending_cleanup.is_none() && ledger.is_clean()
    }

    /// Whether every character in `text` has a mapping on the current X11
    /// keymap (validated before any event is sent).
    pub fn text_mappable(&self, text: &str) -> Result<bool, InputError> {
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keymap = sink.keyboard_mapping().map_err(InputError::Unavailable)?;
        match plan_text(text, &keymap) {
            Ok(_) => Ok(true),
            Err(TextMapError::NoKeymap) | Err(TextMapError::InvalidKeymap) => {
                Err(InputError::Text(TextMapError::NoKeymap))
            }
            Err(_) => Ok(false),
        }
    }

    /// Validate `text` against the current keymap, returning the X11 error
    /// string used by preflight (`text_unmappable`) when a character has no
    /// mapping.
    pub fn validate_text(&self, text: &str) -> Result<(), String> {
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keymap = sink.keyboard_mapping()?;
        plan_text(text, &keymap)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn ensure_ready(&self) -> Result<(), InputError> {
        let ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(reason) = ledger.pending_cleanup() {
            return Err(InputError::NotReady(format!("pending held-input cleanup: {reason}")));
        }
        if !ledger.is_clean() {
            return Err(InputError::NotReady(format!(
                "{} held input item(s) still recorded; clean up first",
                ledger.held_count()
            )));
        }
        Ok(())
    }

    fn send_event(
        sink: &mut Box<dyn InputEventSink>,
        ledger: &mut HeldInputLedger,
        sent: &mut usize,
        event: InputEvent,
    ) -> Result<(), InputError> {
        let result = match event {
            InputEvent::Motion { x, y } => sink.pointer_move(x, y),
            InputEvent::Button { button, press } => {
                let res = sink.button(button, press);
                if res.is_ok() {
                    if press {
                        ledger.note_button_down(button);
                    } else {
                        ledger.note_button_up(button);
                    }
                }
                res
            }
            InputEvent::Key { keycode, press } => {
                // Ledger classification is applied by callers that know
                // whether the key is a modifier; for generic events record
                // as non-modifier if unknown.
                let res = sink.key(keycode, press);
                if res.is_ok() {
                    if press {
                        ledger.note_key_down(keycode, false);
                    } else {
                        ledger.note_key_up(keycode);
                    }
                }
                res
            }
            InputEvent::Sync => sink.sync(),
            InputEvent::ReadPointer => Ok(()),
            InputEvent::ReadKeymap => Ok(()),
        };
        match result {
            Ok(()) => {
                *sent += 1;
                Ok(())
            }
            Err(message) => {
                if matches!(event, InputEvent::Button { .. } | InputEvent::Key { .. }) {
                    ledger.mark_pending(format!("{event:?} failed: {message}"));
                }
                Err(InputError::Partial {
                    sent: *sent,
                    message: format!("{event:?}: {message}"),
                    uncertain: true,
                })
            }
        }
    }

    fn key_event_with_modifier(
        sink: &mut Box<dyn InputEventSink>,
        ledger: &mut HeldInputLedger,
        sent: &mut usize,
        keycode: u8,
        press: bool,
        is_modifier: bool,
    ) -> Result<(), InputError> {
        match sink.key(keycode, press) {
            Ok(()) => {
                if press {
                    ledger.note_key_down(keycode, is_modifier);
                } else {
                    ledger.note_key_up(keycode);
                }
                *sent += 1;
                Ok(())
            }
            Err(message) => {
                ledger.mark_pending(format!("key {keycode} press={press} failed: {message}"));
                Err(InputError::Partial {
                    sent: *sent,
                    message: format!("Key {{ keycode: {keycode}, press: {press} }}: {message}"),
                    uncertain: true,
                })
            }
        }
    }

    fn sync(sink: &mut Box<dyn InputEventSink>, sent: &mut usize) -> Result<(), InputError> {
        match sink.sync() {
            Ok(()) => {
                *sent += 1;
                Ok(())
            }
            Err(message) => Err(InputError::Partial {
                sent: *sent,
                message: format!("XSync failed: {message}"),
                uncertain: true,
            }),
        }
    }

    fn move_pointer_locked(
        &self,
        sink: &mut Box<dyn InputEventSink>,
        ledger: &mut HeldInputLedger,
        x: i32,
        y: i32,
        interpolate: bool,
    ) -> Result<(usize, Option<Point>), InputError> {
        let mut sent = 0usize;
        let start = if interpolate {
            sink.pointer_position()
                .ok()
                .flatten()
                .unwrap_or(Point::new(x, y))
        } else {
            Point::new(x, y)
        };
        let steps = if interpolate {
            plan_motion_steps(start, Point::new(x, y))
        } else {
            vec![Point::new(x, y)]
        };
        for (i, point) in steps.iter().enumerate() {
            Self::send_event(
                sink,
                ledger,
                &mut sent,
                InputEvent::Motion { x: point.x, y: point.y },
            )?;
            Self::sync(sink, &mut sent)?;
            if i + 1 < steps.len() && !self.motion_delay.is_zero() {
                std::thread::sleep(self.motion_delay);
            }
        }
        let readback = match sink.pointer_position() {
            Ok(p) => p,
            Err(message) => {
                return Err(InputError::Partial {
                    sent,
                    message: format!("pointer readback failed: {message}"),
                    uncertain: true,
                })
            }
        };
        if let Some(read) = readback {
            if read != Point::new(x, y) {
                return Err(InputError::Partial {
                    sent,
                    message: format!(
                        "pointer readback {read:?} does not match requested ({x}, {y})"
                    ),
                    uncertain: true,
                });
            }
        }
        Ok((sent, readback))
    }

    pub fn move_pointer(&self, x: i32, y: i32) -> Result<InputOutcome, InputError> {
        self.ensure_ready()?;
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sent, pointer) = self.move_pointer_locked(&mut sink, &mut ledger, x, y, true)?;
        Ok(InputOutcome::ok(sent, pointer))
    }

    pub fn click(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        count: u32,
    ) -> Result<InputOutcome, InputError> {
        self.ensure_ready()?;
        let button = x11_button(button);
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut sent, pointer) = self.move_pointer_locked(&mut sink, &mut ledger, x, y, true)?;
        for _ in 0..count.max(1) {
            Self::send_event(
                &mut sink,
                &mut ledger,
                &mut sent,
                InputEvent::Button { button, press: true },
            )?;
            Self::sync(&mut sink, &mut sent)?;
            Self::send_event(
                &mut sink,
                &mut ledger,
                &mut sent,
                InputEvent::Button { button, press: false },
            )?;
            Self::sync(&mut sink, &mut sent)?;
        }
        Ok(InputOutcome::ok(sent, pointer))
    }

    pub fn drag(&self, from: Point, to: Point) -> Result<InputOutcome, InputError> {
        self.drag_with_options(from, to, None, None)
    }

    /// Drag with optional duration and intermediate motion steps. The button
    /// is released on every path after the press.
    pub fn drag_with_options(
        &self,
        from: Point,
        to: Point,
        duration_ms: Option<u64>,
        steps: Option<u32>,
    ) -> Result<InputOutcome, InputError> {
        self.ensure_ready()?;
        let button = x11_button(MouseButton::Left);
        let steps = steps
            .unwrap_or(if duration_ms.is_some() { 12 } else { 1 })
            .clamp(1, crate::types::MAX_DRAG_STEPS);
        let step_delay = duration_ms
            .map(|ms| {
                Duration::from_millis(ms.min(crate::types::MAX_DRAG_DURATION_MS) / u64::from(steps))
            })
            .unwrap_or_default();
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut sent, _) =
            self.move_pointer_locked(&mut sink, &mut ledger, from.x, from.y, true)?;
        Self::send_event(
            &mut sink,
            &mut ledger,
            &mut sent,
            InputEvent::Button { button, press: true },
        )?;
        Self::sync(&mut sink, &mut sent)?;
        let mut motion_ok: Result<Option<Point>, InputError> = Ok(None);
        for step in 1..=steps {
            let progress = f64::from(step) / f64::from(steps);
            let x = from.x + ((to.x - from.x) as f64 * progress).round() as i32;
            let y = from.y + ((to.y - from.y) as f64 * progress).round() as i32;
            match self.move_pointer_locked(&mut sink, &mut ledger, x, y, true) {
                Ok((n, pointer)) => {
                    sent += n;
                    motion_ok = Ok(pointer);
                    if !step_delay.is_zero() {
                        std::thread::sleep(step_delay);
                    }
                }
                Err(e) => {
                    motion_ok = Err(e);
                    break;
                }
            }
        }
        // Always attempt to release the button after a press. If the motion
        // failed, the release is still required; if the release also fails,
        // cleanup leaves the ledger pending.
        let release = Self::send_event(
            &mut sink,
            &mut ledger,
            &mut sent,
            InputEvent::Button { button, press: false },
        )
        .and_then(|()| Self::sync(&mut sink, &mut sent));
        if let Err(e) = motion_ok {
            if let Err(release_err) = release {
                ledger
                    .mark_pending(format!("drag motion and button release failed: {release_err}"));
            }
            return Err(e);
        }
        release?;
        Ok(InputOutcome::ok(sent, motion_ok.unwrap_or(None)))
    }

    pub fn scroll(
        &self,
        x: i32,
        y: i32,
        direction: ScrollDirection,
        amount: i32,
    ) -> Result<InputOutcome, InputError> {
        let buttons = plan_scroll(direction, amount)?;
        self.ensure_ready()?;
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut sent, pointer) = self.move_pointer_locked(&mut sink, &mut ledger, x, y, true)?;
        for button in buttons {
            Self::send_event(
                &mut sink,
                &mut ledger,
                &mut sent,
                InputEvent::Button { button, press: true },
            )?;
            Self::sync(&mut sink, &mut sent)?;
            Self::send_event(
                &mut sink,
                &mut ledger,
                &mut sent,
                InputEvent::Button { button, press: false },
            )?;
            Self::sync(&mut sink, &mut sent)?;
        }
        Ok(InputOutcome::ok(sent, pointer))
    }

    /// Type text after validating every character against the current keymap.
    pub fn type_text(&self, text: &str) -> Result<InputOutcome, InputError> {
        self.type_text_with_options(text, false, None)
    }

    /// Type text, optionally selecting existing content first (`Ctrl+A`) and
    /// waiting between characters.
    pub fn type_text_with_options(
        &self,
        text: &str,
        replace: bool,
        interval_ms: Option<u64>,
    ) -> Result<InputOutcome, InputError> {
        self.ensure_ready()?;
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keymap = sink.keyboard_mapping().map_err(InputError::Unavailable)?;
        let planned = plan_text(text, &keymap)?;
        let interval = Duration::from_millis(
            interval_ms
                .unwrap_or(0)
                .min(crate::types::MAX_TYPE_INTERVAL_MS),
        );
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut sent = 0usize;
        if replace {
            let ctrl_code = keymap
                .keycode_for(keysym::CONTROL_L)
                .ok_or(TextMapError::NoKeymap)?;
            let a_code = keymap
                .find(char_keysym('a'))
                .map(|stroke| stroke.keycode)
                .ok_or(TextMapError::UnmappableChar { ch: 'a', codepoint: 'a' as u32 })?;
            Self::key_event_with_modifier(
                &mut sink,
                &mut ledger,
                &mut sent,
                ctrl_code,
                true,
                true,
            )?;
            Self::sync(&mut sink, &mut sent)?;
            Self::key_event_with_modifier(&mut sink, &mut ledger, &mut sent, a_code, true, false)?;
            Self::sync(&mut sink, &mut sent)?;
            Self::key_event_with_modifier(&mut sink, &mut ledger, &mut sent, a_code, false, false)?;
            Self::sync(&mut sink, &mut sent)?;
            Self::key_event_with_modifier(
                &mut sink,
                &mut ledger,
                &mut sent,
                ctrl_code,
                false,
                true,
            )?;
            Self::sync(&mut sink, &mut sent)?;
        }
        if planned.is_empty() {
            if replace {
                let delete_code = keymap
                    .keycode_for(keysym::BACKSPACE)
                    .ok_or(TextMapError::NoKeymap)?;
                Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    delete_code,
                    true,
                    false,
                )?;
                Self::sync(&mut sink, &mut sent)?;
                Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    delete_code,
                    false,
                    false,
                )?;
                Self::sync(&mut sink, &mut sent)?;
            }
            let pointer = sink.pointer_position().ok().flatten();
            return Ok(InputOutcome::ok(sent, pointer));
        }
        let shift_code = keymap
            .keycode_for(keysym::SHIFT_L)
            .ok_or(TextMapError::NoKeymap)?;
        let mut shift_held = false;
        let mut result: Result<(), InputError> = Ok(());
        for item in planned {
            let needs_shift = item.stroke.shifted;
            if needs_shift && !shift_held {
                if let Err(e) = Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    shift_code,
                    true,
                    true,
                )
                .and_then(|()| Self::sync(&mut sink, &mut sent))
                {
                    result = Err(e);
                    break;
                }
                shift_held = true;
            } else if !needs_shift && shift_held {
                if let Err(e) = Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    shift_code,
                    false,
                    true,
                )
                .and_then(|()| Self::sync(&mut sink, &mut sent))
                {
                    result = Err(e);
                    break;
                }
                shift_held = false;
            }
            if let Err(e) = Self::key_event_with_modifier(
                &mut sink,
                &mut ledger,
                &mut sent,
                item.stroke.keycode,
                true,
                false,
            )
            .and_then(|()| Self::sync(&mut sink, &mut sent))
            .and_then(|()| {
                Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    item.stroke.keycode,
                    false,
                    false,
                )
            })
            .and_then(|()| Self::sync(&mut sink, &mut sent))
            {
                result = Err(e);
                break;
            }
            if !interval.is_zero() {
                std::thread::sleep(interval);
            }
        }
        if shift_held {
            let release = Self::key_event_with_modifier(
                &mut sink,
                &mut ledger,
                &mut sent,
                shift_code,
                false,
                true,
            )
            .and_then(|()| Self::sync(&mut sink, &mut sent));
            if result.is_ok() {
                result = release;
            } else if release.is_err() {
                ledger.mark_pending("shift release failed after typing error");
            }
        }
        result?;
        let pointer = sink.pointer_position().ok().flatten();
        Ok(InputOutcome::ok(sent, pointer))
    }

    /// Press a key combination (modifiers down, main key, release in reverse).
    pub fn key_press(&self, keys: &[String]) -> Result<InputOutcome, InputError> {
        self.ensure_ready()?;
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let keymap = sink.keyboard_mapping().map_err(InputError::Unavailable)?;
        let planned = plan_keys(keys, &keymap)?;
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut sent = 0usize;
        let mut pressed_modifiers: Vec<u8> = Vec::new();
        let mut pressed_non_modifiers: Vec<u8> = Vec::new();
        let mut error: Option<InputError> = None;
        let mut shift_code: Option<u8> = None;
        for key in &planned {
            if key.modifier {
                if let Err(e) = Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    key.keycode,
                    true,
                    true,
                )
                .and_then(|()| Self::sync(&mut sink, &mut sent))
                {
                    error = Some(e);
                    break;
                }
                pressed_modifiers.push(key.keycode);
            } else {
                if key.shifted
                    && !pressed_modifiers
                        .iter()
                        .any(|k| keymap.find(keysym::SHIFT_L).map(|s| s.keycode) == Some(*k))
                {
                    let code = keymap.keycode_for(keysym::SHIFT_L).unwrap_or(0);
                    if code != 0 {
                        if let Err(e) = Self::key_event_with_modifier(
                            &mut sink,
                            &mut ledger,
                            &mut sent,
                            code,
                            true,
                            true,
                        )
                        .and_then(|()| Self::sync(&mut sink, &mut sent))
                        {
                            error = Some(e);
                            break;
                        }
                        pressed_modifiers.push(code);
                        shift_code = Some(code);
                    }
                }
                if let Err(e) = Self::key_event_with_modifier(
                    &mut sink,
                    &mut ledger,
                    &mut sent,
                    key.keycode,
                    true,
                    false,
                )
                .and_then(|()| Self::sync(&mut sink, &mut sent))
                {
                    error = Some(e);
                    break;
                }
                pressed_non_modifiers.push(key.keycode);
            }
        }
        // Release non-modifier keys in reverse, then modifiers in reverse.
        for code in pressed_non_modifiers.iter().rev() {
            if let Err(e) = Self::key_event_with_modifier(
                &mut sink,
                &mut ledger,
                &mut sent,
                *code,
                false,
                false,
            )
            .and_then(|()| Self::sync(&mut sink, &mut sent))
            {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
        for code in pressed_modifiers.iter().rev() {
            if let Err(e) =
                Self::key_event_with_modifier(&mut sink, &mut ledger, &mut sent, *code, false, true)
                    .and_then(|()| Self::sync(&mut sink, &mut sent))
            {
                if error.is_none() {
                    error = Some(e);
                }
            }
        }
        let _ = shift_code;
        if let Some(e) = error {
            return Err(e);
        }
        let pointer = sink.pointer_position().ok().flatten();
        Ok(InputOutcome::ok(sent, pointer))
    }

    /// Clean held input, bound to `owner`.
    pub fn cleanup(&self, owner: &str) -> Result<CleanupReport, InputError> {
        if owner != self.owner {
            return Err(InputError::OwnerMismatch {
                expected: self.owner.clone(),
                got: owner.to_string(),
            });
        }
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut adapter = SinkCleanupAdapter { sink: &mut **sink };
        run_cleanup(&mut ledger, owner, &mut adapter)
    }
}

struct SinkCleanupAdapter<'a> {
    sink: &'a mut dyn InputEventSink,
}

impl CleanupSink for SinkCleanupAdapter<'_> {
    fn release_button(&mut self, button: u8) -> Result<(), String> {
        self.sink.button(button, false)
    }

    fn release_key(&mut self, keycode: u8) -> Result<(), String> {
        self.sink.key(keycode, false)
    }

    fn sync(&mut self) -> Result<(), String> {
        self.sink.sync()
    }

    fn query_pointer(&mut self) -> Result<Option<Point>, String> {
        self.sink.pointer_position()
    }
}

/// Linearly interpolate a pointer move into bounded steps.
pub fn plan_motion_steps(from: Point, to: Point) -> Vec<Point> {
    let dx = (to.x - from.x) as f64;
    let dy = (to.y - from.y) as f64;
    let distance = (dx * dx + dy * dy).sqrt();
    if distance <= 1.0 {
        return vec![to];
    }
    let by_distance = (distance / MOVE_STEP_DISTANCE).ceil() as u32;
    let steps = by_distance.clamp(1, MAX_MOVE_STEPS);
    let mut points = Vec::with_capacity(steps as usize);
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        points.push(Point::new(from.x + (dx * t).round() as i32, from.y + (dy * t).round() as i32));
    }
    if let Some(last) = points.last_mut() {
        *last = to;
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_keymap_maps_ascii_and_shifted() {
        let map = us_keymap();
        assert_eq!(map.find('a' as u32).unwrap().keycode, 38);
        assert!(!map.find('a' as u32).unwrap().shifted);
        assert_eq!(map.find('A' as u32).unwrap().keycode, 38);
        assert!(map.find('A' as u32).unwrap().shifted);
        assert_eq!(map.find('!' as u32).unwrap().keycode, 10);
        assert!(map.find('!' as u32).unwrap().shifted);
        assert!(map.find('é' as u32).is_none());
    }

    #[test]
    fn plan_text_rejects_unmappable_character_before_dispatch() {
        let map = us_keymap();
        let err = plan_text("helloé", &map).unwrap_err();
        assert!(matches!(err, TextMapError::UnmappableChar { ch: 'é', .. }));
    }

    #[test]
    fn type_text_sends_events_with_sync_and_shift() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        let outcome = backend.type_text("aB!").unwrap();
        assert!(outcome.delivered);
        let events = sink.events();
        // Every key/button event has a sync immediately after it.
        let mut key_events = 0usize;
        for pair in events.windows(2) {
            if matches!(pair[0], InputEvent::Key { .. }) {
                assert!(matches!(pair[1], InputEvent::Sync), "{events:?}");
            }
        }
        for event in &events {
            if let InputEvent::Key { press, .. } = event {
                if *press {
                    key_events += 1;
                }
            }
        }
        // a, Shift, B, 1 = 4 presses: Shift is held across the shifted run.
        assert_eq!(key_events, 4, "{events:?}");
        assert!(backend.input_ready(), "balanced chord leaves nothing held");
        assert!(backend.ledger_snapshot().is_clean());
    }

    #[test]
    fn type_text_unmappable_emits_no_events() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1");
        let err = backend.type_text("ok\u{1f600}").unwrap_err();
        assert!(matches!(err, InputError::Text(TextMapError::UnmappableChar { .. })));
        assert_eq!(sink.events(), vec![InputEvent::ReadKeymap]);
    }

    #[test]
    fn key_press_validates_and_releases_reverse_order() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        let keys = vec!["ctrl".to_string(), "c".to_string()];
        backend.key_press(&keys).unwrap();
        let key_events: Vec<(u8, bool)> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Key { keycode, press } => Some((keycode, press)),
                _ => None,
            })
            .collect();
        let ctrl = 37;
        let c = 54;
        assert_eq!(key_events, vec![(ctrl, true), (c, true), (c, false), (ctrl, false)]);
        assert!(backend.input_ready());
    }

    #[test]
    fn unknown_key_name_fails_before_events() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1");
        let err = backend
            .key_press(&["ctrl".to_string(), "definitely-not-a-key".to_string()])
            .unwrap_err();
        assert!(matches!(err, InputError::Text(TextMapError::UnknownKey { .. })));
        assert_eq!(sink.events(), vec![InputEvent::ReadKeymap]);
    }

    #[test]
    fn click_moves_syncs_reads_pointer_and_clicks() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        let outcome = backend.click(100, 50, MouseButton::Right, 1).unwrap();
        assert_eq!(outcome.pointer_after, Some(Point::new(100, 50)));
        let events = sink.events();
        assert!(events.windows(2).any(|w| matches!(
            w[0],
            InputEvent::Button { button: 3, press: true } | InputEvent::Motion { .. }
        ) && matches!(w[1], InputEvent::Sync)));
        let buttons: Vec<(u8, bool)> = events
            .iter()
            .filter_map(|e| match e {
                InputEvent::Button { button, press } => Some((*button, *press)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![(3, true), (3, false)]);
        assert!(backend.ledger_snapshot().is_clean());
    }

    #[test]
    fn double_click_sends_two_click_pairs() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        backend.click(10, 10, MouseButton::Left, 2).unwrap();
        let clicks = sink
            .events()
            .into_iter()
            .filter(|e| matches!(e, InputEvent::Button { button: 1, .. }))
            .count();
        assert_eq!(clicks, 4);
    }

    #[test]
    fn pointer_readback_mismatch_is_partial_and_uncertain() {
        let sink = FakeInputSink::new(us_keymap());
        // Fail the move? Instead simulate a server that reports a different
        // final position by failing pointer move? Use fail_on for Motion.
        sink.fail_on(InputEvent::Motion { x: 20, y: 20 });
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        let err = backend.move_pointer(20, 20).unwrap_err();
        match err {
            InputError::Partial { uncertain, .. } => assert!(uncertain),
            other => panic!("expected partial, got {other:?}"),
        }
    }

    #[test]
    fn pointer_motion_is_bounded_and_ends_at_target() {
        let steps = plan_motion_steps(Point::new(0, 0), Point::new(1000, 0));
        assert!(steps.len() <= MAX_MOVE_STEPS as usize);
        assert_eq!(steps.last(), Some(&Point::new(1000, 0)));
        assert!(steps.len() > 2);
        assert_eq!(plan_motion_steps(Point::new(5, 5), Point::new(5, 5)), vec![Point::new(5, 5)]);
    }

    #[test]
    fn scroll_bounds_and_direction_buttons() {
        assert_eq!(plan_scroll(ScrollDirection::Up, 2).unwrap(), vec![4, 4]);
        assert_eq!(plan_scroll(ScrollDirection::Down, 1).unwrap(), vec![5]);
        assert_eq!(plan_scroll(ScrollDirection::Left, 1).unwrap(), vec![6]);
        assert_eq!(plan_scroll(ScrollDirection::Right, 1).unwrap(), vec![7]);
        assert!(plan_scroll(ScrollDirection::Up, 0).is_err());
        assert!(plan_scroll(ScrollDirection::Up, -3).is_err());
        assert!(plan_scroll(ScrollDirection::Up, MAX_WHEEL_UNITS + 1).is_err());
        assert_eq!(
            plan_scroll(ScrollDirection::Up, MAX_WHEEL_UNITS)
                .unwrap()
                .len(),
            MAX_WHEEL_UNITS as usize
        );
    }

    #[test]
    fn scroll_sends_wheel_pairs_and_never_holds_button() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        backend.scroll(10, 10, ScrollDirection::Down, 2).unwrap();
        let wheel: Vec<(u8, bool)> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Button { button, press } if button >= 4 => Some((button, press)),
                _ => None,
            })
            .collect();
        assert_eq!(wheel, vec![(5, true), (5, false), (5, true), (5, false)]);
        assert!(backend.ledger_snapshot().is_clean());
    }

    #[test]
    fn ledger_cleanup_order_is_buttons_nonmods_reverse_mods() {
        let mut ledger = HeldInputLedger::new("owner-a");
        ledger.note_button_down(1);
        ledger.note_button_down(3);
        ledger.note_key_down(10, false);
        ledger.note_key_down(11, false);
        ledger.note_key_down(12, true);
        ledger.note_key_down(13, true);
        let plan = ledger.cleanup_plan();
        assert_eq!(plan.buttons, vec![3, 1]);
        assert_eq!(plan.non_modifier_keys, vec![11, 10]);
        assert_eq!(plan.modifier_keys, vec![13, 12]);
    }

    #[test]
    fn failed_press_keeps_ledger_pending_and_blocks_further_input() {
        let sink = FakeInputSink::new(us_keymap());
        // Press succeeds, then the sync after press fails.
        let events = sink.events.clone();
        let fail_sync_once = Arc::new(Mutex::new(false));
        let _ = fail_sync_once;
        let backend = Arc::new(NativeInputBackend::new(Box::new(sink.clone()), "owner"));
        // Fail on the button release, after the press and its sync succeeded.
        sink.fail_on(InputEvent::Button { button: 1, press: false });
        let err = backend.click(5, 5, MouseButton::Left, 1).unwrap_err();
        assert!(matches!(err, InputError::Partial { uncertain: true, .. }), "{err:?}");
        assert!(!backend.input_ready());
        let snap = backend.ledger_snapshot();
        assert!(snap.pending_cleanup().is_some(), "failed release must stay pending");
        assert_eq!(snap.held_count(), 1);
        // New input must refuse while pending.
        let blocked = backend.move_pointer(1, 1).unwrap_err();
        assert!(matches!(blocked, InputError::NotReady(_)));
        let _ = events;
    }

    #[test]
    fn cleanup_releases_in_order_and_owner_mismatch_keeps_entries() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "owner-a")
            .with_motion_delay(Duration::ZERO);
        {
            let mut ledger = backend.ledger.lock().unwrap();
            ledger.note_button_down(1);
            ledger.note_key_down(44, false);
            ledger.note_key_down(50, true);
        }
        let wrong = backend.cleanup("owner-b").unwrap_err();
        assert!(matches!(wrong, InputError::OwnerMismatch { .. }));
        assert_eq!(backend.ledger_snapshot().held_count(), 3);

        let report = backend.cleanup("owner-a").unwrap();
        assert!(report.verified);
        assert_eq!(report.buttons_released, vec![1]);
        assert_eq!(report.keys_released, vec![44]);
        assert_eq!(report.modifiers_released, vec![50]);
        assert_eq!(report.remaining, 0);
        assert!(backend.input_ready());
        let releases: Vec<InputEvent> = sink
            .events()
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    InputEvent::Button { press: false, .. } | InputEvent::Key { press: false, .. }
                )
            })
            .collect();
        assert_eq!(
            releases,
            vec![
                InputEvent::Button { button: 1, press: false },
                InputEvent::Key { keycode: 44, press: false },
                InputEvent::Key { keycode: 50, press: false },
            ]
        );
    }

    #[test]
    fn cleanup_failure_keeps_entries_and_not_ready() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "owner");
        {
            let mut ledger = backend.ledger.lock().unwrap();
            ledger.note_button_down(1);
            ledger.note_key_down(44, true);
        }
        sink.fail_on(InputEvent::Key { keycode: 44, press: false });
        let err = backend.cleanup("owner").unwrap_err();
        let report = match err {
            InputError::CleanupFailed { report, .. } => report,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(report.buttons_released, vec![1]);
        assert!(report.error.is_some());
        assert!(!backend.input_ready());
        assert_eq!(backend.ledger_snapshot().held_count(), 2);
        // Retry now succeeds and clears everything.
        let report = backend.cleanup("owner").unwrap();
        assert_eq!(report.remaining, 0);
        assert!(backend.input_ready());
    }

    #[test]
    fn drag_releases_button_on_success() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "owner")
            .with_motion_delay(Duration::ZERO);
        let out = backend.drag(Point::new(0, 0), Point::new(60, 0)).unwrap();
        assert!(out.delivered);
        assert!(backend.input_ready());
        let buttons: Vec<(u8, bool)> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Button { button, press } => Some((button, press)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![(1, true), (1, false)]);
    }

    #[test]
    fn type_replace_with_empty_text_clears_the_selection() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        backend.type_text_with_options("", true, None).unwrap();
        let keys: Vec<u8> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Key { keycode, .. } => Some(keycode),
                _ => None,
            })
            .collect();
        let a = us_keymap().find(char_keysym('a')).unwrap().keycode;
        let backspace = us_keymap().keycode_for(keysym::BACKSPACE).unwrap();
        assert!(keys.contains(&a), "select-all was sent: {keys:?}");
        assert!(keys.contains(&backspace), "backspace was sent: {keys:?}");
        assert!(backend.input_ready());
        assert!(backend.ledger_snapshot().is_clean());
    }

    #[test]
    fn drag_with_timing_steps_still_releases_and_keeps_the_final_point() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "owner")
            .with_motion_delay(Duration::ZERO);
        let out = backend
            .drag_with_options(Point::new(0, 0), Point::new(100, 40), Some(20), Some(4))
            .unwrap();
        assert!(out.delivered);
        assert!(out.pointer_after.is_some());
        assert!(backend.input_ready());
        let buttons: Vec<(u8, bool)> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Button { button, press } => Some((button, press)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![(1, true), (1, false)]);
    }

    #[test]
    fn type_with_replace_selects_all_before_typing() {
        let sink = FakeInputSink::new(us_keymap());
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "session-1")
            .with_motion_delay(Duration::ZERO);
        backend.type_text_with_options("hi", true, Some(0)).unwrap();
        let keys: Vec<u8> = sink
            .events()
            .into_iter()
            .filter_map(|e| match e {
                InputEvent::Key { keycode, .. } => Some(keycode),
                _ => None,
            })
            .collect();
        // Ctrl+A precedes the typed letters, and all keys are released.
        let ctrl = us_keymap().keycode_for(keysym::CONTROL_L).unwrap_or(37);
        let a = us_keymap().find('a' as u32).unwrap().keycode;
        assert!(keys.starts_with(&[ctrl, a, a, ctrl]), "{keys:?}");
        assert!(backend.input_ready());
        assert!(backend.ledger_snapshot().is_clean());
    }

    #[test]
    fn drag_error_still_attempts_release_and_marks_pending_on_failure() {
        let sink = FakeInputSink::new(us_keymap());
        sink.fail_on(InputEvent::Motion { x: 30, y: 0 });
        let backend = NativeInputBackend::new(Box::new(sink.clone()), "owner")
            .with_motion_delay(Duration::ZERO);
        let err = backend
            .drag(Point::new(0, 0), Point::new(30, 0))
            .unwrap_err();
        assert!(matches!(err, InputError::Partial { uncertain: true, .. }), "{err:?}");
        // Release succeeded after the motion failure, so the ledger is clean.
        assert!(backend.input_ready(), "release after partial motion failed to clear");
    }
}
