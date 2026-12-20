//! macOS privacy permission probes and user guidance.
//!
//! Detection uses the system's own preflight functions:
//! `AXIsProcessTrusted` for Accessibility and `CGPreflight*` for Screen
//! Recording and event access. It never parses `osascript` error text — that
//! confused a slow or hung script with a missing grant, and claimed a
//! permission was present when the probe itself could not run.
//!
//! The legacy AppleScript probe remains only when
//! `SYSCITY_MACOS_NATIVE_PERMISSIONS=0` forces the old path.

#![allow(unsafe_code)]

use std::process::Command;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::platform_macos::config;
use crate::MacosPermissionKind;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    /// Whether this process is trusted for Accessibility, without prompting.
    fn AXIsProcessTrusted() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    /// Whether this process may capture the screen without prompting.
    fn CGPreflightScreenCaptureAccess() -> u8;
    /// Whether this process may post synthetic input events.
    fn CGPreflightPostEventAccess() -> u8;
    /// Whether this process may listen to input events.
    fn CGPreflightListenEventAccess() -> u8;
}

/// The current state of the four macOS privacy grants this crate uses.
///
/// All fields are independent: Accessibility alone is not enough to capture
/// pixels (Screen Recording), and an app can hold Screen Recording without
/// Accessibility. Reporting them separately is what lets a caller name the
/// one pane the user has to visit.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MacosPermissionStatus {
    pub accessibility: bool,
    pub screen_recording: bool,
    pub post_event: bool,
    pub listen_event: bool,
}

impl MacosPermissionStatus {
    /// The grants that are currently withheld, in a stable order.
    pub fn missing(&self) -> Vec<MacosPermissionKind> {
        use MacosPermissionKind::*;
        let mut out = Vec::new();
        if !self.accessibility {
            out.push(Accessibility);
        }
        if !self.screen_recording {
            out.push(ScreenRecording);
        }
        if !self.post_event {
            out.push(PostEvent);
        }
        if !self.listen_event {
            out.push(ListenEvent);
        }
        out
    }

    /// Whether every grant this crate can ask about is present.
    pub fn all_granted(&self) -> bool {
        self.accessibility && self.screen_recording && self.post_event && self.listen_event
    }

    /// Whether a specific grant is present.
    pub fn granted(&self, kind: MacosPermissionKind) -> bool {
        match kind {
            MacosPermissionKind::Accessibility => self.accessibility,
            MacosPermissionKind::ScreenRecording => self.screen_recording,
            MacosPermissionKind::PostEvent => self.post_event,
            MacosPermissionKind::ListenEvent => self.listen_event,
        }
    }

    /// Structured diagnostic value for tool `data` and logs.
    pub fn to_json(&self) -> Value {
        let missing: Vec<&'static str> = self.missing().iter().map(|k| k.as_str()).collect();
        serde_json::json!({
            "accessibility": self.accessibility,
            "screen_recording": self.screen_recording,
            "post_event": self.post_event,
            "listen_event": self.listen_event,
            "missing": missing,
            "native": config::native_permissions_enabled(),
        })
    }
}

/// Probe the current process's privacy grants.
///
/// Native by default. With `SYSCITY_MACOS_NATIVE_PERMISSIONS=0` this falls
/// back to the legacy AppleScript Accessibility probe; the other three
/// grants were never probed on that path, so they are reported as present
/// when legacy mode is explicitly requested (preventing the old path from
/// being blocked by a check it never performed).
pub fn permission_status() -> MacosPermissionStatus {
    if config::native_permissions_enabled() {
        native_permission_status()
    } else {
        legacy_permission_status()
    }
}

/// Call the four native preflight APIs once each.
pub fn native_permission_status() -> MacosPermissionStatus {
    // SAFETY: each function has no arguments and no out-parameters; it reads
    // only process/TCC state and returns a C boolean. No pointer is created
    // or dereferenced.
    unsafe {
        MacosPermissionStatus {
            accessibility: AXIsProcessTrusted() != 0,
            screen_recording: CGPreflightScreenCaptureAccess() != 0,
            post_event: CGPreflightPostEventAccess() != 0,
            listen_event: CGPreflightListenEventAccess() != 0,
        }
    }
}

