//! Environment switches for the native Windows backends.
//!
//! Native capture, input, UIA and preflight are on by default. Operators can
//! drop back to the legacy PowerShell-tool implementations per subsystem by
//! setting `SYSCITY_WINDOWS_NATIVE_*=0` (or `false`/`off`/`no`). The capture
//! backend can additionally be pinned with `SYSCITY_WINDOWS_CAPTURE=gdi`,
//! `dxgi` or `wgc`; an unknown value is ignored with a warning so a typo
//! cannot silently disable native capture.
//!
//! Parsing is isolated in [`WindowsNativeSwitches::from_lookup`] so unit tests
//! can exercise every switch without mutating process environment.

use crate::platform_windows::capture::CaptureBackendKind;

pub const NATIVE_CAPTURE_ENV: &str = "SYSCITY_WINDOWS_NATIVE_CAPTURE";
pub const CAPTURE_BACKEND_ENV: &str = "SYSCITY_WINDOWS_CAPTURE";
pub const NATIVE_INPUT_ENV: &str = "SYSCITY_WINDOWS_NATIVE_INPUT";
pub const NATIVE_UIA_ENV: &str = "SYSCITY_WINDOWS_NATIVE_UIA";
pub const NATIVE_PREFLIGHT_ENV: &str = "SYSCITY_WINDOWS_NATIVE_PREFLIGHT";

/// Parsed switches for one adapter instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsNativeSwitches {
    pub native_capture: bool,
    pub capture_backend: Option<CaptureBackendKind>,
    pub native_input: bool,
    pub native_uia: bool,
    pub native_preflight: bool,
}

impl Default for WindowsNativeSwitches {
    fn default() -> Self {
        Self {
            native_capture: true,
            capture_backend: None,
            native_input: true,
            native_uia: true,
            native_preflight: true,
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
        assert_eq!(parsed.capture_backend, None);
    }

    #[test]
    fn each_switch_can_roll_back_independently() {
        let parsed = switches(&[
            (NATIVE_CAPTURE_ENV, "0"),
            (NATIVE_INPUT_ENV, "off"),
            (NATIVE_UIA_ENV, "no"),
            (NATIVE_PREFLIGHT_ENV, "false"),
        ]);
        assert!(!parsed.native_capture);
        assert!(!parsed.native_input);
        assert!(!parsed.native_uia);
        assert!(!parsed.native_preflight);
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
    }
}
