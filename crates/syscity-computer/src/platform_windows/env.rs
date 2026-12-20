//! Environment switches for the native Windows backends.
//!
//! Native capture, input, UIA, preflight, window management, clipboard and
//! notifications are on by default. Operators can drop back to the legacy
//! PowerShell-tool implementations per subsystem by setting
//! `SYSCITY_WINDOWS_NATIVE_*=0` (or `false`/`off`/`no`). The capture backend
//! can additionally be pinned with `SYSCITY_WINDOWS_CAPTURE=gdi`, `dxgi` or
//! `wgc`; an unknown value is ignored with a warning so a typo cannot
//! silently disable native capture.
//!
//! Native UIA defaults to the out-of-process worker binary
//! (`syscity-uia-worker`), resolved from `SYSCITY_WINDOWS_UIA_WORKER` or next
//! to the running executable. `SYSCITY_WINDOWS_UIA_INPROCESS=1` is the explicit
//! limited fallback that runs `IUIAutomation` on an in-process MTA thread.
//!
//! Parsing is isolated in [`WindowsNativeSwitches::from_lookup`] so unit tests
//! can exercise every switch without mutating process environment.

use std::path::PathBuf;

use crate::platform_windows::capture::CaptureBackendKind;

pub const NATIVE_CAPTURE_ENV: &str = "SYSCITY_WINDOWS_NATIVE_CAPTURE";
pub const CAPTURE_BACKEND_ENV: &str = "SYSCITY_WINDOWS_CAPTURE";
pub const NATIVE_INPUT_ENV: &str = "SYSCITY_WINDOWS_NATIVE_INPUT";
pub const NATIVE_UIA_ENV: &str = "SYSCITY_WINDOWS_NATIVE_UIA";
pub const NATIVE_PREFLIGHT_ENV: &str = "SYSCITY_WINDOWS_NATIVE_PREFLIGHT";
pub const NATIVE_WINDOW_MANAGEMENT_ENV: &str = "SYSCITY_WINDOWS_NATIVE_WINDOW_MGMT";
pub const NATIVE_CLIPBOARD_ENV: &str = "SYSCITY_WINDOWS_NATIVE_CLIPBOARD";
pub const NATIVE_NOTIFICATION_ENV: &str = "SYSCITY_WINDOWS_NATIVE_NOTIFICATION";
pub const UIA_INPROCESS_ENV: &str = "SYSCITY_WINDOWS_UIA_INPROCESS";
pub const UIA_WORKER_ENV: &str = "SYSCITY_WINDOWS_UIA_WORKER";

/// Parsed switches for one adapter instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsNativeSwitches {
    pub native_capture: bool,
    pub capture_backend: Option<CaptureBackendKind>,
    pub native_input: bool,
    pub native_uia: bool,
    pub native_preflight: bool,
    pub native_window_management: bool,
    pub native_clipboard: bool,
    pub native_notification: bool,
    /// Explicit limited fallback: run UIA in-process on an MTA thread instead
    /// of the out-of-process worker binary. Off by default.
    pub uia_inprocess_fallback: bool,
    /// Optional path override for the `syscity-uia-worker` executable.
    pub uia_worker_program: Option<PathBuf>,
}

impl Default for WindowsNativeSwitches {
    fn default() -> Self {
        Self {
            native_capture: true,
            capture_backend: None,
            native_input: true,
            native_uia: true,
            native_preflight: true,
            native_window_management: true,
            native_clipboard: true,
            native_notification: true,
            uia_inprocess_fallback: false,
            uia_worker_program: None,
        }
    }
}

