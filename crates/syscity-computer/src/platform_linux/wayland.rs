//! Honest Wayland capability model.
//!
//! Wayland's security model does not give a generic client cross-application
//! input injection, window enumeration or window management. This module
//! reports each capability separately with its backend or an explicit reason,
//! instead of treating "the compositor is Wayland" as "full desktop support".

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Result of probing one capability.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Capability {
    pub fn available(backend: impl Into<String>) -> Self {
        Self {
            available: true,
            backend: Some(backend.into()),
            reason: None,
        }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            backend: None,
            reason: Some(reason.into()),
        }
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    /// Concise label for diagnostics: `available(<backend>)` or
    /// `unavailable(<reason>)`.
    pub fn summary(&self) -> String {
        if self.available {
            format!("available({})", self.backend.as_deref().unwrap_or("?"))
        } else {
            format!("unavailable({})", self.reason.as_deref().unwrap_or("no reason"))
        }
    }
}

/// Wayland protocol support, as advertised by the compositor (or injected by
/// a fake in tests). Empty on a probe that cannot enumerate the registry,
/// never guessed from the desktop name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandProtocols {
    pub wlr_screencopy: Capability,
    pub wlr_virtual_pointer: Capability,
    pub virtual_keyboard: Capability,
    pub portal_screencast: Capability,
    pub portal_remote_desktop: Capability,
}

impl WaylandProtocols {
    pub fn from_names(names: &[String]) -> Self {
        let has = |needle: &str| names.iter().any(|n| n == needle);
        let status = |present: bool, name: &str, why: &str| {
            if present {
                Capability::available(name)
            } else {
                Capability::unavailable(why)
            }
        };
        Self {
            wlr_screencopy: status(
                has("zwlr_screencopy_manager_v1"),
                "zwlr_screencopy_manager_v1",
                "compositor did not advertise zwlr_screencopy_manager_v1",
            ),
            wlr_virtual_pointer: status(
                has("zwlr_virtual_pointer_manager_v1"),
                "zwlr_virtual_pointer_manager_v1",
                "compositor did not advertise zwlr_virtual_pointer_manager_v1",
            ),
            virtual_keyboard: status(
                has("zwp_virtual_keyboard_manager_v1"),
                "zwp_virtual_keyboard_manager_v1",
                "compositor did not advertise zwp_virtual_keyboard_manager_v1",
            ),
            portal_screencast: status(
                has("org.freedesktop.portal.ScreenCast"),
                "org.freedesktop.portal.ScreenCast",
                "org.freedesktop.portal.ScreenCast was not reported available",
            ),
            portal_remote_desktop: status(
                has("org.freedesktop.portal.RemoteDesktop"),
                "org.freedesktop.portal.RemoteDesktop",
                "org.freedesktop.portal.RemoteDesktop was not reported available",
            ),
        }
    }
}

/// Facts collected by a probe (real environment or a test fake).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WaylandProbe {
    pub xdg_session_type: Option<String>,
    pub wayland_display: Option<String>,
    /// Does the compositor socket exist where expected?
    pub wayland_socket_present: bool,
    pub x11_display: Option<String>,
    /// Best-effort compositor family (`sway`, `hyprland`, `gnome`, `kde`, ...).
    pub compositor: Option<String>,
    /// Commands found on `PATH`.
    pub tools: BTreeMap<String, bool>,
    /// `None` means not tested (e.g. no ydotool installed).
    pub uinput_writable: Option<bool>,
    /// The ydotool daemon socket exists (or `YDOTOOL_SOCKET` points at a
    /// socket).
    pub ydotool_daemon_socket: bool,
    /// Protocol advertisement (only known when the registry was inspected).
    pub protocols: WaylandProtocols,
    /// `SYSCITY_LINUX_WAYLAND_CLI=0` explicitly turns off the external CLI
    /// tools. The switch is retained for operators who need to force the
    /// honest unavailable path; `=1` explicitly opts in (the current default
    /// while no native capture/input backend is shipped).
    pub cli_tools_disabled: bool,
}

