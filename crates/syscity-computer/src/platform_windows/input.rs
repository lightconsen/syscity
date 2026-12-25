//! Native Windows input model, held-input ledger and batching execution.
//!
//! Everything in this module except [`SendInputBackend`] (which lives in
//! `win32.rs`) is platform-independent and tested on every host with a fake
//! backend:
//!
//! - [`InputBatch`] turns named keys, hotkeys, Unicode text (UTF-16 surrogate
//!   pairs included), normalized pointer moves, clicks, drags and wheels into
//!   one ordered record array with optional delays and a deadline.
//! - [`InputService`] sends records in bounded chunks and reports the
//!   accepted prefix. A partial send, backend failure, uncertainty or missed
//!   deadline never claims full delivery.
//! - [`HeldInputLedger`] is owner-bound (`session`/`run`/`step`): it tracks
//!   what was pressed and released, releases buttons first, then
//!   non-modifier keys in reverse order, then modifiers in reverse order.
//!   A failed or pending cleanup blocks all new input (`input_ready() ==
//!   false`) until a cleanup succeeds.
//!
//! There is no fallback to `SendKeys`, `mouse_event`, `PostMessage` or
//! `SendMessage` here: either the native backend accepted the records or the
//! result says it did not.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::platform_windows::capture::VirtualDesktop;
use crate::types::{AcceptedInputPrefix, CleanupState, MouseButton, Point};

/// Maximum number of records in one `SendInput` call.
pub const MAX_SEND_CHUNK: usize = 64;

/// A virtual-key description.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeySpec {
    pub vk: u16,
    pub extended: bool,
}

impl KeySpec {
    pub const fn new(vk: u16, extended: bool) -> Self {
        Self { vk, extended }
    }
}

/// Modifier keys recognized by the hotkey parser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Ctrl,
    Alt,
    Shift,
    Win,
}

impl Modifier {
    pub const ALL: [Modifier; 4] = [
        Modifier::Ctrl,
        Modifier::Alt,
        Modifier::Shift,
        Modifier::Win,
    ];

    pub fn vk(self) -> u16 {
        match self {
            Self::Ctrl => 0x11,
            Self::Alt => 0x12,
            Self::Shift => 0x10,
            Self::Win => 0x5B,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "ctl" => Some(Self::Ctrl),
            "alt" | "option" | "opt" => Some(Self::Alt),
            "shift" => Some(Self::Shift),
            "win" | "meta" | "super" | "windows" => Some(Self::Win),
            _ => None,
        }
    }

    pub fn key(self) -> KeySpec {
        KeySpec::new(self.vk(), self == Self::Win)
    }
}

/// Whether a virtual key is a modifier (Ctrl/Alt/Shift/Win families).
pub fn is_modifier_vk(vk: u16) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5)
}

/// A parsed hotkey: modifiers in canonical press order plus one final key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub modifiers: Vec<Modifier>,
    pub key: KeySpec,
}

impl Hotkey {
    pub fn new(modifiers: Vec<Modifier>, key: KeySpec) -> Self {
        let mut unique = Vec::new();
        for m in Modifier::ALL {
            if modifiers.contains(&m) {
                unique.push(m);
            }
        }
        Self { modifiers: unique, key }
    }

    pub fn parse(text: &str) -> Result<Self, InputError> {
        let raw = text.trim();
        if raw.is_empty() {
            return Err(InputError::InvalidHotkey("empty hotkey".to_string()));
        }
        let parts: Vec<&str> = raw.split('+').map(str::trim).collect();
        // `ctrl++` or `ctrl+plus` both name the plus key; a trailing empty
        // segment after a separator is only accepted as the plus key when it
        // follows a modifier.
        let mut tokens: Vec<String> = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if part.is_empty() {
                continue;
            }
            tokens.push((*part).to_string());
            if i == 0 && *part == "+" {
                // leading '+' is not a valid hotkey
                return Err(InputError::InvalidHotkey(
                    "hotkey must start with a modifier".to_string(),
                ));
            }
        }
        if raw.ends_with("++") {
            tokens.push("plus".to_string());
        }
        if tokens.len() < 2 {
            return Err(InputError::InvalidHotkey(format!(
                "hotkey {text:?} needs at least one modifier and a key"
            )));
        }
        let key_name = tokens
            .last()
            .cloned()
            .ok_or_else(|| InputError::InvalidHotkey("missing key".to_string()))?;
        if Modifier::from_name(&key_name).is_some() {
            return Err(InputError::InvalidHotkey(format!(
                "hotkey {text:?} has no non-modifier key"
            )));
        }
        let key =
            parse_named_key(&key_name).ok_or_else(|| InputError::UnknownKey(key_name.clone()))?;
        let mut modifiers = Vec::new();
        for token in &tokens[..tokens.len() - 1] {
            let modifier = Modifier::from_name(token).ok_or_else(|| {
                InputError::InvalidHotkey(format!("{token:?} is not a modifier in {text:?}"))
            })?;
            if modifiers.contains(&modifier) {
                return Err(InputError::InvalidHotkey(format!(
                    "duplicate modifier {modifier:?} in {text:?}"
                )));
            }
            modifiers.push(modifier);
        }
        Ok(Self::new(modifiers, key))
    }
}

/// Parse a named key, single character, digit, F-key or modifier name.
pub fn parse_named_key(name: &str) -> Option<KeySpec> {
    let lower = name.trim().to_ascii_lowercase();
    let simple = match lower.as_str() {
        "backspace" | "back" => Some(KeySpec::new(0x08, false)),
        "tab" => Some(KeySpec::new(0x09, false)),
        "enter" | "return" => Some(KeySpec::new(0x0D, false)),
        "shift" => Some(Modifier::Shift.key()),
        "ctrl" | "control" | "ctl" => Some(Modifier::Ctrl.key()),
        "alt" | "option" | "menu" => Some(KeySpec::new(0x12, false)),
        "pause" => Some(KeySpec::new(0x13, false)),
        "capslock" | "caps_lock" => Some(KeySpec::new(0x14, false)),
        "escape" | "esc" => Some(KeySpec::new(0x1B, false)),
        "space" | "spacebar" => Some(KeySpec::new(0x20, false)),
        "pageup" | "page_up" | "pgup" => Some(KeySpec::new(0x21, true)),
        "pagedown" | "page_down" | "pgdn" => Some(KeySpec::new(0x22, true)),
        "end" => Some(KeySpec::new(0x23, true)),
        "home" => Some(KeySpec::new(0x24, true)),
        "left" | "arrowleft" | "arrow_left" => Some(KeySpec::new(0x25, true)),
        "up" | "arrowup" | "arrow_up" => Some(KeySpec::new(0x26, true)),
        "right" | "arrowright" | "arrow_right" => Some(KeySpec::new(0x27, true)),
        "down" | "arrowdown" | "arrow_down" => Some(KeySpec::new(0x28, true)),
        "insert" | "ins" => Some(KeySpec::new(0x2D, true)),
        "delete" | "del" => Some(KeySpec::new(0x2E, true)),
        "win" | "windows" | "meta" | "super" | "lwin" => Some(Modifier::Win.key()),
        "rwin" => Some(KeySpec::new(0x5C, true)),
        "apps" | "contextmenu" | "menu_key" => Some(KeySpec::new(0x5D, true)),
        "numlock" | "num_lock" => Some(KeySpec::new(0x90, true)),
        "scrolllock" | "scroll_lock" => Some(KeySpec::new(0x91, false)),
        "printscreen" | "print_screen" | "prtsc" => Some(KeySpec::new(0x2C, true)),
        "minus" | "-" => Some(KeySpec::new(0xBD, false)),
        "equal" | "equals" | "=" => Some(KeySpec::new(0xBB, false)),
        "plus" | "+" => Some(KeySpec::new(0xBB, false)),
        "comma" | "," => Some(KeySpec::new(0xBC, false)),
        "period" | "." => Some(KeySpec::new(0xBE, false)),
        "slash" | "/" => Some(KeySpec::new(0xBF, false)),
        "backslash" | "\\" => Some(KeySpec::new(0xDC, false)),
        "semicolon" | ";" => Some(KeySpec::new(0xBA, false)),
        "quote" | "'" => Some(KeySpec::new(0xDE, false)),
        "backtick" | "`" => Some(KeySpec::new(0xC0, false)),
        "leftbracket" | "[" => Some(KeySpec::new(0xDB, false)),
        "rightbracket" | "]" => Some(KeySpec::new(0xDD, false)),
        _ => None,
    };
    if simple.is_some() {
        return simple;
    }
    if let Some(rest) = lower.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(KeySpec::new(0x70 + n - 1, false));
            }
        }
    }
    if lower.chars().count() == 1 {
        let ch = lower.chars().next()?;
        if ch.is_ascii_alphanumeric() {
            return Some(KeySpec::new(ch.to_ascii_uppercase() as u16, false));
        }
    }
    None
}