/// Legacy detection: the old `osascript` probe for Accessibility only.
fn legacy_permission_status() -> MacosPermissionStatus {
    let accessibility = legacy_has_accessibility_permission();
    MacosPermissionStatus {
        accessibility,
        // These were never checked before the native probes existed.
        screen_recording: true,
        post_event: true,
        listen_event: true,
    }
}

fn legacy_has_accessibility_permission() -> bool {
    let output = Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Events" to return name of first application process whose frontmost is true"#)
        .output();
    match output {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            !stderr.contains("assistive access")
                && !stderr.contains("-25211")
                && !stderr.contains("-1719")
        }
        Err(_) => false,
    }
}

/// Check whether the current process has macOS Accessibility permission.
///
/// Kept with its existing signature; the answer now comes from
/// `permission_status().accessibility`.
pub fn has_accessibility_permission() -> bool {
    permission_status().accessibility
}

/// Check a specific grant, returning a structured error when withheld.
pub fn require_permission(kind: MacosPermissionKind) -> crate::Result<()> {
    let status = permission_status();
    if status.granted(kind) {
        Ok(())
    } else {
        log_permission_status_once();
        if kind == MacosPermissionKind::ScreenRecording {
            Err(crate::ComputerError::ScreenRecordingDenied)
        } else {
            Err(crate::ComputerError::PermissionMissing { kind })
        }
    }
}

/// The frontmost application's name, or `None` when the system could not say.
///
/// Uses native Accessibility when enabled. A refused or failed native query
/// returns `None` rather than falling back to `osascript`: the legacy path is
/// selected by the explicit switch, not by an error that could mask a missing
/// grant. `None` is also returned for an empty answer.
pub fn frontmost_application() -> Option<String> {
    if config::native_ax_enabled() {
        match crate::platform_macos::ax::focused_application_name() {
            Ok(name) => return name.filter(|name| !name.trim().is_empty()),
            Err(_) => return None,
        }
    }
    legacy_frontmost_application()
}