impl WaylandProbe {
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.get(name).copied().unwrap_or(false)
    }

    pub fn is_wayland_session(&self) -> bool {
        self.xdg_session_type
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("wayland"))
            || self.wayland_display.is_some()
    }

    pub fn ydotool_usable(&self) -> Result<(), String> {
        if !self.has_tool("ydotool") {
            return Err("ydotool is not installed".to_string());
        }
        if self.uinput_writable == Some(false) {
            return Err("/dev/uinput is not writable (add user to input/uinput group)".to_string());
        }
        if !self.ydotool_daemon_socket {
            return Err("ydotool daemon socket is not available (start ydotoold)".to_string());
        }
        if self.uinput_writable.is_none() {
            return Err("uinput access was not verified".to_string());
        }
        Ok(())
    }

    pub fn wtype_usable(&self) -> bool {
        self.has_tool("wtype") && self.protocols.virtual_keyboard.available
    }
}

/// Full capability report for a Wayland session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandCapabilities {
    pub session_type: Option<String>,
    pub wayland_display: Option<String>,
    pub xwayland_display: Option<String>,
    pub compositor: Option<String>,
    pub protocols: WaylandProtocols,
    pub screenshot: Capability,
    pub pointer: Capability,
    pub keyboard: Capability,
    pub type_text: Capability,
    pub clipboard_read: Capability,
    pub clipboard_write: Capability,
    pub window_management: Capability,
    pub window_enumeration: Capability,
    pub observation_bounds: Capability,
    pub active_app: Capability,
    pub hit_test: Capability,
    pub native_geometry: Capability,
}

impl WaylandCapabilities {
    pub fn any_input(&self) -> bool {
        self.pointer.available || self.keyboard.available || self.type_text.available
    }

    /// Whether the adapter may advertise a complete observation/preflight
    /// provider. Generic Wayland does not: no cross-app bounds, stacking or
    /// focus facts are exposed.
    pub fn observation_provider(&self) -> Capability {
        Capability::unavailable(
            "Wayland exposes no cross-application window bounds, stacking or focus protocol",
        )
    }

    /// Input capability for a concrete action description, returning the
    /// capability or a reason.
    pub fn require_pointer(&self) -> Result<&str, String> {
        if self.pointer.available {
            Ok(self.pointer.backend.as_deref().unwrap_or("unknown"))
        } else {
            Err(self
                .pointer
                .reason
                .clone()
                .unwrap_or_else(|| "Wayland pointer input unavailable".to_string()))
        }
    }

    pub fn require_keyboard(&self) -> Result<&str, String> {
        if self.keyboard.available {
            Ok(self.keyboard.backend.as_deref().unwrap_or("unknown"))
        } else {
            Err(self
                .keyboard
                .reason
                .clone()
                .unwrap_or_else(|| "Wayland keyboard input unavailable".to_string()))
        }
    }

    pub fn require_text(&self) -> Result<&str, String> {
        if self.type_text.available {
            Ok(self.type_text.backend.as_deref().unwrap_or("unknown"))
        } else {
            Err(self
                .type_text
                .reason
                .clone()
                .unwrap_or_else(|| "Wayland text input unavailable".to_string()))
        }
    }

    /// Multi-line diagnostics used in tool errors and logs.
    pub fn diagnostics(&self) -> String {
        format!(
            "session={:?} display={:?} compositor={:?} screenshot={} pointer={} keyboard={} \
             type_text={} clipboard={}/{} window_management={} window_enumeration={} \
             native_geometry={}",
            self.session_type,
            self.wayland_display,
            self.compositor,
            self.screenshot.summary(),
            self.pointer.summary(),
            self.keyboard.summary(),
            self.type_text.summary(),
            self.clipboard_read.summary(),
            self.clipboard_write.summary(),
            self.window_management.summary(),
            self.window_enumeration.summary(),
            self.native_geometry.summary(),
        )
    }
}