/// One high-level input operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputOp {
    KeyDown(KeySpec),
    KeyUp(KeySpec),
    Tap(KeySpec),
    Hotkey(Hotkey),
    Text(String),
    MoveAbsolute {
        normalized_x: u16,
        normalized_y: u16,
    },
    MoveRelative {
        dx: i32,
        dy: i32,
    },
    ButtonDown(MouseButton),
    ButtonUp(MouseButton),
    Wheel {
        delta: i32,
        horizontal: bool,
    },
}

/// A platform-neutral input record sent to a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendRecord {
    Key {
        vk: u16,
        scan: u16,
        extended: bool,
        key_up: bool,
        unicode: bool,
    },
    MouseMoveAbsolute {
        normalized_x: u16,
        normalized_y: u16,
    },
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    MouseWheel {
        delta: i32,
        horizontal: bool,
    },
}

impl SendRecord {
    pub fn is_key_down(self) -> bool {
        matches!(self, Self::Key { key_up: false, .. })
    }

    pub fn is_key_up(self) -> bool {
        matches!(self, Self::Key { key_up: true, .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimedOp {
    op: InputOp,
    delay_ms: u64,
}

/// One record with the wait that precedes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledRecord {
    pub record: SendRecord,
    pub wait_ms_before: u64,
}

/// An ordered input sequence with optional delays and an overall deadline.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputBatch {
    ops: Vec<TimedOp>,
    deadline_ms: Option<u64>,
}

impl InputBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an operation with no delay before it.
    pub fn push(mut self, op: InputOp) -> Self {
        self.ops.push(TimedOp { op, delay_ms: 0 });
        self
    }

    /// Wait `delay_ms` before the next operation pushed.
    pub fn push_after(mut self, delay_ms: u64, op: InputOp) -> Self {
        self.ops.push(TimedOp { op, delay_ms });
        self
    }

    pub fn key(mut self, name: &str) -> Result<Self, InputError> {
        let key = parse_named_key(name).ok_or_else(|| InputError::UnknownKey(name.to_string()))?;
        self.ops.push(TimedOp {
            op: InputOp::Tap(key),
            delay_ms: 0,
        });
        Ok(self)
    }

    pub fn key_after(mut self, delay_ms: u64, name: &str) -> Result<Self, InputError> {
        let key = parse_named_key(name).ok_or_else(|| InputError::UnknownKey(name.to_string()))?;
        self.ops.push(TimedOp {
            op: InputOp::Tap(key),
            delay_ms,
        });
        Ok(self)
    }

    pub fn hotkey(mut self, combo: &str) -> Result<Self, InputError> {
        let hotkey = Hotkey::parse(combo)?;
        self.ops.push(TimedOp {
            op: InputOp::Hotkey(hotkey),
            delay_ms: 0,
        });
        Ok(self)
    }

    pub fn text(mut self, text: &str) -> Result<Self, InputError> {
        if text.is_empty() {
            return Err(InputError::EmptyText);
        }
        self.ops.push(TimedOp {
            op: InputOp::Text(text.to_string()),
            delay_ms: 0,
        });
        Ok(self)
    }

    /// Type text with optional select-all replacement and per-character
    /// interval. `replace` with empty text clears the selected content.
    pub fn text_with_options(
        mut self,
        text: &str,
        replace: bool,
        interval_ms: Option<u64>,
    ) -> Result<Self, InputError> {
        if replace {
            self = self.hotkey("ctrl+a")?;
        }
        if text.is_empty() {
            if replace {
                self = self.key("delete")?;
                return Ok(self);
            }
            return Err(InputError::EmptyText);
        }
        let interval = interval_ms
            .unwrap_or(0)
            .min(crate::types::MAX_TYPE_INTERVAL_MS);
        if interval == 0 {
            self.ops.push(TimedOp {
                op: InputOp::Text(text.to_string()),
                delay_ms: 0,
            });
        } else {
            for (index, ch) in text.chars().enumerate() {
                self.ops.push(TimedOp {
                    op: InputOp::Text(ch.to_string()),
                    delay_ms: if index == 0 { 0 } else { interval },
                });
            }
        }
        Ok(self)
    }

    pub fn move_pointer(
        mut self,
        desktop: &VirtualDesktop,
        point: Point,
    ) -> Result<Self, InputError> {
        let (nx, ny) = desktop
            .point_to_normalized(point)
            .ok_or(InputError::OutsideDesktop(point))?;
        self.ops.push(TimedOp {
            op: InputOp::MoveAbsolute {
                normalized_x: nx,
                normalized_y: ny,
            },
            delay_ms: 0,
        });
        Ok(self)
    }

    pub fn click_at(
        mut self,
        desktop: &VirtualDesktop,
        point: Point,
        button: MouseButton,
        count: u32,
    ) -> Result<Self, InputError> {
        let (nx, ny) = desktop
            .point_to_normalized(point)
            .ok_or(InputError::OutsideDesktop(point))?;
        self.ops.push(TimedOp {
            op: InputOp::MoveAbsolute {
                normalized_x: nx,
                normalized_y: ny,
            },
            delay_ms: 0,
        });
        for _ in 0..count.max(1) {
            self.ops.push(TimedOp {
                op: InputOp::ButtonDown(button),
                delay_ms: 0,
            });
            self.ops.push(TimedOp {
                op: InputOp::ButtonUp(button),
                delay_ms: 0,
            });
        }
        Ok(self)
    }

    pub fn drag(
        self,
        desktop: &VirtualDesktop,
        from: Point,
        to: Point,
        button: MouseButton,
    ) -> Result<Self, InputError> {
        self.drag_with_options(desktop, from, to, button, None, None)
    }

    /// Drag with optional duration and intermediate steps. Every step has its
    /// wait before the move; the button is released even if a coordinate
    /// cannot be mapped while building the batch.
    pub fn drag_with_options(
        mut self,
        desktop: &VirtualDesktop,
        from: Point,
        to: Point,
        button: MouseButton,
        duration_ms: Option<u64>,
        steps: Option<u32>,
    ) -> Result<Self, InputError> {
        let (fx, fy) = desktop
            .point_to_normalized(from)
            .ok_or(InputError::OutsideDesktop(from))?;
        self.ops.push(TimedOp {
            op: InputOp::MoveAbsolute {
                normalized_x: fx,
                normalized_y: fy,
            },
            delay_ms: 0,
        });
        self.ops.push(TimedOp {
            op: InputOp::ButtonDown(button),
            delay_ms: 0,
        });
        let steps = steps
            .unwrap_or(if duration_ms.is_some() { 12 } else { 1 })
            .clamp(1, crate::types::MAX_DRAG_STEPS);
        let step_delay = duration_ms
            .unwrap_or(0)
            .min(crate::types::MAX_DRAG_DURATION_MS)
            / u64::from(steps);
        for step in 1..=steps {
            let progress = f64::from(step) / f64::from(steps);
            let x = from.x + ((to.x - from.x) as f64 * progress).round() as i32;
            let y = from.y + ((to.y - from.y) as f64 * progress).round() as i32;
            let (nx, ny) = desktop
                .point_to_normalized(Point::new(x, y))
                .ok_or(InputError::OutsideDesktop(Point::new(x, y)))?;
            self.ops.push(TimedOp {
                op: InputOp::MoveAbsolute {
                    normalized_x: nx,
                    normalized_y: ny,
                },
                delay_ms: if step == 1 { 0 } else { step_delay },
            });
        }
        self.ops.push(TimedOp {
            op: InputOp::ButtonUp(button),
            delay_ms: if duration_ms.is_some() { step_delay } else { 0 },
        });
        Ok(self)
    }

    pub fn scroll_pointer(
        mut self,
        desktop: &VirtualDesktop,
        point: Point,
        delta: i32,
        horizontal: bool,
    ) -> Result<Self, InputError> {
        let (nx, ny) = desktop
            .point_to_normalized(point)
            .ok_or(InputError::OutsideDesktop(point))?;
        self.ops.push(TimedOp {
            op: InputOp::MoveAbsolute {
                normalized_x: nx,
                normalized_y: ny,
            },
            delay_ms: 0,
        });
        self.ops.push(TimedOp {
            op: InputOp::Wheel { delta, horizontal },
            delay_ms: 0,
        });
        Ok(self)
    }

    pub fn with_deadline_ms(mut self, deadline_ms: u64) -> Self {
        self.deadline_ms = Some(deadline_ms);
        self
    }

    pub fn deadline_ms(&self) -> Option<u64> {
        self.deadline_ms
    }

    pub fn op_count(&self) -> usize {
        self.ops.len()
    }

    /// Validate that every mouse button pressed in this batch is released in
    /// order before the batch ends.
    ///
    /// A batch admission check: a dangling button-down is how a later action
    /// ends up dragging the desktop. Modifier/key downs are deliberately not
    /// required to be paired here because a caller may intentionally hold a
    /// key across calls; held buttons are never a valid resting state for a
    /// completed batch.
    pub fn validate_button_pairing(&self) -> Result<(), InputError> {
        let mut held: Vec<MouseButton> = Vec::new();
        for scheduled in self.scheduled_records() {
            match scheduled.record {
                SendRecord::MouseButton { button, down: true } => {
                    if held.contains(&button) {
                        return Err(InputError::UnpairedButton {
                            detail: format!("button {button:?} pressed twice without release"),
                        });
                    }
                    held.push(button);
                }
                SendRecord::MouseButton { button, down: false } => {
                    let Some(index) = held.iter().rposition(|b| *b == button) else {
                        return Err(InputError::UnpairedButton {
                            detail: format!("button {button:?} released without a press"),
                        });
                    };
                    held.remove(index);
                }
                _ => {}
            }
        }
        if let Some(button) = held.last() {
            return Err(InputError::UnpairedButton {
                detail: format!("button {button:?} is still held at the end of the batch"),
            });
        }
        Ok(())
    }

    /// Expand all operations into ordered records with their delays.
    pub fn scheduled_records(&self) -> Vec<ScheduledRecord> {
        let mut out = Vec::new();
        for timed in &self.ops {
            let records = expand_op(&timed.op);
            for (i, record) in records.into_iter().enumerate() {
                out.push(ScheduledRecord {
                    record,
                    wait_ms_before: if i == 0 { timed.delay_ms } else { 0 },
                });
            }
        }
        out
    }
}

fn key_record(key: KeySpec, key_up: bool) -> SendRecord {
    SendRecord::Key {
        vk: key.vk,
        scan: 0,
        extended: key.extended,
        key_up,
        unicode: false,
    }
}

fn expand_op(op: &InputOp) -> Vec<SendRecord> {
    match op {
        InputOp::KeyDown(key) => vec![key_record(*key, false)],
        InputOp::KeyUp(key) => vec![key_record(*key, true)],
        InputOp::Tap(key) => vec![key_record(*key, false), key_record(*key, true)],
        InputOp::Hotkey(hotkey) => {
            let mut out = Vec::new();
            for modifier in &hotkey.modifiers {
                out.push(key_record(modifier.key(), false));
            }
            out.push(key_record(hotkey.key, false));
            out.push(key_record(hotkey.key, true));
            for modifier in hotkey.modifiers.iter().rev() {
                out.push(key_record(modifier.key(), true));
            }
            out
        }
        InputOp::Text(text) => {
            let mut out = Vec::new();
            for unit in text.encode_utf16() {
                out.push(SendRecord::Key {
                    vk: 0,
                    scan: unit,
                    extended: false,
                    key_up: false,
                    unicode: true,
                });
                out.push(SendRecord::Key {
                    vk: 0,
                    scan: unit,
                    extended: false,
                    key_up: true,
                    unicode: true,
                });
            }
            out
        }
        InputOp::MoveAbsolute { normalized_x, normalized_y } => {
            vec![SendRecord::MouseMoveAbsolute {
                normalized_x: *normalized_x,
                normalized_y: *normalized_y,
            }]
        }
        InputOp::MoveRelative { dx, dy } => {
            vec![SendRecord::MouseMoveRelative { dx: *dx, dy: *dy }]
        }
        InputOp::ButtonDown(button) => {
            vec![SendRecord::MouseButton { button: *button, down: true }]
        }
        InputOp::ButtonUp(button) => vec![SendRecord::MouseButton { button: *button, down: false }],
        InputOp::Wheel { delta, horizontal } => vec![SendRecord::MouseWheel {
            delta: *delta,
            horizontal: *horizontal,
        }],
    }
}

/// Errors building or validating an input batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputError {
    UnknownKey(String),
    InvalidHotkey(String),
    EmptyText,
    OutsideDesktop(Point),
    DeadlineExceeded,
    NotReady,
    LedgerUnavailable,
    BackendUnavailable(String),
    /// A batch press/release pair is missing, duplicated or out of order.
    UnpairedButton {
        detail: String,
    },
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey(name) => write!(f, "unknown key name {name:?}"),
            Self::InvalidHotkey(detail) => write!(f, "invalid hotkey: {detail}"),
            Self::EmptyText => f.write_str("text input is empty"),
            Self::OutsideDesktop(point) => {
                write!(f, "point ({}, {}) is outside the virtual desktop", point.x, point.y)
            }
            Self::DeadlineExceeded => f.write_str("input deadline was exceeded"),
            Self::NotReady => f.write_str("input is not ready: cleanup is pending or failed"),
            Self::LedgerUnavailable => f.write_str("held-input ledger is unavailable"),
            Self::BackendUnavailable(detail) => write!(f, "input backend unavailable: {detail}"),
            Self::UnpairedButton { detail } => {
                write!(f, "unpaired mouse button in batch: {detail}")
            }
        }
    }
}

