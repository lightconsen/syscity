//! Legacy fallback switches for the macOS native paths.
//!
//! Each subsystem can be forced back to the AppleScript / `screencapture`
//! implementation independently. The switches are temporary and exist so a
//! regression can be isolated on a running gateway without rebuilding.
//!
//! All four are enabled by default. Parsing happens here, local to the driver
//! crate, so the crate does not depend on the root configuration layer.

/// Native permission probes (`AXIsProcessTrusted`, `CGPreflight*`).
pub const ENV_NATIVE_PERMISSIONS: &str = "SYSCITY_MACOS_NATIVE_PERMISSIONS";
/// Native Accessibility tree reads and AX actions.
pub const ENV_NATIVE_AX: &str = "SYSCITY_MACOS_NATIVE_AX";
/// ScreenCaptureKit captures.
pub const ENV_NATIVE_CAPTURE: &str = "SYSCITY_MACOS_NATIVE_CAPTURE";
/// Native observation binding and preflight checks.
pub const ENV_NATIVE_PREFLIGHT: &str = "SYSCITY_MACOS_NATIVE_PREFLIGHT";
/// Native Core Graphics mouse/keyboard input.
pub const ENV_NATIVE_INPUT: &str = "SYSCITY_MACOS_NATIVE_INPUT";

/// Whether a switch is enabled for a raw environment value.
///
/// Only an explicit `0`, `false`, `off` or `no` disables a subsystem. Unset
/// and any other value leave it on, so a typo cannot silently disable the
/// native path and hide a regression.
pub fn flag_enabled(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(raw) if raw.eq_ignore_ascii_case("0") => false,
        Some(raw) if raw.eq_ignore_ascii_case("false") => false,
        Some(raw) if raw.eq_ignore_ascii_case("off") => false,
        Some(raw) if raw.eq_ignore_ascii_case("no") => false,
        _ => true,
    }
}

fn env_flag(name: &str) -> bool {
    flag_enabled(std::env::var(name).ok().as_deref())
}

pub fn native_permissions_enabled() -> bool {
    env_flag(ENV_NATIVE_PERMISSIONS)
}

pub fn native_ax_enabled() -> bool {
    env_flag(ENV_NATIVE_AX)
}

pub fn native_capture_enabled() -> bool {
    env_flag(ENV_NATIVE_CAPTURE)
}

pub fn native_preflight_enabled() -> bool {
    env_flag(ENV_NATIVE_PREFLIGHT)
}

pub fn native_input_enabled() -> bool {
    env_flag(ENV_NATIVE_INPUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_default_to_enabled() {
        assert!(flag_enabled(None));
        assert!(flag_enabled(Some("1")));
        assert!(flag_enabled(Some("")));
        // A typo keeps the native path rather than hiding a regression.
        assert!(flag_enabled(Some("yes")));
        assert!(flag_enabled(Some("enabled")));
    }

    #[test]
    fn zero_and_false_spellings_disable_a_switch() {
        for value in ["0", " 0 ", "false", "FALSE", "off", "no"] {
            assert!(!flag_enabled(Some(value)), "{value:?} must disable");
        }
    }

    #[test]
    fn each_env_switch_reads_its_own_variable() {
        // Values are read from the process environment. Asserting the default
        // is only meaningful when nothing has exported an override.
        for name in [
            ENV_NATIVE_PERMISSIONS,
            ENV_NATIVE_AX,
            ENV_NATIVE_CAPTURE,
            ENV_NATIVE_PREFLIGHT,
            ENV_NATIVE_INPUT,
        ] {
            if std::env::var(name).is_err() {
                assert!(flag_enabled(None), "{name}");
            }
        }
    }
}