/// Evaluate a probe into the capability report.
pub fn evaluate_probe(probe: &WaylandProbe) -> WaylandCapabilities {
    let session_ok = probe.is_wayland_session();
    let session_reason = "not a Wayland session (WAYLAND_DISPLAY/XDG_SESSION_TYPE=wayland absent)";

    let ydotool = probe.ydotool_usable();
    let ydotool_err = ydotool.as_ref().err().cloned().unwrap_or_default();
    let wtype_usable = probe.wtype_usable();
    let pointer = if !session_ok {
        Capability::unavailable(session_reason)
    } else if probe.protocols.wlr_virtual_pointer.available {
        Capability::available("wlr-virtual-pointer")
    } else if let Err(reason) = &ydotool {
        Capability::unavailable(format!("{reason}; wlr virtual pointer protocol not available"))
    } else {
        Capability::available("ydotool")
    };

    let keyboard = if !session_ok {
        Capability::unavailable(session_reason)
    } else if ydotool.is_ok() {
        Capability::available("ydotool")
    } else if wtype_usable {
        Capability::available("wtype")
    } else if probe.has_tool("wtype") {
        let proto = probe
            .protocols
            .virtual_keyboard
            .reason
            .clone()
            .unwrap_or_else(|| "zwp_virtual_keyboard_manager_v1 not advertised".to_string());
        Capability::unavailable(format!(
            "ydotool unavailable ({}); wtype cannot drive compositor: {proto}",
            ydotool_err
        ))
    } else {
        Capability::unavailable(format!(
            "ydotool unavailable ({}); wtype is not installed",
            ydotool_err
        ))
    };

    let type_text = if !session_ok {
        Capability::unavailable(session_reason)
    } else if ydotool.is_ok() {
        Capability::available("ydotool")
    } else if wtype_usable {
        Capability::available("wtype")
    } else {
        Capability::unavailable(
            keyboard
                .reason
                .clone()
                .unwrap_or_else(|| "no Wayland text injection backend is usable".to_string()),
        )
    };

    let screenshot = if !session_ok {
        Capability::unavailable(session_reason)
    } else if probe.protocols.wlr_screencopy.available {
        Capability::available("wlr-screencopy-native")
    } else if probe.has_tool("spectacle") {
        Capability::available("spectacle")
    } else if probe.has_tool("gnome-screenshot") {
        Capability::available("gnome-screenshot")
    } else if probe.has_tool("grim") {
        Capability::unavailable(
            "grim is installed but the compositor does not advertise \
             wlr_screencopy_manager_v1 (GNOME/KDE need spectacle/gnome-screenshot or portal)",
        )
    } else {
        Capability::unavailable(
            "no Wayland screenshot tool found (need grim on wlroots/Sway/Hyprland, or \
             spectacle/gnome-screenshot)",
        )
    };

    let clipboard_read = if !session_ok {
        Capability::unavailable(session_reason)
    } else if probe.has_tool("wl-paste") {
        Capability::available("wl-paste")
    } else {
        Capability::unavailable("wl-paste (wl-clipboard) is not installed")
    };
    let clipboard_write = if !session_ok {
        Capability::unavailable(session_reason)
    } else if probe.has_tool("wl-copy") {
        Capability::available("wl-copy")
    } else {
        Capability::unavailable("wl-copy (wl-clipboard) is not installed")
    };

    let window_management = Capability::unavailable(
        "Wayland exposes no cross-application window management protocol; synthetic Alt+Tab \
         cycling is refused rather than faked",
    );
    let window_enumeration =
        Capability::unavailable("Wayland exposes no cross-application window enumeration protocol");
    let no_observation = Capability::unavailable(
        "Wayland exposes no cross-application bounds/scale protocol; coordinate space unknown",
    );

    let mut caps = WaylandCapabilities {
        session_type: probe.xdg_session_type.clone(),
        wayland_display: probe.wayland_display.clone(),
        xwayland_display: probe.x11_display.clone(),
        compositor: probe.compositor.clone(),
        protocols: probe.protocols.clone(),
        screenshot,
        pointer,
        keyboard,
        type_text,
        clipboard_read,
        clipboard_write,
        window_management,
        window_enumeration,
        observation_bounds: no_observation.clone(),
        active_app: Capability::unavailable(
            "active application cannot be established over generic Wayland",
        ),
        hit_test: Capability::unavailable("hit testing cannot be established over generic Wayland"),
        native_geometry: no_observation,
    };
    if probe.cli_tools_disabled {
        let reason = "SYSCITY_LINUX_WAYLAND_CLI=0 disables the Wayland external CLI tools";
        let is_cli_backend = |cap: &Capability| {
            cap.backend.as_deref().is_some_and(|backend| {
                matches!(
                    backend,
                    "ydotool"
                        | "wtype"
                        | "grim"
                        | "spectacle"
                        | "gnome-screenshot"
                        | "wl-copy"
                        | "wl-paste"
                )
            })
        };
        for cap in [
            &mut caps.screenshot,
            &mut caps.pointer,
            &mut caps.keyboard,
            &mut caps.type_text,
            &mut caps.clipboard_read,
            &mut caps.clipboard_write,
        ] {
            if is_cli_backend(cap) {
                *cap = Capability::unavailable(reason);
            }
        }
    }
    caps
}