impl std::error::Error for InputError {}

/// Owner that held input; makes cleanup accountable to one session/run/step.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct InputOwner {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub step_index: Option<usize>,
}

impl InputOwner {
    pub fn new(
        session_id: Option<String>,
        run_id: Option<String>,
        step_index: Option<usize>,
    ) -> Self {
        Self { session_id, run_id, step_index }
    }

    pub fn session(id: impl Into<String>) -> Self {
        Self::new(Some(id.into()), None, None)
    }

    pub fn local_process() -> Self {
        Self::default()
    }

    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_step(mut self, step_index: usize) -> Self {
        self.step_index = Some(step_index);
        self
    }

    /// Stable key for logs and checkpoint records.
    pub fn key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.session_id.as_deref().unwrap_or("-"),
            self.run_id.as_deref().unwrap_or("-"),
            self.step_index
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_string())
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HeldKey {
    vk: u16,
    scan: u16,
    extended: bool,
    unicode: bool,
}

impl HeldKey {
    fn from_record(vk: u16, scan: u16, extended: bool, unicode: bool) -> Self {
        Self { vk, scan, extended, unicode }
    }

    fn release_record(&self) -> SendRecord {
        SendRecord::Key {
            vk: self.vk,
            scan: self.scan,
            extended: self.extended,
            key_up: true,
            unicode: self.unicode,
        }
    }