impl WindowsNativeSwitches {
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut switches = Self::default();
        if let Some(value) = lookup(NATIVE_CAPTURE_ENV) {
            switches.native_capture = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(CAPTURE_BACKEND_ENV) {
            match CaptureBackendKind::parse(&value) {
                Some(kind) => switches.capture_backend = Some(kind),
                None => {
                    tracing::warn!(
                        "ignoring unknown {CAPTURE_BACKEND_ENV}={value:?}; expected gdi, dxgi or wgc"
                    );
                }
            }
        }
        if let Some(value) = lookup(NATIVE_INPUT_ENV) {
            switches.native_input = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(NATIVE_UIA_ENV) {
            switches.native_uia = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(NATIVE_PREFLIGHT_ENV) {
            switches.native_preflight = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(NATIVE_WINDOW_MANAGEMENT_ENV) {
            switches.native_window_management = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(NATIVE_CLIPBOARD_ENV) {
            switches.native_clipboard = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(NATIVE_NOTIFICATION_ENV) {
            switches.native_notification = parse_bool(&value).unwrap_or(true);
        }
        if let Some(value) = lookup(UIA_INPROCESS_ENV) {
            switches.uia_inprocess_fallback = parse_bool(&value).unwrap_or(false);
        }
        if let Some(value) = lookup(UIA_WORKER_ENV) {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                tracing::warn!("ignoring empty {UIA_WORKER_ENV}; using worker discovery");
            } else {
                switches.uia_worker_program = Some(PathBuf::from(trimmed));
            }
        }
        switches
    }

    /// All native paths disabled: the pre-plan legacy behavior.
    pub fn legacy_only() -> Self {
        Self {
            native_capture: false,
            capture_backend: None,
            native_input: false,
            native_uia: false,
            native_preflight: false,
            native_window_management: false,
            native_clipboard: false,
            native_notification: false,
            uia_inprocess_fallback: false,
            uia_worker_program: None,
        }
    }
}

/// `1|true|yes|on` → `Some(true)`, `0|false|no|off` → `Some(false)`.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn switches(pairs: &[(&str, &str)]) -> WindowsNativeSwitches {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        WindowsNativeSwitches::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn defaults_are_native_on() {
        let parsed = WindowsNativeSwitches::from_lookup(|_| None);
        assert_eq!(parsed, WindowsNativeSwitches::default());
        assert!(parsed.native_capture);
        assert!(parsed.native_input);
        assert!(parsed.native_uia);
        assert!(parsed.native_preflight);
        assert!(parsed.native_window_management);
        assert!(parsed.native_clipboard);
        assert!(parsed.native_notification);
        assert!(!parsed.uia_inprocess_fallback);
        assert_eq!(parsed.uia_worker_program, None);
        assert_eq!(parsed.capture_backend, None);
    }

    #[test]
    fn each_switch_can_roll_back_independently() {
        let parsed = switches(&[
            (NATIVE_CAPTURE_ENV, "0"),
            (NATIVE_INPUT_ENV, "off"),
            (NATIVE_UIA_ENV, "no"),
            (NATIVE_PREFLIGHT_ENV, "false"),
            (NATIVE_WINDOW_MANAGEMENT_ENV, "0"),
            (NATIVE_CLIPBOARD_ENV, "off"),
            (NATIVE_NOTIFICATION_ENV, "false"),
        ]);
        assert!(!parsed.native_capture);
        assert!(!parsed.native_input);
        assert!(!parsed.native_uia);
        assert!(!parsed.native_preflight);
        assert!(!parsed.native_window_management);
        assert!(!parsed.native_clipboard);
        assert!(!parsed.native_notification);
    }

    #[test]
    fn uia_worker_switches_parse_explicitly() {
        let parsed = switches(&[
            (UIA_INPROCESS_ENV, "1"),
            (UIA_WORKER_ENV, " C:\\tools\\syscity-uia-worker.exe "),
        ]);
        assert!(parsed.uia_inprocess_fallback);
        assert_eq!(
            parsed.uia_worker_program,
            Some(PathBuf::from("C:\\tools\\syscity-uia-worker.exe"))
        );
        let defaulted = switches(&[(UIA_INPROCESS_ENV, "maybe"), (UIA_WORKER_ENV, "")]);
        assert!(!defaulted.uia_inprocess_fallback);
        assert_eq!(defaulted.uia_worker_program, None);
    }

    #[test]
    fn capture_backend_accepts_gdi_dxgi_wgc() {
        assert_eq!(
            switches(&[(CAPTURE_BACKEND_ENV, "gdi")]).capture_backend,
            Some(CaptureBackendKind::Gdi)
        );
        assert_eq!(
            switches(&[(CAPTURE_BACKEND_ENV, "DXGI")]).capture_backend,
            Some(CaptureBackendKind::Dxgi)
        );
        assert_eq!(
            switches(&[(CAPTURE_BACKEND_ENV, " wgc ")]).capture_backend,
            Some(CaptureBackendKind::Wgc)
        );
        assert_eq!(switches(&[(CAPTURE_BACKEND_ENV, "bogus")]).capture_backend, None);
    }

    #[test]
    fn invalid_bool_falls_back_to_default_true() {
        assert_eq!(parse_bool("maybe"), None);
        assert!(switches(&[(NATIVE_INPUT_ENV, "maybe")]).native_input);
    }

    #[test]
    fn legacy_only_disables_every_subsystem() {
        let legacy = WindowsNativeSwitches::legacy_only();
        assert!(!legacy.native_capture);
        assert!(!legacy.native_input);
        assert!(!legacy.native_uia);
        assert!(!legacy.native_preflight);
        assert!(!legacy.native_window_management);
        assert!(!legacy.native_clipboard);
        assert!(!legacy.native_notification);
        assert!(!legacy.uia_inprocess_fallback);
        assert_eq!(legacy.uia_worker_program, None);
    }
}