/// Whether the Wayland external CLI tools are allowed.
///
/// The current release still defaults to them while no native Wayland
/// capture/input backend qualifies; `SYSCITY_LINUX_WAYLAND_CLI=1` explicitly
/// keeps that choice and `=0` turns them off so every capability is reported
/// unavailable with a reason.
pub fn cli_tools_enabled() -> bool {
    match std::env::var("SYSCITY_LINUX_WAYLAND_CLI") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

/// Probe the real environment. Never panics; missing tools are recorded as
/// unavailable, not as a hard error.
pub fn probe() -> WaylandCapabilities {
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let x11_display = std::env::var("DISPLAY").ok();
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    let display_name = wayland_display
        .clone()
        .unwrap_or_else(|| "wayland-0".to_string());
    let socket_present = if display_name.starts_with('/') {
        PathBuf::from(&display_name).exists()
    } else if let Some(dir) = &runtime_dir {
        PathBuf::from(dir).join(&display_name).exists()
    } else {
        false
    };
    let compositor = detect_compositor(&wayland_display, &x11_display);
    let tools: BTreeMap<String, bool> = [
        "grim",
        "spectacle",
        "gnome-screenshot",
        "ydotool",
        "wtype",
        "wl-copy",
        "wl-paste",
        "swaymsg",
        "hyprctl",
        "wayland-info",
    ]
    .into_iter()
    .map(|name| (name.to_string(), command_on_path(name)))
    .collect();

    let uinput_writable = if tools.get("ydotool").copied().unwrap_or(false) {
        Some(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/uinput")
                .is_ok(),
        )
    } else {
        None
    };
    let daemon_socket = std::env::var("YDOTOOL_SOCKET")
        .ok()
        .map(|p| PathBuf::from(p).exists())
        .unwrap_or_else(|| {
            runtime_dir
                .as_deref()
                .map(|dir| PathBuf::from(dir).join("ydotool").exists())
                .unwrap_or(false)
        });
    let protocols = detect_protocols(&tools);
    let probe = WaylandProbe {
        xdg_session_type,
        wayland_display,
        wayland_socket_present: socket_present,
        x11_display,
        compositor,
        tools,
        uinput_writable,
        ydotool_daemon_socket: daemon_socket,
        protocols,
        cli_tools_disabled: !cli_tools_enabled(),
    };
    let mut caps = evaluate_probe(&probe);
    if !probe.wayland_socket_present && caps.session_type.is_some() {
        // The socket's absence means the display is gone; do not advertise
        // working tools against a dead session.
        let reason = format!(
            "Wayland display socket {:?} is not present",
            probe.wayland_display.as_deref().unwrap_or("wayland-0")
        );
        for cap in [
            &mut caps.pointer,
            &mut caps.keyboard,
            &mut caps.type_text,
            &mut caps.screenshot,
            &mut caps.clipboard_read,
            &mut caps.clipboard_write,
        ] {
            if cap.available {
                *cap = Capability::unavailable(reason.clone());
            }
        }
    }
    caps
}

fn detect_compositor(
    wayland_display: &Option<String>,
    x11_display: &Option<String>,
) -> Option<String> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| std::env::var("DESKTOP_SESSION"))
        .ok()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if std::env::var_os("SWAYSOCK").is_some() || desktop.contains("sway") {
        return Some("sway".to_string());
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() || desktop.contains("hyprland") {
        return Some("hyprland".to_string());
    }
    if desktop.contains("gnome") || desktop.contains("unity") {
        return Some("gnome".to_string());
    }
    if desktop.contains("kde") || desktop.contains("plasma") {
        return Some("kde".to_string());
    }
    if wayland_display.is_some() && x11_display.is_some() && desktop.contains("wlroots") {
        return Some("wlroots".to_string());
    }
    if wayland_display.is_some() {
        if desktop.is_empty() {
            return Some("unknown".to_string());
        }
        return Some(desktop);
    }
    None
}