    fn is_modifier(&self) -> bool {
        !self.unicode && is_modifier_vk(self.vk)
    }
}

/// Snapshot of ledger state, used by tests, checkpoints and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeldInputSnapshot {
    pub buttons: Vec<MouseButton>,
    pub non_modifiers: Vec<u16>,
    pub modifiers: Vec<u16>,
    pub cleanup: CleanupState,
    pub active: bool,
}

/// Per-owner held input and cleanup state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldInputLedger {
    owners: HashMap<InputOwner, OwnerHeldInput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnerHeldInput {
    buttons: Vec<MouseButton>,
    non_modifiers: Vec<HeldKey>,
    modifiers: Vec<HeldKey>,
    cleanup: CleanupState,
}

impl Default for OwnerHeldInput {
    fn default() -> Self {
        Self {
            buttons: Vec::new(),
            non_modifiers: Vec::new(),
            modifiers: Vec::new(),
            cleanup: CleanupState::NotNeeded,
        }
    }
}

impl HeldInputLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record records that the backend confirmed it accepted.
    pub fn apply_accepted(&mut self, owner: &InputOwner, records: &[SendRecord]) {
        let state = self.owners.entry(owner.clone()).or_default();
        for record in records {
            match *record {
                SendRecord::Key {
                    vk,
                    scan,
                    extended,
                    key_up,
                    unicode,
                } => {
                    let key = HeldKey::from_record(vk, scan, extended, unicode);
                    if key_up {
                        Self::release_key(state, &key);
                    } else {
                        Self::press_key(state, key);
                    }
                }
                SendRecord::MouseButton { button, down } => {
                    if down {
                        if !state.buttons.contains(&button) {
                            state.buttons.push(button);
                        }
                    } else {
                        state.buttons.retain(|b| *b != button);
                    }
                }
                SendRecord::MouseMoveAbsolute { .. }
                | SendRecord::MouseMoveRelative { .. }
                | SendRecord::MouseWheel { .. } => {}
            }
        }
    }

    /// On an uncertain send, conservatively assume every down in the group
    /// may have happened and no up may have happened. Cleanup then releases
    /// those keys/buttons again; a duplicate key-up is harmless, a stuck key
    /// is not.
    pub fn apply_uncertain_group(&mut self, owner: &InputOwner, records: &[SendRecord]) {
        let state = self.owners.entry(owner.clone()).or_default();
        for record in records {
            match *record {
                SendRecord::Key {
                    vk,
                    scan,
                    extended,
                    key_up: false,
                    unicode,
                } => {
                    let key = HeldKey::from_record(vk, scan, extended, unicode);
                    Self::press_key(state, key);
                }
                SendRecord::MouseButton { button, down: true }
                    if !state.buttons.contains(&button) =>
                {
                    state.buttons.push(button);
                }
                _ => {}
            }
        }
    }

    fn press_key(state: &mut OwnerHeldInput, key: HeldKey) {
        let list = if key.is_modifier() {
            &mut state.modifiers
        } else {
            &mut state.non_modifiers
        };
        if !list.contains(&key) {
            list.push(key);
        }
    }

    fn release_key(state: &mut OwnerHeldInput, key: &HeldKey) {
        let list = if key.is_modifier() {
            &mut state.modifiers
        } else {
            &mut state.non_modifiers
        };
        if let Some(pos) = list.iter().rposition(|k| k == key) {
            list.remove(pos);
        }
    }

    /// The cleanup release records for an owner, in the mandated order:
    /// mouse buttons, then non-modifier keys (reverse press order), then
    /// modifiers (reverse press order).
    pub fn release_plan(&self, owner: &InputOwner) -> Vec<SendRecord> {
        let Some(state) = self.owners.get(owner) else {
            return Vec::new();
        };
        let mut plan = Vec::new();
        for button in state.buttons.iter().rev() {
            plan.push(SendRecord::MouseButton { button: *button, down: false });
        }
        for key in state.non_modifiers.iter().rev() {
            plan.push(key.release_record());
        }
        for key in state.modifiers.iter().rev() {
            plan.push(key.release_record());
        }
        plan
    }

    pub fn has_held_input(&self, owner: &InputOwner) -> bool {
        self.owners.get(owner).is_some_and(|s| {
            !s.buttons.is_empty() || !s.non_modifiers.is_empty() || !s.modifiers.is_empty()
        })
    }

    pub fn snapshot(&self, owner: &InputOwner) -> HeldInputSnapshot {
        let Some(state) = self.owners.get(owner) else {
            return HeldInputSnapshot::default();
        };
        HeldInputSnapshot {
            buttons: state.buttons.clone(),
            non_modifiers: state.non_modifiers.iter().map(|k| k.vk).collect(),
            modifiers: state.modifiers.iter().map(|k| k.vk).collect(),
            cleanup: state.cleanup,
            active: !state.buttons.is_empty()
                || !state.non_modifiers.is_empty()
                || !state.modifiers.is_empty(),
        }
    }

    pub fn cleanup_state(&self, owner: &InputOwner) -> CleanupState {
        self.owners
            .get(owner)
            .map(|s| s.cleanup)
            .unwrap_or(CleanupState::NotNeeded)
    }

    /// Aggregate cleanup state across owners. A block wins over success:
    /// `Failed` and `Unknown` outrank `Pending`, which outranks `Completed`.
    pub fn overall_cleanup_state(&self) -> CleanupState {
        let mut state = CleanupState::NotNeeded;
        for owner in self.owners.values() {
            state = match (state, owner.cleanup) {
                (CleanupState::Failed, _) | (_, CleanupState::Failed) => CleanupState::Failed,
                (CleanupState::Unknown, _) | (_, CleanupState::Unknown) => CleanupState::Unknown,
                (CleanupState::Pending, _) | (_, CleanupState::Pending) => CleanupState::Pending,
                (CleanupState::Completed, _) | (_, CleanupState::Completed) => {
                    CleanupState::Completed
                }
                _ => CleanupState::NotNeeded,
            };
        }
        state
    }

    /// True when no owner has a blocking cleanup state.
    pub fn is_ready(&self) -> bool {
        !self
            .owners
            .values()
            .any(|state| state.cleanup.blocks_new_input())
    }

    /// True when this owner may start a batch.
    pub fn owner_is_ready(&self, owner: &InputOwner) -> bool {
        self.is_ready()
            && !self
                .owners
                .get(owner)
                .is_some_and(|state| state.cleanup.blocks_new_input())
    }

    fn set_cleanup(&mut self, owner: &InputOwner, cleanup: CleanupState) {
        let state = self.owners.entry(owner.clone()).or_default();
        state.cleanup = cleanup;
    }

    fn clear_if_empty(&mut self, owner: &InputOwner, cleanup: CleanupState) {
        let empty = self.owners.get(owner).is_none_or(|state| {
            state.buttons.is_empty() && state.non_modifiers.is_empty() && state.modifiers.is_empty()
        });
        let state = self.owners.entry(owner.clone()).or_default();
        state.cleanup = cleanup;
        if empty && !cleanup.blocks_new_input() {
            self.owners.remove(owner);
        }
    }
}

/// Raw backend result for one `send` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendSendOutcome {
    /// The backend reported how many leading records it inserted.
    Sent { inserted: usize },
    /// The backend failed and reported how many leading records it inserted.
    Failed { inserted: usize, detail: String },
    /// The backend could not establish whether the call reached the OS.
    Uncertain { detail: String },
}

impl BackendSendOutcome {
    pub fn complete(count: usize) -> Self {
        Self::Sent { inserted: count }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self::Failed {
            inserted: 0,
            detail: detail.into(),
        }
    }
}