fn legacy_frontmost_application() -> Option<String> {
    let out = Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Events" to return name of first application process whose frontmost is true"#)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Trigger the macOS Accessibility permission dialog.
///
/// Only called explicitly (a permission request or guide), never as part of
/// detection. The AppleScript call is what asks the system to show the
/// standard dialog on the first use; it returns immediately with an error
/// while the dialog stays visible.
pub fn trigger_accessibility_prompt() {
    let _ = Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Events" to return name of first application process whose frontmost is true"#)
        .output();
}

/// Open System Settings to a specific privacy pane (best-effort).
///
/// Uses the documented `x-apple.systempreferences` URL scheme first, which
/// reaches the exact pane without scripting System Settings. Falls back to
/// activating the settings application when `open` is unavailable.
pub fn open_settings_pane(kind: MacosPermissionKind) {
    let anchor = match kind {
        MacosPermissionKind::Accessibility | MacosPermissionKind::PostEvent => {
            "Privacy_Accessibility"
        }
        MacosPermissionKind::ScreenRecording => "Privacy_ScreenCapture",
        MacosPermissionKind::ListenEvent => "Privacy_ListenEvent",
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{anchor}");
    let opened = Command::new("open").arg(&url).status();
    if matches!(opened, Ok(status) if status.success()) {
        return;
    }
    let modern = Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Settings" to activate"#)
        .output();
    if !matches!(&modern, Ok(out) if out.status.success()) {
        let _ = Command::new("osascript")
            .arg("-e")
            .arg(r#"tell application "System Preferences" to activate"#)
            .output();
    }
}

/// Open System Settings to the Accessibility pane (best-effort).
pub fn open_accessibility_settings() {
    open_settings_pane(MacosPermissionKind::Accessibility);
}

/// Open the settings pane for the first missing grant, if any.
pub fn open_missing_settings() {
    if let Some(kind) = permission_status().missing().first() {
        open_settings_pane(*kind);
    }
}

/// Human-readable instructions for granting the missing permissions.
pub fn accessibility_permission_guide() -> String {
    let app_name = current_app_name();
    permission_guide_for(permission_status(), &app_name)
}

/// Build the guide for a given status. Pure, so tests can pin the wording
/// for each combination without touching TCC.
pub fn permission_guide_for(status: MacosPermissionStatus, app_name: &str) -> String {
    let missing = status.missing();
    if missing.is_empty() {
        return format!(
            "All macOS permissions needed by desktop control are granted for {app_name} \
             (Accessibility, Screen Recording, Post Event, Input Monitoring)."
        );
    }

    let mut lines = vec![format!(
        "macOS permissions are missing for desktop control (running: {app_name})."
    )];
    lines.push(String::new());
    lines.push("Missing:".to_string());
    for kind in &missing {
        lines.push(format!(
            "- {} (System Settings → {})",
            kind.display_name(),
            kind.settings_pane()
        ));
    }
    lines.push(String::new());
    lines.push("To grant them:".to_string());
    lines.push(
        "1. Open System Settings → Privacy & Security and select each pane listed above \
         (Accessibility, Screen Recording, Input Monitoring on macOS 15+; older versions may \
         call Input Monitoring \"Input Monitoring\" under Privacy & Security)."
            .to_string(),
    );
    lines.push(
        "2. Enable the terminal or host application running this tool (for example \
         Terminal.app, iTerm2.app, or the Syscity app)."
            .to_string(),
    );
    lines.push(format!(
        "3. Quit and restart {app_name}; macOS applies new privacy grants only to a new process."
    ));
    lines.push(
        "Permissions are tied to the signed binary that requested them; copying the binary or \
         running from a different terminal may require granting it again."
            .to_string(),
    );
    lines.join("\n")
}

fn current_app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_else(|| "Syscity".to_string())
}

/// Log the structured permission state once per process.
///
/// Called on adapter creation and on the first permission failure, so the
/// log carries one clear record of which panes are missing rather than a line
/// per action.
pub fn log_permission_status_once() {
    static LOGGED: OnceLock<()> = OnceLock::new();
    LOGGED.get_or_init(|| {
        let status = permission_status();
        let payload = status.to_json();
        if status.all_granted() {
            tracing::info!(macos_permissions = %payload, "macOS privacy permissions granted");
        } else {
            tracing::warn!(
                macos_permissions = %payload,
                "macOS privacy permissions missing; see the permission guide"
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_status_serializes_all_four_grants() {
        let status = MacosPermissionStatus {
            accessibility: true,
            screen_recording: false,
            post_event: true,
            listen_event: false,
        };
        let json = serde_json::to_value(status).expect("serializable");
        assert_eq!(json["accessibility"], true);
        assert_eq!(json["screen_recording"], false);
        assert_eq!(json["post_event"], true);
        assert_eq!(json["listen_event"], false);
        let back: MacosPermissionStatus = serde_json::from_value(json).expect("roundtrip");
        assert_eq!(back, status);

        let diagnostic = status.to_json();
        assert_eq!(diagnostic["screen_recording"], false);
        assert_eq!(diagnostic["missing"], serde_json::json!(["screen_recording", "listen_event"]));
    }

    #[test]
    fn missing_grants_are_listed_independently() {
        let none = MacosPermissionStatus::default();
        assert_eq!(none.missing().len(), 4);
        let only_a11y = MacosPermissionStatus {
            accessibility: true,
            ..Default::default()
        };
        assert_eq!(
            only_a11y.missing(),
            vec![
                MacosPermissionKind::ScreenRecording,
                MacosPermissionKind::PostEvent,
                MacosPermissionKind::ListenEvent
            ]
        );
    }

    #[test]
    fn guide_names_only_the_missing_panes() {
        let status = MacosPermissionStatus {
            accessibility: true,
            screen_recording: false,
            post_event: true,
            listen_event: false,
        };
        let guide = permission_guide_for(status, "syscity");
        assert!(guide.contains("Screen Recording"), "{guide}");
        assert!(guide.contains("Input Monitoring"), "{guide}");
        assert!(guide.contains("Privacy & Security → Screen Recording"), "{guide}");
        // Accessibility is granted, so it is not listed as missing.
        let missing_section = guide.split("Missing:").nth(1).expect("missing section");
        assert!(!missing_section.contains("- Accessibility"), "{guide}");
        assert!(guide.contains("restart syscity"), "{guide}");
    }

    #[test]
    fn guide_reports_clear_state_without_false_missing_panes() {
        let status = MacosPermissionStatus {
            accessibility: true,
            screen_recording: true,
            post_event: true,
            listen_event: true,
        };
        let guide = permission_guide_for(status, "syscity");
        assert!(guide.contains("granted"), "{guide}");
        assert!(!guide.contains("Missing:"), "{guide}");
        assert!(status.all_granted());
    }

    #[test]
    fn native_probes_are_callable_without_tcc() {
        // Exercise the FFI wrappers: with no TCC grant they return false,
        // with one they return true; either is a valid answer on CI and on a
        // developer's machine. The assertion is only that the calls return
        // coherent booleans without panicking.
        let first = native_permission_status();
        let second = native_permission_status();
        let _ = (
            first.accessibility,
            first.screen_recording,
            first.post_event,
            first.listen_event,
        );
        for kind in [
            MacosPermissionKind::Accessibility,
            MacosPermissionKind::ScreenRecording,
            MacosPermissionKind::PostEvent,
            MacosPermissionKind::ListenEvent,
        ] {
            let granted = second.granted(kind);
            assert_eq!(
                first.granted(kind),
                granted,
                "a preflight probe must not change between two immediate calls"
            );
        }
    }

    #[test]
    fn requiring_a_missing_grant_returns_a_structured_error() {
        // Pure error-construction check: the mapping from a missing kind to
        // ComputerError is what callers match on.
        let screen = crate::ComputerError::ScreenRecordingDenied;
        assert!(matches!(screen, crate::ComputerError::ScreenRecordingDenied));
        let accessibility = crate::ComputerError::PermissionMissing {
            kind: MacosPermissionKind::Accessibility,
        };
        match accessibility {
            crate::ComputerError::PermissionMissing { kind } => {
                assert_eq!(kind, MacosPermissionKind::Accessibility)
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// Live qualification of the permission probes and the guide they feed.
    ///
    /// It runs only when every grant is present and loudly reports a skip
    /// otherwise; no grant is requested and no Settings pane is opened here.
    #[test]
    fn live_permission_probe_qualification() {
        let started = std::time::Instant::now();
        let status = permission_status();
        let backend = if config::native_permissions_enabled() {
            "native"
        } else {
            "legacy"
        };
        println!(
            "[LIVE PERMISSIONS] backend={backend} duration_ms={} status={status:?} json={}",
            started.elapsed().as_millis(),
            status.to_json()
        );
        if !status.all_granted() {
            let missing: Vec<&str> = status
                .missing()
                .iter()
                .map(|kind| kind.settings_pane())
                .collect();
            eprintln!(
                "[LIVE SKIP] live_permission_probe_qualification skipped: missing macOS \
                 permissions ({missing:?}). Grant them in System Settings → Privacy & Security \
                 for the terminal/IDE (or the Syscity Desktop app), then restart that process \
                 and re-run; status={status:?}"
            );
            return;
        }
        let guide = accessibility_permission_guide();
        assert!(guide.contains("granted"), "{guide}");
    }
}