fn command_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

/// Parse the `interface: 'name', version: N, name: N` lines printed by
/// `wayland-info` into protocol names.
fn parse_wayland_info_protocols(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("interface:") else {
            continue;
        };
        let Some(start) = rest.find('\'') else {
            continue;
        };
        let after = &rest[start + 1..];
        let Some(end) = after.find('\'') else {
            continue;
        };
        let name = &after[..end];
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    names
}

/// Read the compositor's actual advertised globals through `wayland-info`
/// when it is installed. Without it the registry is unknown and stays
/// unavailable — a compositor's name is not evidence of its protocols.
fn detect_protocols(tools: &BTreeMap<String, bool>) -> WaylandProtocols {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("WAYLAND_SOCKET").is_some()
    {
        if let Some(names) = super::wayland_native::advertised_protocols() {
            return WaylandProtocols::from_names(&names);
        }
    }
    if !tools.get("wayland-info").copied().unwrap_or(false) {
        return WaylandProtocols::default();
    }
    let Ok(mut child) = Command::new("wayland-info")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return WaylandProtocols::default();
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return WaylandProtocols::default();
                }
                let Some(mut stdout) = child.stdout.take() else {
                    return WaylandProtocols::default();
                };
                let mut output = String::new();
                if stdout.read_to_string(&mut output).is_err() {
                    return WaylandProtocols::default();
                }
                return WaylandProtocols::from_names(&parse_wayland_info_protocols(&output));
            }
            Ok(None) if Instant::now() >= deadline => {
                if let Err(error) = child.kill() {
                    tracing::debug!(%error, "failed to kill timed-out wayland-info");
                }
                if let Err(error) = child.wait() {
                    tracing::debug!(%error, "failed to reap timed-out wayland-info");
                }
                return WaylandProtocols::default();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                tracing::debug!(%error, "failed to poll wayland-info");
                return WaylandProtocols::default();
            }
        }
    }
}

/// Tests and adapters need a capability report without touching the host.
pub fn unavailable_report(reason: &str) -> WaylandCapabilities {
    evaluate_probe(&WaylandProbe::default()).with_reason_override(reason)
}