/// Native input syscall boundary (`SendInput` on Windows; a fake in tests).
pub trait InputBackend: Send + Sync {
    fn send(&self, records: &[SendRecord]) -> BackendSendOutcome;
    fn backend_name(&self) -> &'static str {
        "native"
    }

    /// Final pointer position after a batch, when the backend can read it.
    fn cursor_position(&self) -> Option<Point> {
        None
    }
}

/// Waiting boundary, so timing tests never sleep.
pub trait InputSleeper: Send + Sync {
    fn sleep_ms(&self, ms: u64);
}

/// Real sleep for the native backend; deadlines are checked between waits.
#[derive(Debug, Default)]
pub struct ThreadSleeper;

impl InputSleeper for ThreadSleeper {
    fn sleep_ms(&self, ms: u64) {
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}

/// How a batch's delivery ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDisposition {
    /// Every requested record was accepted by the backend.
    Complete,
    /// A leading prefix was accepted, the rest was not.
    Partial,
    /// Nothing was accepted; the batch was not delivered.
    NotDelivered,
    /// The backend could not say how much was accepted.
    Uncertain,
    /// The overall deadline elapsed before the next group could be sent.
    TimedOut,
}

impl InputDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::NotDelivered => "not_delivered",
            Self::Uncertain => "uncertain",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn may_have_mutated(self) -> bool {
        !matches!(self, Self::NotDelivered)
    }

    pub fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

/// Outcome of `cleanup` or automatic post-failure cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupReport {
    pub state: CleanupState,
    pub accepted: AcceptedInputPrefix,
    pub detail: Option<String>,
}

/// Complete result of executing one batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputOutcome {
    pub accepted: AcceptedInputPrefix,
    pub disposition: InputDisposition,
    pub cleanup: CleanupState,
    pub detail: Option<String>,
    pub native_backend: String,
    /// Pointer position read back from the native backend after dispatch.
    pub pointer_after: Option<Point>,
}

impl InputOutcome {
    pub fn is_complete(&self) -> bool {
        self.disposition.is_complete()
    }
}

/// Executes bounded input batches against one backend and owns the ledger.
pub struct InputService {
    backend: Arc<dyn InputBackend>,
    sleeper: Arc<dyn InputSleeper>,
    ledger: Mutex<HeldInputLedger>,
    max_chunk: usize,
}

impl InputService {
    pub fn new(backend: Arc<dyn InputBackend>) -> Self {
        Self::with_sleeper(backend, Arc::new(ThreadSleeper))
    }

    pub fn with_sleeper(backend: Arc<dyn InputBackend>, sleeper: Arc<dyn InputSleeper>) -> Self {
        Self {
            backend,
            sleeper,
            ledger: Mutex::new(HeldInputLedger::new()),
            max_chunk: MAX_SEND_CHUNK,
        }
    }

    pub fn with_max_chunk(mut self, max_chunk: usize) -> Self {
        self.max_chunk = max_chunk.max(1);
        self
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    /// Whether a new input batch may be dispatched.
    pub fn input_ready(&self) -> bool {
        match self.ledger.lock() {
            Ok(ledger) => ledger.is_ready(),
            Err(_) => false,
        }
    }

    /// Aggregate held-input cleanup state for preflight and step evidence.
    pub fn cleanup_state(&self) -> CleanupState {
        match self.ledger.lock() {
            Ok(ledger) => ledger.overall_cleanup_state(),
            Err(_) => CleanupState::Unknown,
        }
    }

    pub fn ledger_snapshot(&self, owner: &InputOwner) -> Option<HeldInputSnapshot> {
        self.ledger.lock().ok().map(|ledger| ledger.snapshot(owner))
    }

    pub fn is_owner_ready(&self, owner: &InputOwner) -> bool {
        match self.ledger.lock() {
            Ok(ledger) => ledger.owner_is_ready(owner),
            Err(_) => false,
        }
    }

    /// Send a batch for `owner`. Never claims completion past the accepted
    /// prefix; any partial, uncertain or timed-out batch triggers cleanup for
    /// the records that may be held.
    pub fn execute(
        &self,
        owner: &InputOwner,
        batch: &InputBatch,
    ) -> Result<InputOutcome, InputError> {
        if !self.is_owner_ready(owner) {
            return Err(InputError::NotReady);
        }
        let scheduled = batch.scheduled_records();
        let total = scheduled.len();
        let mut accepted = 0usize;
        let mut disposition = InputDisposition::Complete;
        let mut detail: Option<String> = None;
        let mut elapsed_ms = 0u64;
        let deadline = batch.deadline_ms();
        let mut index = 0usize;
        let mut held_group: Vec<SendRecord> = Vec::new();

        while index < scheduled.len() {
            let wait = scheduled[index].wait_ms_before;
            if wait > 0 && !held_group.is_empty() {
                // Delay belongs to the next group; flush the current one.
                match self.send_group(owner, &held_group, &mut accepted)? {
                    GroupResult::Complete => {}
                    GroupResult::Stop {
                        disposition: stop,
                        detail: stop_detail,
                    } => {
                        disposition = stop;
                        detail = stop_detail;
                        held_group.clear();
                        break;
                    }
                }
                held_group.clear();
            }
            if wait > 0 {
                if let Some(limit) = deadline {
                    if elapsed_ms.saturating_add(wait) > limit {
                        disposition = InputDisposition::TimedOut;
                        detail = Some(format!(
                            "next input wait of {wait} ms would pass the {limit} ms deadline"
                        ));
                        break;
                    }
                }
                self.sleeper.sleep_ms(wait);
                elapsed_ms = elapsed_ms.saturating_add(wait);
            }
            if let Some(limit) = deadline {
                if elapsed_ms > limit {
                    disposition = InputDisposition::TimedOut;
                    detail = Some(format!("deadline of {limit} ms elapsed before sending"));
                    break;
                }
            }
            held_group.push(scheduled[index].record);
            index += 1;
            let next_wait = scheduled.get(index).map(|s| s.wait_ms_before).unwrap_or(0);
            if held_group.len() >= self.max_chunk || (next_wait > 0 && !held_group.is_empty()) {
                match self.send_group(owner, &held_group, &mut accepted)? {
                    GroupResult::Complete => {}
                    GroupResult::Stop {
                        disposition: stop,
                        detail: stop_detail,
                    } => {
                        disposition = stop;
                        detail = stop_detail;
                        held_group.clear();
                        break;
                    }
                }
                held_group.clear();
            }
        }
        // A trailing partial group can only exist if the loop ended normally
        // after a delay? Every added record triggers flush when next_wait > 0
        // or at end of input; handle the final group here for clarity.
        if !held_group.is_empty() && disposition.is_complete() {
            match self.send_group(owner, &held_group, &mut accepted)? {
                GroupResult::Complete => {}
                GroupResult::Stop {
                    disposition: stop,
                    detail: stop_detail,
                } => {
                    disposition = stop;
                    detail = stop_detail;
                }
            }
        }

        let cleanup = if disposition.is_complete() {
            CleanupState::NotNeeded
        } else {
            self.cleanup_after_failure(owner)
        };
        let pointer_after = if accepted > 0 {
            self.backend.cursor_position()
        } else {
            None
        };
        Ok(InputOutcome {
            accepted: AcceptedInputPrefix::new(total, accepted),
            disposition,
            cleanup,
            detail,
            native_backend: self.backend.backend_name().to_string(),
            pointer_after,
        })
    }

    fn send_group(
        &self,
        owner: &InputOwner,
        group: &[SendRecord],
        accepted: &mut usize,
    ) -> Result<GroupResult, InputError> {
        let outcome = self.backend.send(group);
        match outcome {
            BackendSendOutcome::Sent { inserted } => {
                let n = inserted.min(group.len());
                if n > 0 {
                    let mut ledger = self
                        .ledger
                        .lock()
                        .map_err(|_| InputError::LedgerUnavailable)?;
                    ledger.apply_accepted(owner, &group[..n]);
                }
                *accepted += n;
                if n == group.len() {
                    Ok(GroupResult::Complete)
                } else {
                    let disposition = if *accepted > 0 {
                        InputDisposition::Partial
                    } else {
                        InputDisposition::NotDelivered
                    };
                    Ok(GroupResult::Stop {
                        disposition,
                        detail: Some(format!(
                            "backend accepted {n} of {} records in the group",
                            group.len()
                        )),
                    })
                }
            }
            BackendSendOutcome::Failed { inserted, detail } => {
                let n = inserted.min(group.len());
                if n > 0 {
                    let mut ledger = self
                        .ledger
                        .lock()
                        .map_err(|_| InputError::LedgerUnavailable)?;
                    ledger.apply_accepted(owner, &group[..n]);
                }
                *accepted += n;
                let disposition = if *accepted > 0 {
                    InputDisposition::Partial
                } else {
                    InputDisposition::NotDelivered
                };
                Ok(GroupResult::Stop {
                    disposition,
                    detail: Some(detail),
                })
            }
            BackendSendOutcome::Uncertain { detail } => {
                {
                    let mut ledger = self
                        .ledger
                        .lock()
                        .map_err(|_| InputError::LedgerUnavailable)?;
                    ledger.apply_uncertain_group(owner, group);
                }
                Ok(GroupResult::Stop {
                    disposition: InputDisposition::Uncertain,
                    detail: Some(detail),
                })
            }
        }
    }

    fn cleanup_after_failure(&self, owner: &InputOwner) -> CleanupState {
        let plan = match self.ledger.lock() {
            Ok(ledger) => ledger.release_plan(owner),
            Err(_) => return CleanupState::Failed,
        };
        if plan.is_empty() {
            return CleanupState::NotNeeded;
        }
        self.send_cleanup(owner, &plan).state
    }

    /// Release every held button/key for `owner` in cleanup order. On failure
    /// the remaining held input is retained and the ledger stays blocked.
    pub fn cleanup(&self, owner: &InputOwner) -> CleanupReport {
        let plan = match self.ledger.lock() {
            Ok(ledger) => ledger.release_plan(owner),
            Err(_) => {
                return CleanupReport {
                    state: CleanupState::Failed,
                    accepted: AcceptedInputPrefix::new(0, 0),
                    detail: Some("held-input ledger is unavailable".to_string()),
                }
            }
        };
        if plan.is_empty() {
            if let Ok(mut ledger) = self.ledger.lock() {
                ledger.clear_if_empty(owner, CleanupState::NotNeeded);
            }
            return CleanupReport {
                state: CleanupState::NotNeeded,
                accepted: AcceptedInputPrefix::new(0, 0),
                detail: None,
            };
        }
        self.send_cleanup(owner, &plan)
    }

    fn send_cleanup(&self, owner: &InputOwner, plan: &[SendRecord]) -> CleanupReport {
        let total = plan.len();
        let mut accepted = 0usize;
        let mut detail = None;
        let mut failed = false;
        for chunk in plan.chunks(self.max_chunk) {
            match self.backend.send(chunk) {
                BackendSendOutcome::Sent { inserted } => {
                    let n = inserted.min(chunk.len());
                    let prefix = &chunk[..n];
                    if let Ok(mut ledger) = self.ledger.lock() {
                        ledger.apply_accepted(owner, prefix);
                    }
                    accepted += n;
                    if n < chunk.len() {
                        failed = true;
                        detail = Some(format!(
                            "cleanup accepted {n} of {} release records",
                            chunk.len()
                        ));
                        break;
                    }
                }
                BackendSendOutcome::Failed { inserted, detail: why } => {
                    let n = inserted.min(chunk.len());
                    let prefix = &chunk[..n];
                    if let Ok(mut ledger) = self.ledger.lock() {
                        ledger.apply_accepted(owner, prefix);
                    }
                    accepted += n;
                    failed = true;
                    detail = Some(why);
                    break;
                }
                BackendSendOutcome::Uncertain { detail: why } => {
                    failed = true;
                    detail = Some(why);
                    break;
                }
            }
        }
        let remaining = match self.ledger.lock() {
            Ok(ledger) => ledger.has_held_input(owner),
            Err(_) => true,
        };
        let state = if !failed && !remaining {
            CleanupState::Completed
        } else if accepted > 0 {
            CleanupState::Pending
        } else {
            CleanupState::Failed
        };
        if let Ok(mut ledger) = self.ledger.lock() {
            if state == CleanupState::Completed {
                ledger.clear_if_empty(owner, CleanupState::Completed);
            } else {
                ledger.set_cleanup(owner, state);
            }
        }
        CleanupReport {
            state,
            accepted: AcceptedInputPrefix::new(total, accepted),
            detail,
        }
    }

    /// Release all owners' held input (used on shutdown). Returns false if
    /// any cleanup remains blocked.
    pub fn cleanup_all(&self) -> bool {
        let owners: Vec<InputOwner> = match self.ledger.lock() {
            Ok(ledger) => ledger.owners.keys().cloned().collect(),
            Err(_) => return false,
        };
        let mut ready = true;
        for owner in owners {
            let report = self.cleanup(&owner);
            if report.state.blocks_new_input() {
                ready = false;
            }
        }
        ready && self.input_ready()
    }
}

enum GroupResult {
    Complete,
    Stop {
        disposition: InputDisposition,
        detail: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{DisplayGeometry, DisplayInfo};
    use crate::platform_windows::capture::VirtualDesktop;

    struct FakeBackend {
        /// Per-call scripted outcome in call order; when exhausted, sends
        /// everything.
        script: Mutex<Vec<BackendSendOutcome>>,
        calls: Mutex<Vec<Vec<SendRecord>>>,
        cursor: Mutex<Option<Point>>,
    }

    impl FakeBackend {
        fn new(mut script: Vec<BackendSendOutcome>) -> Arc<Self> {
            script.reverse();
            Arc::new(Self {
                script: Mutex::new(script),
                calls: Mutex::new(Vec::new()),
                cursor: Mutex::new(None),
            })
        }

        fn with_cursor(self: Arc<Self>, point: Point) -> Arc<Self> {
            *self.cursor.lock().unwrap_or_else(|e| e.into_inner()) = Some(point);
            self
        }

        fn calls(&self) -> Vec<Vec<SendRecord>> {
            self.calls.lock().map(|c| c.clone()).unwrap_or_default()
        }
    }

    impl InputBackend for FakeBackend {
        fn send(&self, records: &[SendRecord]) -> BackendSendOutcome {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(records.to_vec());
            }
            let next = self.script.lock().ok().and_then(|mut script| script.pop());
            match next {
                Some(outcome) => outcome,
                None => BackendSendOutcome::Sent { inserted: records.len() },
            }
        }

        fn backend_name(&self) -> &'static str {
            "fake"
        }