impl WaylandCapabilities {
    fn with_reason_override(mut self, reason: &str) -> Self {
        let cap = Capability::unavailable(reason);
        if !self.screenshot.available {
            self.screenshot = cap.clone();
        }
        if !self.pointer.available {
            self.pointer = cap.clone();
        }
        if !self.keyboard.available {
            self.keyboard = cap.clone();
        }
        if !self.type_text.available {
            self.type_text = cap.clone();
        }
        if !self.clipboard_read.available {
            self.clipboard_read = cap.clone();
        }
        if !self.clipboard_write.available {
            self.clipboard_write = cap.clone();
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wl_probe() -> WaylandProbe {
        WaylandProbe {
            xdg_session_type: Some("wayland".into()),
            wayland_display: Some("wayland-0".into()),
            wayland_socket_present: true,
            compositor: Some("sway".into()),
            tools: [
                ("grim".to_string(), true),
                ("ydotool".to_string(), true),
                ("wtype".to_string(), true),
                ("wl-copy".to_string(), true),
                ("wl-paste".to_string(), true),
            ]
            .into_iter()
            .collect(),
            uinput_writable: Some(true),
            ydotool_daemon_socket: true,
            protocols: WaylandProtocols::from_names(&[
                "zwlr_screencopy_manager_v1".to_string(),
                "zwp_virtual_keyboard_manager_v1".to_string(),
                "zwlr_virtual_pointer_manager_v1".to_string(),
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn full_wlroots_probe_reports_available_capabilities_separately() {
        let caps = evaluate_probe(&wl_probe());
        assert!(caps.screenshot.available);
        assert_eq!(caps.screenshot.backend.as_deref(), Some("wlr-screencopy-native"));
        assert_eq!(caps.pointer.backend.as_deref(), Some("wlr-virtual-pointer"));
        assert_eq!(caps.keyboard.backend.as_deref(), Some("ydotool"));
        assert_eq!(caps.type_text.backend.as_deref(), Some("ydotool"));
        assert!(caps.clipboard_read.available);
        assert!(caps.clipboard_write.available);
        // Window management and observation remain honestly unavailable.
        assert!(!caps.window_management.available);
        assert!(caps
            .window_management
            .reason
            .as_deref()
            .unwrap()
            .contains("Alt+Tab"));
        assert!(!caps.window_enumeration.available);
        assert!(!caps.native_geometry.available);
        assert!(!caps.active_app.available);
        assert!(!caps.hit_test.available);
        assert!(!caps.observation_provider().available);
    }

    #[test]
    fn ydotool_without_uinput_or_daemon_is_unavailable_with_reason() {
        let mut p = wl_probe();
        p.protocols.wlr_virtual_pointer = Capability::unavailable("test: no wlr pointer");
        p.uinput_writable = Some(false);
        let caps = evaluate_probe(&p);
        assert!(!caps.pointer.available);
        assert!(caps.pointer.reason.as_deref().unwrap().contains("uinput"));
        // wtype can still type because its protocol is advertised.
        assert_eq!(caps.type_text.backend.as_deref(), Some("wtype"));
        assert_eq!(caps.keyboard.backend.as_deref(), Some("wtype"));

        let mut p = wl_probe();
        p.protocols.wlr_virtual_pointer = Capability::unavailable("test: no wlr pointer");
        p.ydotool_daemon_socket = false;
        let caps = evaluate_probe(&p);
        assert!(!caps.pointer.available);
        assert!(caps.pointer.reason.as_deref().unwrap().contains("daemon"));
    }

    #[test]
    fn missing_tools_are_reported_not_guessed() {
        let mut p = wl_probe();
        p.protocols = WaylandProtocols::default();
        p.tools.clear();
        p.uinput_writable = None;
        p.ydotool_daemon_socket = false;
        let caps = evaluate_probe(&p);
        assert!(!caps.screenshot.available);
        assert!(caps.screenshot.reason.as_deref().unwrap().contains("grim"));
        assert!(!caps.pointer.available);
        assert!(caps
            .pointer
            .reason
            .as_deref()
            .unwrap()
            .contains("ydotool is not installed"));
        assert!(!caps.type_text.available);
        assert!(!caps.clipboard_read.available);
    }

    #[test]
    fn grim_without_wlr_screencopy_is_not_advertised() {
        let mut p = wl_probe();
        p.compositor = Some("gnome".into());
        p.protocols = WaylandProtocols::default();
        p.tools.insert("ydotool".into(), false);
        p.uinput_writable = None;
        p.ydotool_daemon_socket = false;
        p.tools.insert("spectacle".into(), false);
        p.tools.insert("gnome-screenshot".into(), false);
        let caps = evaluate_probe(&p);
        assert!(!caps.screenshot.available);
        assert!(caps
            .screenshot
            .reason
            .as_deref()
            .unwrap()
            .contains("wlr_screencopy"));
        // wtype present but protocol not advertised.
        assert!(!caps.keyboard.available);
        assert!(caps.keyboard.reason.as_deref().unwrap().contains("wtype"));
    }

    #[test]
    fn desktop_screenshot_tools_work_without_wlroots_protocol() {
        let mut p = wl_probe();
        p.compositor = Some("gnome".into());
        p.protocols = WaylandProtocols::default();
        p.tools.clear();
        p.tools.insert("gnome-screenshot".into(), true);
        let caps = evaluate_probe(&p);
        assert_eq!(caps.screenshot.backend.as_deref(), Some("gnome-screenshot"));
    }

    #[test]
    fn non_wayland_session_reports_unavailable_and_empty_tree_is_never_implied() {
        let cap = unavailable_report("no Wayland session");
        assert!(!cap.any_input());
        assert!(!cap.screenshot.available);
        assert!(!cap.window_enumeration.available);
        assert!(!cap.window_management.available);
        assert!(cap.require_pointer().is_err());
        assert!(cap.require_text().is_err());
        assert!(cap.diagnostics().contains("window_management=unavailable"));
        assert!(cap.observation_provider().reason.is_some());
    }

    #[test]
    fn wayland_info_output_is_parsed_into_real_protocol_advertisement() {
        let output = "\
interface: 'wl_compositor', version: 6, name: 1
interface: 'zwlr_screencopy_manager_v1', version: 3, name: 7
interface: 'zwp_virtual_keyboard_manager_v1', version: 1, name: 12
interface: 'zwlr_virtual_pointer_manager_v1', version: 2, name: 13
";
        let names = parse_wayland_info_protocols(output);
        assert_eq!(
            names,
            vec![
                "wl_compositor",
                "zwlr_screencopy_manager_v1",
                "zwp_virtual_keyboard_manager_v1",
                "zwlr_virtual_pointer_manager_v1",
            ]
        );
        let protocols = WaylandProtocols::from_names(&names);
        assert!(protocols.wlr_screencopy.available);
        assert!(protocols.wlr_virtual_pointer.available);
        assert!(protocols.virtual_keyboard.available);
        assert!(!protocols.portal_screencast.available);
        assert!(!protocols.portal_remote_desktop.available);
    }

    #[test]
    fn wayland_info_parser_ignores_malformed_lines_and_unknown_protocols() {
        let output = "\
interface: 'zwlr_screencopy_manager_v1', version: 3, name: 7
interface: broken
not an interface: 'zwlr_virtual_pointer_manager_v1'
interface: 'zwp_virtual_keyboard_manager_v1'
";
        assert_eq!(
            parse_wayland_info_protocols(output),
            vec![
                "zwlr_screencopy_manager_v1",
                "zwp_virtual_keyboard_manager_v1"
            ]
        );
    }

    #[test]
    fn capability_serializes_with_available_and_reason() {
        let c = evaluate_probe(&wl_probe());
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["screenshot"]["available"], true);
        assert_eq!(json["window_management"]["available"], false);
        assert!(json["window_management"]["reason"].is_string());
    }

    #[test]
    fn disabled_cli_switch_turns_external_capabilities_unavailable_with_reason() {
        let mut probe = wl_probe();
        probe.cli_tools_disabled = true;
        let caps = evaluate_probe(&probe);
        // Native wlroots protocols remain usable; only CLI-backed capabilities
        // are disabled by the CLI switch.
        assert_eq!(caps.screenshot.backend.as_deref(), Some("wlr-screencopy-native"));
        assert_eq!(caps.pointer.backend.as_deref(), Some("wlr-virtual-pointer"));
        assert!(!caps.keyboard.available);
        assert!(!caps.type_text.available);
        assert!(!caps.clipboard_read.available);
        assert!(!caps.clipboard_write.available);
        for capability in [
            &caps.keyboard,
            &caps.type_text,
            &caps.clipboard_read,
            &caps.clipboard_write,
        ] {
            assert!(capability
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("SYSCITY_LINUX_WAYLAND_CLI")));
        }
    }
}