        fn cursor_position(&self) -> Option<Point> {
            *self.cursor.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    struct FakeSleeper {
        waits: Mutex<Vec<u64>>,
    }

    impl FakeSleeper {
        fn new() -> Arc<Self> {
            Arc::new(Self { waits: Mutex::new(Vec::new()) })
        }
        fn waits(&self) -> Vec<u64> {
            self.waits.lock().map(|w| w.clone()).unwrap_or_default()
        }
    }

    impl InputSleeper for FakeSleeper {
        fn sleep_ms(&self, ms: u64) {
            if let Ok(mut waits) = self.waits.lock() {
                waits.push(ms);
            }
        }
    }

    fn desktop() -> VirtualDesktop {
        VirtualDesktop::from_geometry(DisplayGeometry::new(vec![
            DisplayInfo::new(-1920, 0, 1920, 1080).named("left"),
            DisplayInfo::new(0, 0, 2560, 1440).primary().named("main"),
        ]))
        .expect("desktop")
    }

    fn owner() -> InputOwner {
        InputOwner::session("session-1")
            .with_run("run-1")
            .with_step(2)
    }

    #[test]
    fn named_keys_and_hotkeys_expand_in_order() {
        let key = parse_named_key("Enter").expect("enter");
        assert_eq!(key, KeySpec::new(0x0D, false));
        assert!(parse_named_key("F12").is_some());
        assert!(parse_named_key("left").expect("left").extended);
        assert!(parse_named_key("nope").is_none());

        let hotkey = Hotkey::parse("shift+ctrl+s").expect("hotkey");
        assert_eq!(hotkey.modifiers, vec![Modifier::Ctrl, Modifier::Shift]);
        assert_eq!(hotkey.key.vk, b'S' as u16);
        assert!(Hotkey::parse("ctrl+shift").is_err());
        assert!(Hotkey::parse("ctrl+shift+bogus").is_err());
    }

    #[test]
    fn hotkey_synthesizes_modifier_key_order_and_release_reverse() {
        let backend = FakeBackend::new(vec![]);
        let service = InputService::new(backend.clone());
        let batch = InputBatch::new().hotkey("ctrl+shift+s").expect("batch");
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        let records = backend.calls().concat();
        let keys: Vec<(u16, bool)> = records
            .iter()
            .filter_map(|r| match r {
                SendRecord::Key { vk, key_up, .. } => Some((*vk, *key_up)),
                _ => None,
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                (0x11, false),
                (0x10, false),
                (b'S' as u16, false),
                (b'S' as u16, true),
                (0x10, true),
                (0x11, true),
            ]
        );
    }

    #[test]
    fn unicode_text_emits_utf16_surrogate_pairs() {
        // U+1F600 GRINNING FACE encodes as D83D DE00.
        let batch = InputBatch::new().text("A\u{1F600}").expect("batch");
        let records = batch.scheduled_records();
        let units: Vec<(u16, bool, bool)> = records
            .iter()
            .map(|s| match s.record {
                SendRecord::Key { vk, scan, unicode, key_up, .. } => {
                    assert_eq!(vk, 0);
                    (scan, unicode, key_up)
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            units,
            vec![
                (0x0041, true, false),
                (0x0041, true, true),
                (0xD83D, true, false),
                (0xD83D, true, true),
                (0xDE00, true, false),
                (0xDE00, true, true),
            ]
        );
    }

    #[test]
    fn absolute_input_normalizes_to_virtual_desktop_with_negative_origin() {
        let desktop = desktop();
        let point = Point::new(-960, 540);
        let batch = InputBatch::new()
            .click_at(&desktop, point, MouseButton::Left, 1)
            .expect("click");
        let records = batch.scheduled_records();
        let first = records[0].record;
        let (nx, ny) = match first {
            SendRecord::MouseMoveAbsolute { normalized_x, normalized_y } => {
                (normalized_x, normalized_y)
            }
            other => panic!("expected move, got {other:?}"),
        };
        // Round trip lands within one pixel of the requested point.
        let landed = desktop.normalized_to_point(nx, ny).expect("landed");
        assert!((landed.x - point.x).abs() <= 1);
        assert!((landed.y - point.y).abs() <= 1);
        assert!(InputBatch::new()
            .click_at(&desktop, Point::new(5000, 0), MouseButton::Left, 1)
            .is_err());
    }

    #[test]
    fn batches_split_at_max_chunk_without_reordering() {
        let backend = FakeBackend::new(vec![]);
        let service = InputService::new(backend.clone()).with_max_chunk(4);
        let batch = InputBatch::new()
            .text("abcdef")
            .expect("text") // 12 records
            .key("enter")
            .expect("enter"); // 2 records => 14
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(14, 14));
        let calls = backend.calls();
        assert_eq!(calls.iter().map(Vec::len).collect::<Vec<_>>(), vec![4, 4, 4, 2]);
        let flattened: Vec<SendRecord> = calls.concat();
        assert_eq!(
            flattened,
            batch
                .scheduled_records()
                .into_iter()
                .map(|s| s.record)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn partial_backend_acceptance_reports_prefix_and_blocks_until_cleaned() {
        let backend = FakeBackend::new(vec![BackendSendOutcome::Failed {
            inserted: 2,
            detail: "SendInput inserted 2 then failed".to_string(),
        }]);
        let service = InputService::new(backend.clone());
        // keydown(ctrl), keydown(s), keyup(s), keyup(ctrl)
        let batch = InputBatch::new().hotkey("ctrl+s").expect("hotkey");
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert_eq!(outcome.disposition, InputDisposition::Partial);
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(4, 2));
        assert!(outcome.accepted.is_partial());
        // Failed group accepted ctrl down and s down, so cleanup releases
        // them in reverse press order (s first, then ctrl) and completes.
        assert_eq!(outcome.cleanup, CleanupState::Completed);
        assert!(service.input_ready());
        assert!(!service.ledger_snapshot(&owner()).expect("snapshot").active);
        let calls = backend.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1],
            vec![
                SendRecord::Key {
                    vk: b'S' as u16,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false,
                },
                SendRecord::Key {
                    vk: 0x11,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false,
                },
            ]
        );
    }

    #[test]
    fn failed_cleanup_blocks_new_input_until_retry_succeeds() {
        // First call partial (leaves ctrl + s held), cleanup send fails,
        // next cleanup retry succeeds.
        let backend = FakeBackend::new(vec![
            BackendSendOutcome::Sent { inserted: 2 },
            BackendSendOutcome::Failed {
                inserted: 0,
                detail: "cleanup blocked".to_string(),
            },
            BackendSendOutcome::Sent { inserted: 2 },
        ]);
        let service = InputService::new(backend.clone());
        let batch = InputBatch::new().hotkey("ctrl+s").expect("hotkey");
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert_eq!(outcome.disposition, InputDisposition::Partial);
        assert_eq!(outcome.cleanup, CleanupState::Failed);
        assert!(!service.input_ready());
        let err = service
            .execute(&owner(), &InputBatch::new().key("enter").expect("key"))
            .expect_err("blocked input must be refused");
        assert_eq!(err, InputError::NotReady);
        // Retry cleanup: press order ctrl, s => release reverse s then ctrl.
        let report = service.cleanup(&owner());
        assert_eq!(report.state, CleanupState::Completed);
        assert!(service.input_ready());
        assert_eq!(
            backend.calls()[2],
            vec![
                SendRecord::Key {
                    vk: b'S' as u16,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false,
                },
                SendRecord::Key {
                    vk: 0x11,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false,
                },
            ]
        );
        // Now a new batch is accepted.
        let outcome = service
            .execute(&owner(), &InputBatch::new().key("enter").expect("key"))
            .expect("execute after cleanup");
        assert!(outcome.is_complete());
    }

    #[test]
    fn cleanup_order_is_buttons_then_nonmodifiers_then_modifiers_reverse() {
        let backend = FakeBackend::new(vec![]);
        let service = InputService::new(backend.clone());
        let batch = InputBatch::new()
            .push(InputOp::KeyDown(KeySpec::new(0x11, false))) // ctrl
            .push(InputOp::KeyDown(KeySpec::new(b'A' as u16, false)))
            .push(InputOp::KeyDown(KeySpec::new(0x10, false))) // shift
            .push(InputOp::KeyDown(KeySpec::new(b'B' as u16, false)))
            .push(InputOp::ButtonDown(MouseButton::Left))
            .push(InputOp::ButtonDown(MouseButton::Right));
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        let snapshot = service.ledger_snapshot(&owner()).expect("snapshot");
        assert_eq!(snapshot.buttons, vec![MouseButton::Left, MouseButton::Right]);
        assert_eq!(snapshot.non_modifiers, vec![b'A' as u16, b'B' as u16]);
        assert_eq!(snapshot.modifiers, vec![0x11, 0x10]);

        let report = service.cleanup(&owner());
        assert_eq!(report.state, CleanupState::Completed);
        assert_eq!(report.accepted, AcceptedInputPrefix::new(6, 6));
        let calls = backend.calls();
        let cleanup_records = calls.last().expect("cleanup call");
        assert_eq!(
            *cleanup_records,
            vec![
                SendRecord::MouseButton {
                    button: MouseButton::Right,
                    down: false
                },
                SendRecord::MouseButton {
                    button: MouseButton::Left,
                    down: false
                },
                SendRecord::Key {
                    vk: b'B' as u16,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false
                },
                SendRecord::Key {
                    vk: b'A' as u16,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false
                },
                SendRecord::Key {
                    vk: 0x10,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false
                },
                SendRecord::Key {
                    vk: 0x11,
                    scan: 0,
                    extended: false,
                    key_up: true,
                    unicode: false
                },
            ]
        );
    }

    #[test]
    fn uncertain_send_assumes_down_may_have_happened_and_cleans_up() {
        let backend = FakeBackend::new(vec![
            BackendSendOutcome::Uncertain {
                detail: "SendInput return value unknown".to_string(),
            },
            BackendSendOutcome::Sent { inserted: 1 },
        ]);
        let service = InputService::new(backend.clone());
        // One record per group would be ideal; with no delays they form one
        // group of 2 records: keydown a, keyup a.
        let batch = InputBatch::new().key("a").expect("key");
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert_eq!(outcome.disposition, InputDisposition::Uncertain);
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(2, 0));
        assert_eq!(outcome.cleanup, CleanupState::Completed);
        assert!(service.input_ready());
        // The uncertain group's keydown was conservatively held then
        // released by cleanup.
        let calls = backend.calls();
        assert_eq!(calls.len(), 2);
        assert!(matches!(calls[1].as_slice(), [SendRecord::Key { key_up: true, .. }]));
    }

    #[test]
    fn deadline_stops_timed_sequence_before_late_group_and_cleans_up() {
        let backend = FakeBackend::new(vec![]);
        let sleeper = FakeSleeper::new();
        let service = InputService::with_sleeper(backend.clone(), sleeper.clone());
        let batch = InputBatch::new()
            .push(InputOp::KeyDown(KeySpec::new(b'X' as u16, false)))
            .push_after(100, InputOp::KeyUp(KeySpec::new(b'X' as u16, false)))
            .with_deadline_ms(100);
        // A wait ending exactly on the deadline is still allowed.
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(2, 2));
        assert_eq!(sleeper.waits(), vec![100]);

        let backend2 = FakeBackend::new(vec![]);
        let sleeper2 = FakeSleeper::new();
        let service2 = InputService::with_sleeper(backend2.clone(), sleeper2.clone());
        let batch = InputBatch::new()
            .push(InputOp::KeyDown(KeySpec::new(b'Y' as u16, false)))
            .push_after(500, InputOp::KeyUp(KeySpec::new(b'Y' as u16, false)))
            .with_deadline_ms(100);
        let outcome = service2.execute(&owner(), &batch).expect("execute");
        assert_eq!(outcome.disposition, InputDisposition::TimedOut);
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(2, 1));
        assert_eq!(outcome.cleanup, CleanupState::Completed);
        assert!(sleeper2.waits().is_empty());
        let calls = backend2.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].len(), 1);
        assert!(matches!(
            calls[1].as_slice(),
            [SendRecord::Key { vk, key_up: true, .. }] if *vk == b'Y' as u16
        ));
    }

    #[test]
    fn delayed_sequence_waits_between_groups_in_order() {
        let backend = FakeBackend::new(vec![]);
        let sleeper = FakeSleeper::new();
        let service = InputService::with_sleeper(backend.clone(), sleeper.clone());
        let batch = InputBatch::new()
            .push(InputOp::KeyDown(KeySpec::new(b'Z' as u16, false)))
            .push_after(30, InputOp::KeyUp(KeySpec::new(b'Z' as u16, false)))
            .with_deadline_ms(100);
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        assert_eq!(sleeper.waits(), vec![30]);
        assert_eq!(backend.calls().len(), 2);
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(2, 2));
    }

    #[test]
    fn successful_input_reports_backend_pointer_readback() {
        let backend = FakeBackend::new(vec![]).with_cursor(Point::new(321, 123));
        let service = InputService::new(backend.clone());
        let batch = InputBatch::new().push(InputOp::MoveAbsolute {
            normalized_x: 1000,
            normalized_y: 2000,
        });
        let outcome = service.execute(&owner(), &batch).expect("execute");
        assert!(outcome.is_complete());
        assert_eq!(outcome.pointer_after, Some(Point::new(321, 123)));

        // A batch that delivered nothing does not claim a pointer position.
        let refused = FakeBackend::new(vec![BackendSendOutcome::failed("no")]);
        let service = InputService::new(refused);
        let outcome = service
            .execute(&owner(), &InputBatch::new().push(InputOp::Tap(KeySpec::new(0x41, false))))
            .expect("execute");
        assert!(!outcome.is_complete());
        assert!(outcome.pointer_after.is_none());
    }

    #[test]
    fn empty_batch_is_accepted_with_no_sends() {
        let backend = FakeBackend::new(vec![]);
        let service = InputService::new(backend.clone());
        let outcome = service
            .execute(&owner(), &InputBatch::default())
            .expect("execute");
        assert!(outcome.is_complete());
        assert_eq!(outcome.accepted, AcceptedInputPrefix::new(0, 0));
        assert!(backend.calls().is_empty());
    }

    #[test]
    fn owner_key_tracks_session_run_and_step() {
        let owner = InputOwner::session("s1").with_run("r2").with_step(7);
        assert_eq!(owner.key(), "s1:r2:7");
        assert_eq!(InputOwner::local_process().key(), "-:-:-");
    }

    #[test]
    fn text_options_replace_selects_and_spaces_characters() {
        let batch = InputBatch::new()
            .text_with_options("ab", true, Some(25))
            .expect("text options");
        let records = batch.scheduled_records();
        let waits: Vec<u64> = records.iter().map(|r| r.wait_ms_before).collect();
        assert!(waits.contains(&25), "{waits:?}");
        assert!(matches!(
            records.first().map(|r| r.record),
            Some(SendRecord::Key { vk, key_up: false, .. }) if vk == Modifier::Ctrl.vk()
        ));
        let cleared = InputBatch::new()
            .text_with_options("", true, None)
            .expect("clear selection");
        assert!(cleared
            .scheduled_records()
            .iter()
            .any(|r| matches!(r.record, SendRecord::Key { key_up: false, .. })));
    }

    #[test]
    fn drag_with_timing_steps_builds_paired_moves() {
        let desktop = desktop();
        let batch = InputBatch::new()
            .drag_with_options(
                &desktop,
                Point::new(0, 0),
                Point::new(90, 45),
                MouseButton::Left,
                Some(40),
                Some(4),
            )
            .expect("drag options");
        batch.validate_button_pairing().expect("paired drag");
        let records = batch.scheduled_records();
        let moves = records
            .iter()
            .filter(|r| matches!(r.record, SendRecord::MouseMoveAbsolute { .. }))
            .count();
        assert!(moves >= 5, "start plus four intermediate moves: {moves}");
        assert!(records.iter().any(|r| r.wait_ms_before == 10));
    }

    #[test]
    fn relative_move_and_wheel_records_are_exact() {
        let batch = InputBatch::new()
            .push(InputOp::MoveRelative { dx: -5, dy: 7 })
            .push(InputOp::Wheel { delta: -120, horizontal: false });
        let records: Vec<SendRecord> = batch
            .scheduled_records()
            .into_iter()
            .map(|s| s.record)
            .collect();
        assert_eq!(
            records,
            vec![
                SendRecord::MouseMoveRelative { dx: -5, dy: 7 },
                SendRecord::MouseWheel { delta: -120, horizontal: false }
            ]
        );
    }
}
