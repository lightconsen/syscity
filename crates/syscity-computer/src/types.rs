//! Cross-platform types for Physical AI desktop abstraction.
//!
//! These types hide platform differences (xdotool vs SendKeys vs AXUIElement)
//! behind a unified interface used by the Agent / Planner layers.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Digest;

use crate::element_index::ActionTarget;

/// A point on screen in logical coordinates (0-1920 range, DPI independent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    /// Scale this point by the given DPI factor (logical → physical).
    pub fn to_physical(&self, dpi_scale: f32) -> Self {
        Self {
            x: (self.x as f32 * dpi_scale).round() as i32,
            y: (self.y as f32 * dpi_scale).round() as i32,
        }
    }

    /// Scale this point by the given DPI factor (physical → logical).
    pub fn to_logical(&self, dpi_scale: f32) -> Self {
        Self {
            x: (self.x as f32 / dpi_scale).round() as i32,
            y: (self.y as f32 / dpi_scale).round() as i32,
        }
    }
}

/// Platform DPI scale factor for converting between logical and physical
/// coordinates.
///
/// Logical coordinates are what the Agent reasons about (e.g., "click at
/// 960, 540" on a 1920x1080 logical canvas). Physical coordinates are the
/// actual pixels on screen, which differ on HiDPI / Retina displays.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DpiScale {
    /// Scale factor: physical = logical × scale.
    /// 1.0 = standard DPI (96 on Windows, 72 on macOS).
    /// 2.0 = Retina / HiDPI.
    pub scale: f32,
}

impl DpiScale {
    /// Standard 1:1 scale (no HiDPI).
    pub const STANDARD: Self = Self { scale: 1.0 };

    pub fn new(scale: f32) -> Self {
        Self { scale }
    }

    /// Detect the current platform's DPI scale at runtime.
    ///
    /// Returns a best-effort estimate. On some platforms this may
    /// require display-server queries (X11, Wayland, macOS, Windows).
    pub fn detect() -> Self {
        #[cfg(target_os = "macos")]
        {
            // macOS: try via CoreGraphics display scale
            Self::detect_macos()
        }
        #[cfg(target_os = "windows")]
        {
            Self::detect_windows()
        }
        #[cfg(target_os = "linux")]
        {
            Self::detect_linux()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            Self::STANDARD
        }
    }

    #[cfg(target_os = "macos")]
    fn detect_macos() -> Self {
        // macOS Retina: typically 2.0, can be 1.0 on external displays.
        // Without linking CoreGraphics, we shell out to `system_profiler`.
        if let Ok(output) = std::process::Command::new("system_profiler")
            .args(["SPDisplaysDataType", "-json"])
            .output()
        {
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                if let Some(displays) = json
                    .get("SPDisplaysDataType")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|v| v.get("spdisplays_ndrvs"))
                    .and_then(|v| v.as_array())
                {
                    if let Some(first) = displays.first() {
                        if let Some(res) = first.get("_spdisplays_resolution") {
                            if let Some(res_str) = res.as_str() {
                                // "Retina" in the resolution string indicates HiDPI
                                if res_str.contains("Retina") {
                                    return Self { scale: 2.0 };
                                }
                            }
                        }
                        if let Some(pixels) = first.get("_spdisplays_pixels") {
                            if let Some(px_str) = pixels.as_str() {
                                // e.g. "3840 x 2160" vs "1920 x 1080"
                                let parts: Vec<&str> = px_str.split(" x ").collect();
                                if parts.len() == 2 {
                                    if let (Ok(px_w), Ok(px_h)) = (
                                        parts[0].trim().parse::<u32>(),
                                        parts[1].trim().parse::<u32>(),
                                    ) {
                                        // Rough heuristic: if pixel dimensions are
                                        // double common logical sizes, assume 2x
                                        if (px_w >= 3840 && px_h >= 2160)
                                            || (px_w >= 2880 && px_h >= 1800)
                                        {
                                            return Self { scale: 2.0 };
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Self::STANDARD
    }

    #[cfg(target_os = "windows")]
    fn detect_windows() -> Self {
        // Windows: try via PowerShell Get-CimInstance
        if let Ok(output) = std::process::Command::new("powershell")
            .args([
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; \
                 [System.Windows.Forms.Screen]::PrimaryScreen.DeviceDpi",
            ])
            .output()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Ok(dpi) = text.trim().parse::<f32>() {
                if dpi > 0.0 {
                    return Self { scale: dpi / 96.0 };
                }
            }
        }
        Self::STANDARD
    }

    #[cfg(target_os = "linux")]
    fn detect_linux() -> Self {
        // Try X11 via xdpyinfo
        if let Ok(output) = std::process::Command::new("xdpyinfo").output() {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut screen_w_mm = 0f32;
            let mut screen_w_px = 0f32;
            let mut found = false;
            for line in text.lines() {
                if line.contains("dimensions:") {
                    // "  dimensions:    3840x2160 pixels (1016x572 millimeters)"
                    if let Some(px_part) = line.split("pixels").next() {
                        if let Some(x) = px_part.split('x').next() {
                            if let Ok(w) = x.split_whitespace().last().unwrap_or("0").parse::<f32>()
                            {
                                screen_w_px = w;
                            }
                        }
                    }
                    if let Some(mm_part) = line.split('(').nth(1) {
                        if let Some(x) = mm_part.split('x').next() {
                            if let Ok(w) = x.trim().parse::<f32>() {
                                screen_w_mm = w;
                                found = true;
                            }
                        }
                    }
                }
            }
            if found && screen_w_mm > 0.0 {
                // DPI = pixels / inches, inches = mm / 25.4
                let dpi = (screen_w_px / (screen_w_mm / 25.4)).round();
                if dpi > 96.0 {
                    return Self {
                        scale: (dpi / 96.0).clamp(1.0, 4.0),
                    };
                }
            }
        }

        // Try Wayland via gsettings (GNOME)
        if let Ok(output) = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "scaling-factor"])
            .output()
        {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Ok(scale) = text.trim().replace("uint32 ", "").parse::<f32>() {
                if scale >= 1.0 {
                    return Self { scale };
                }
            }
        }

        Self::STANDARD
    }
}

/// A rectangle on screen in logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    /// Whether two rectangles share any area.
    ///
    /// An empty rectangle overlaps nothing: it occupies no point, so a
    /// zero-width box cannot be "where the change happened". Callers that
    /// compare a changed region against an intended target need exactly this
    /// answer, and computing it by hand at each site is how off-by-one
    /// overlap checks get written.
    pub fn overlaps(&self, other: &Rect) -> bool {
        if self.width == 0 || self.height == 0 || other.width == 0 || other.height == 0 {
            return false;
        }
        let (ax0, ay0) = (self.x, self.y);
        let (ax1, ay1) = (
            self.x.saturating_add(self.width as i32),
            self.y.saturating_add(self.height as i32),
        );
        let (bx0, by0) = (other.x, other.y);
        let (bx1, by1) = (
            other.x.saturating_add(other.width as i32),
            other.y.saturating_add(other.height as i32),
        );
        ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1
    }

    /// Whether a point lies inside the rectangle. The right and bottom edges
    /// are exclusive, so a pixel at `x + width` is not inside.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.width > 0
            && self.height > 0
            && x >= self.x
            && y >= self.y
            && x < self.x.saturating_add(self.width as i32)
            && y < self.y.saturating_add(self.height as i32)
    }

    /// Scale this rect by the given DPI factor (logical → physical).
    pub fn to_physical(&self, dpi_scale: f32) -> Self {
        Self {
            x: (self.x as f32 * dpi_scale).round() as i32,
            y: (self.y as f32 * dpi_scale).round() as i32,
            width: (self.width as f32 * dpi_scale).round() as u32,
            height: (self.height as f32 * dpi_scale).round() as u32,
        }
    }

    /// Scale this rect by the given DPI factor (physical → logical).
    pub fn to_logical(&self, dpi_scale: f32) -> Self {
        Self {
            x: (self.x as f32 / dpi_scale).round() as i32,
            y: (self.y as f32 / dpi_scale).round() as i32,
            width: (self.width as f32 / dpi_scale).round() as u32,
            height: (self.height as f32 / dpi_scale).round() as u32,
        }
    }
}

/// A three-state answer about one element property.
///
/// Two states cannot hold the truth about an accessibility attribute: a read
/// that failed is not the same answer as a read that said "no", and folding
/// them together invents a fact. `Unknown` is the property this type exists
/// for — the platform did not tell us, and the caller must decide what that
/// means for *its* question (skip a rung, refuse, or proceed and say so).
///
/// `Absent` is an answer, not a gap: the element does not publish this
/// property (a static label has no `enabled`), so a gate that asks "is it
/// disabled?" is satisfied — nothing says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tri {
    /// The property was read, and has this value.
    Known(bool),
    /// The element does not publish this property.
    Absent,
    /// The read failed, or the platform does not expose the property at all.
    #[default]
    Unknown,
}

impl std::fmt::Display for Tri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Known(value) => write!(f, "{value}"),
            Self::Absent => write!(f, "absent"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

impl Tri {
    /// The value when the read succeeded.
    pub fn known(self) -> Option<bool> {
        match self {
            Self::Known(value) => Some(value),
            Self::Absent | Self::Unknown => None,
        }
    }

    /// Whether this answer positively says the gate would fail.
    ///
    /// Only `Known(false)` blocks: `Absent` means the question does not apply
    /// to this element, and `Unknown` means it was never asked.
    pub fn is_false(self) -> bool {
        matches!(self, Self::Known(false))
    }

    /// Whether anything at all is known.
    pub fn is_known(self) -> bool {
        matches!(self, Self::Known(_))
    }
}

impl From<Option<bool>> for Tri {
    /// `None` is "the platform did not answer" — `Unknown`, never `Absent`:
    /// a parser that returns `None` has not established that the element
    /// declines to publish the property.
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(value) => Self::Known(value),
            None => Self::Unknown,
        }
    }
}

/// A UI element as seen by the accessibility / UI automation layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    /// Platform-specific unique identifier (may be empty if unavailable).
    pub id: String,
    /// Role: "button", "text_field", "window", "menu", "checkbox", etc.
    pub role: String,
    /// Human-readable label / text.
    pub label: Option<String>,
    /// Current value (for inputs, checkboxes, sliders).
    pub value: Option<String>,
    /// Bounding box in logical coordinates, when the platform published one.
    ///
    /// `None` is a read failure, and is deliberately not (0,0,0,0): an element
    /// with no geometry cannot be clicked, and pretending it sits at the
    /// origin makes it look like an invisible-but-valid target.
    pub bounds: Option<Rect>,
    /// Whether the element is enabled for interaction.
    pub enabled: Tri,
    /// Whether the element currently has keyboard focus.
    pub focused: Tri,
    /// The actions the element itself says it supports (`AXActions` on macOS,
    /// `GetSupportedPatterns()` on Windows, the AT-SPI action names).
    ///
    /// `None` means the platform did not report them; `Some(vec![])` means it
    /// answered "none", which is a different and more useful fact. This is
    /// what the accessibility rung gates on — see
    /// [`UiElement::supports_ax_action`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
    /// Child elements (tree structure).
    pub children: Vec<UiElement>,
    /// How many children the platform said this element has, when it said.
    ///
    /// This is what makes "the tree is complete" a decidable proposition
    /// rather than a hope: a node whose `children_count` is larger than
    /// `children.len()` was cut by the walker's depth or line budget, and a
    /// caller looking for an element under it is not looking at everything.
    /// `None` means the platform did not report a count — which is not the
    /// same as "no children".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_count: Option<u32>,
    /// Whether this node's children were cut short by the read.
    ///
    /// Distinct from a short `children` list: an element can have no children
    /// *and* be complete. Only a platform that knows it stopped early sets
    /// this; for trees read through a budget the walker stamps it itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Whether the platform marks this control as protected/sensitive (for
    /// example an AT-SPI password text field with the `PROTECTED` state).
    ///
    /// This is a platform fact, not a heuristic: callers must refuse to read
    /// or mutate a protected control regardless of its label.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
}

/// Parse a UI element from accessibility tool JSON output.
/// Handles the format produced by platform accessibility tools:
/// `{ role, name, value, enabled, x, y, width, height, actions, children }`.
///
/// A missing coordinate or an unreadable `enabled` no longer drops the element
/// or invents a value: the geometry becomes `None` and the flag `Unknown`, so
/// the element still exists and still says what the platform did not answer.
/// Only `role` is required — an element with no role cannot be described at
/// all.
pub fn ui_element_from_accessibility_json(value: &serde_json::Value) -> Option<UiElement> {
    let obj = value.as_object()?;
    let role = obj.get("role")?.as_str()?.to_string();
    let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let x = obj.get("x").and_then(|v| v.as_i64()).map(|v| v as i32);
    let y = obj.get("y").and_then(|v| v.as_i64()).map(|v| v as i32);
    let width = obj
        .get("width")
        .and_then(|v| v.as_i64())
        .map(|v| v.max(0) as u32);
    let height = obj
        .get("height")
        .and_then(|v| v.as_i64())
        .map(|v| v.max(0) as u32);
    let bounds = match (x, y, width, height) {
        (Some(x), Some(y), Some(width), Some(height)) => Some(Rect::new(x, y, width, height)),
        _ => None,
    };
    let enabled = match obj.get("enabled") {
        // A key that is present but not a boolean is a read failure, not a
        // silent `true`: the caller decides, and `Unknown` says so.
        Some(value) => Tri::from(value.as_bool()),
        None => Tri::Unknown,
    };
    let focused = Tri::from(obj.get("focused").and_then(|v| v.as_bool()));
    let value = obj.get("value").and_then(|v| v.as_str()).map(String::from);
    let actions = obj.get("actions").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    });

    let children = obj
        .get("children")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(ui_element_from_accessibility_json)
                .collect()
        })
        .unwrap_or_default();

    // A platform that reports how many children it has, and reports a
    // `truncated` flag, is the only one that can make "the tree is complete"
    // decidable. Both are optional, and neither is invented.
    let children_count = obj
        .get("children_count")
        .and_then(|v| v.as_u64())
        .map(|v| v.min(u32::MAX as u64) as u32);
    let truncated = obj
        .get("truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let protected = obj
        .get("protected")
        .or_else(|| obj.get("protected_control"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    Some(UiElement {
        // `AutomationId` when the application publishes one; snapshot-path
        // ids are filled in by `element_index::assign_ids` for the rest.
        id: obj
            .get("identifier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        role,
        label: if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        },
        value,
        bounds,
        enabled,
        focused,
        actions,
        children,
        children_count,
        truncated,
        protected,
    })
}

/// Parse a list of UI elements from accessibility tool result data.
pub fn parse_accessibility_elements(data: Option<&serde_json::Value>) -> Vec<UiElement> {
    data.and_then(|d| d.get("elements"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(ui_element_from_accessibility_json)
                .collect()
        })
        .unwrap_or_default()
}

/// The error a failed accessibility read should surface as.
///
/// A read can fail three ways, and they are not interchangeable:
///
/// - the OS refused it (Accessibility permission missing) — retrying is
///   pointless until a human grants it;
/// - it ran out of time — the tree was too deep or the platform too slow,
///   and a shallower read or a retry may work;
/// - it said something else — a spawn error, malformed output.
///
/// Reporting all three as "no permission" sent callers to the permission pane
/// for a tree that was merely too deep, which is the macOS bug this replaces.
pub fn accessibility_read_error(
    data: Option<&serde_json::Value>,
    message: &str,
    timed_out: bool,
) -> crate::ComputerError {
    if let Some(kind) = data
        .and_then(|d| d.get("permission_kind"))
        .and_then(|v| v.as_str())
    {
        let kind = match kind {
            "screen_recording" => MacosPermissionKind::ScreenRecording,
            "post_event" => MacosPermissionKind::PostEvent,
            "listen_event" => MacosPermissionKind::ListenEvent,
            _ => MacosPermissionKind::Accessibility,
        };
        return if kind == MacosPermissionKind::ScreenRecording {
            crate::ComputerError::ScreenRecordingDenied
        } else {
            crate::ComputerError::PermissionMissing { kind }
        };
    }
    let needs_permission = data
        .and_then(|d| d.get("needs_permission"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if needs_permission {
        crate::ComputerError::AccessibilityDenied
    } else if timed_out || message.to_ascii_lowercase().contains("timed out") {
        crate::ComputerError::Timeout
    } else {
        crate::ComputerError::ToolFailed(message.to_string())
    }
}

impl UiElement {
    /// Find the first element matching the given role (depth-first).
    pub fn find_by_role(&self, role: &str) -> Option<&UiElement> {
        if self.role == role {
            return Some(self);
        }
        for child in &self.children {
            if let found @ Some(_) = child.find_by_role(role) {
                return found;
            }
        }
        None
    }

    /// Find the first element whose label contains the given text.
    pub fn find_by_label_contains(&self, text: &str) -> Option<&UiElement> {
        if self
            .label
            .as_ref()
            .map(|l| l.contains(text))
            .unwrap_or(false)
        {
            return Some(self);
        }
        for child in &self.children {
            if let found @ Some(_) = child.find_by_label_contains(text) {
                return found;
            }
        }
        None
    }

    /// Compute the center point of this element's bounds, when it has any.
    ///
    /// `None` for an element whose geometry could not be read: aiming a click
    /// at a made-up point is worse than saying the element cannot be clicked.
    pub fn center(&self) -> Option<Point> {
        let bounds = self.bounds?;
        Some(Point::new(
            bounds.x + bounds.width as i32 / 2,
            bounds.y + bounds.height as i32 / 2,
        ))
    }

    /// Whether this node's children are known to be cut short.
    ///
    /// True when the read said so, or when the platform reported more children
    /// than it handed over. Both mean the same thing to a caller: an element
    /// that cannot be found here may still exist below.
    pub fn children_incomplete(&self) -> bool {
        self.truncated
            || self
                .children_count
                .is_some_and(|count| (count as usize) > self.children.len())
    }

    /// Whether this subtree and all of its descendants are complete.
    pub fn subtree_is_complete(&self) -> bool {
        !self.children_incomplete() && self.children.iter().all(UiElement::subtree_is_complete)
    }

    /// Whether every element in `roots` was read in full.
    ///
    /// This is the proposition a resolution result needs: "not found" is only
    /// conclusive when the tree that was searched was whole.
    ///
    /// A read that produced **no roots at all** does not claim completeness.
    /// "This desktop has no controls on it" and "this reader got nothing" look
    /// identical in an empty list, and only one of the two is an answer.
    /// Treating the other as whole is how a Wayland portal query once told the
    /// agent, in the tree's own format, that there was nothing to look at —
    /// see `platform::wayland::accessibility`. The distinction that survives:
    /// a *node* with no children is a leaf and is complete; a *tree* with no
    /// roots is a read that established nothing.
    pub fn tree_is_complete(roots: &[UiElement]) -> bool {
        !roots.is_empty() && roots.iter().all(UiElement::subtree_is_complete)
    }

    /// Whether the element says it supports this accessibility action.
    ///
    /// The answer is three-state because the platform's answer is: an element
    /// that does not publish its action list is not an element that supports
    /// nothing. `Absent` is the only answer that closes the rung; `Unknown`
    /// leaves the decision to the caller, which today means "try it anyway" —
    /// the same behaviour as before this gate existed.
    pub fn supports_ax_action(&self, action: &AxAction) -> Tri {
        let Some(actions) = self.actions.as_ref() else {
            return Tri::Unknown;
        };
        let wanted = action.declared_names();
        let supported = actions.iter().any(|declared| {
            wanted
                .iter()
                .any(|name| declared.eq_ignore_ascii_case(name))
        });
        Tri::Known(supported)
    }
}

/// A captured screenshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Screenshot {
    /// Base64-encoded PNG image.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base64: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// File path on disk (if screenshot was persisted). Preferred over base64
    /// for large images to avoid serialization overhead.
    #[serde(skip)]
    pub file_path: Option<std::path::PathBuf>,
    /// Wall-clock capture timestamp. Skipped in serialization since Instant is
    /// not natively supported by serde.
    #[serde(skip, default = "instant_now")]
    pub timestamp: std::time::Instant,
    /// Content digest of the captured bytes, when they are known:
    /// `sha256:<64 hex>`, the same key the attachment store files objects
    /// under.
    ///
    /// Two captures of an unchanged screen have the same digest, which is what
    /// lets a run stop re-encoding, re-uploading and re-billing an image it has
    /// already sent. `None` means the bytes were not measured (a file-only
    /// capture that has not been read yet, or a placeholder with no payload) —
    /// an unknown digest must never compare equal to another unknown one, so
    /// callers compare `Some` against `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl Screenshot {
    /// Construct with an in-memory base64 payload (no file backing).
    ///
    /// The digest is computed here when the payload decodes, so every consumer
    /// of a capture sees the same key the store will file it under.
    pub fn new(base64: String, width: u32, height: u32) -> Self {
        let digest = digest_of_base64(&base64);
        Self {
            base64,
            width,
            height,
            file_path: None,
            timestamp: std::time::Instant::now(),
            digest,
        }
    }

    /// Construct with a file path reference (no base64 payload).
    ///
    /// The digest stays `None`: a path is not a measurement of what is behind
    /// it, and nothing in the attach path reads the file (an attachment needs
    /// the bytes in hand to send them), so an unknown digest costs nothing.
    pub fn with_file(file_path: std::path::PathBuf, width: u32, height: u32) -> Self {
        Self {
            base64: String::new(),
            width,
            height,
            file_path: Some(file_path),
            timestamp: std::time::Instant::now(),
            digest: None,
        }
    }
}

/// Whether any element in the tree (including nested children) matches the
/// role, and the label substring when one was named. Shared by verification
/// and the adapter wait loops.
pub fn ui_tree_contains(roots: &[UiElement], role: &str, label: Option<&str>) -> bool {
    fn walk(nodes: &[UiElement], role: &str, label: Option<&str>) -> bool {
        nodes.iter().any(|element| {
            let role_ok = element.role.eq_ignore_ascii_case(role);
            let label_ok = match label {
                None => true,
                Some(needle) => element
                    .label
                    .as_deref()
                    .is_some_and(|el| el.contains(needle)),
            };
            (role_ok && label_ok) || walk(&element.children, role, label)
        })
    }
    walk(roots, role, label)
}

/// Helpers for deterministic test frames.
impl Screenshot {
    /// A real, decodable screenshot whose pixels vary deterministically with
    /// `tag`. Tests that compare frames must feed the pixel-diff path valid
    /// images (a tag string is not a PNG and is correctly rejected as
    /// unreadable by the vision decoder).
    #[doc(hidden)]
    pub fn test_frame(tag: &str) -> Self {
        Self::test_frame_sized(tag, 64, 64)
    }

    /// A real, decodable `width × height` test frame whose solid colour is a
    /// deterministic function of `tag`.
    #[doc(hidden)]
    pub fn test_frame_sized(tag: &str, width: u32, height: u32) -> Self {
        #[cfg(feature = "vision")]
        {
            use base64::Engine as _;
            let mut h: u64 = 1469598103934665603;
            for b in tag.bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(1099511628211);
            }
            let color = [
                (h & 0xff) as u8,
                ((h >> 8) & 0xff) as u8,
                ((h >> 16) & 0xff) as u8,
            ];
            let img = image::RgbImage::from_pixel(width, height, image::Rgb(color));
            let mut buf = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .expect("test PNG encodes");
            Self::new(base64::engine::general_purpose::STANDARD.encode(&buf), width, height)
        }
        #[cfg(not(feature = "vision"))]
        {
            use base64::Engine as _;
            let mut h: u64 = 1469598103934665603;
            for b in tag.bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(1099511628211);
            }
            let bytes = [((h >> 8) & 0xff) as u8, ((h >> 16) & 0xff) as u8]
                .into_iter()
                .chain(tag.bytes())
                .collect::<Vec<_>>();
            Self::new(base64::engine::general_purpose::STANDARD.encode(&bytes), width, height)
        }
    }
}

/// Decode a base64 payload and return its content digest.
///
/// Public because the driver needs the key for a `Screenshot` whose digest
/// field was not populated (a platform adapter that built the struct by
/// hand), and computing it a second way would be a second definition of the
/// store key.
pub fn digest_of_base64(base64: &str) -> Option<String> {
    let bytes = base64_bytes(base64)?;
    Some(format!("sha256:{}", hex::encode(sha2::Sha256::digest(&bytes))))
}

/// Decode a standard base64 payload, or `None` when it is empty or invalid.
///
/// `pub(crate)` because a platform adapter has to look at the bytes a tool
/// handed it — to read the picture's real size — before it can build a
/// `Screenshot`, and decoding it a second way would be a second definition of
/// what the payload is.
pub fn base64_bytes(base64: &str) -> Option<Vec<u8>> {
    if base64.is_empty() {
        return None;
    }
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(base64)
        .ok()
}

/// Serde helper: skip serializing default-false flags.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Serde helper: default value for `#[serde(skip)]` timestamp fields.
fn instant_now() -> std::time::Instant {
    std::time::Instant::now()
}

/// Mouse button for click / drag actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// Scroll direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// How to locate a click target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickTarget {
    /// Absolute logical coordinate.
    Coordinate(Point),
    /// Platform-specific accessibility element ID.
    ElementId(String),
    /// Find element by label text (partial match).
    ElementLabel(String),
    /// Find element by role, then by label.
    ElementRoleLabel { role: String, label: String },
}

/// Active IME composition state for the focused window.
///
/// On Windows this is read through IMM32 (`ImmGetCompositionStringW`) so a
/// model can see the in-progress composition string, its cursor position, and
/// the most recently committed result before deciding whether to accept,
/// cancel, or keep typing. Platforms without an IME reader return `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImeComposition {
    /// Whether an IME is open for the focused window.
    pub open: bool,
    /// The in-progress composition string, if any.
    pub composition: String,
    /// Cursor position within `composition`, in UTF-16 code units.
    pub cursor: u32,
    /// The most recently committed IME result string, if any.
    pub result: String,
}

/// A desktop action the agent wants to perform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAction {
    /// Capture a screenshot (optionally of a sub-region).
    Screenshot { region: Option<Rect> },
    /// Click somewhere on screen.
    Click {
        target: ClickTarget,
        button: MouseButton,
    },
    /// Double-click.
    DoubleClick {
        target: ClickTarget,
        button: MouseButton,
    },
    /// Move the pointer onto a control and leave it there, as a probe.
    ///
    /// This is not a click that forgot to press: it is the only way to ask
    /// "does this control respond to the pointer" without reading an
    /// `enabled` flag the platform may not publish. A control that repaints
    /// under the pointer is one a person would try; one that does not is
    /// either inert or styled with no hover state at all — the answer is a
    /// probability, and the step says so rather than dressing it up as fact.
    ///
    /// The pointer *stays* on the target, because that is what a person does
    /// while looking. The step that runs next sees whatever the hover opened
    /// (a tooltip, a highlighted row), so a hover that covers something is
    /// followed by [`Self::PointerMove`] to somewhere empty — the move-away is
    /// part of the gesture, not an afterthought.
    Hover { target: ClickTarget },
    /// Move the pointer to a point, without pressing anything.
    ///
    /// The companion to [`Self::Hover`]: it is how a tooltip or a hover menu
    /// is dismissed so the next capture shows the screen rather than the
    /// pointer's wake. It changes only the pointer's position, so it is not
    /// expected to change the screen and is not verified against one.
    PointerMove { to: Point },
    /// Type text (as if typed by keyboard).
    ///
    /// `target` names the field to type into when the caller has one. The
    /// session then prefers to set the field's value through accessibility
    /// (`AXSetValue` / UIA `ValuePattern`) — no focus, no keystroke, no race —
    /// and falls back to focusing it and typing, and finally to whatever holds
    /// focus. Without a target there is nothing to set, so it types blind.
    Type {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<ClickTarget>,
        /// Select the field's existing contents before typing, so the new
        /// text replaces the value instead of appending to it.
        #[serde(default, skip_serializing_if = "is_false")]
        replace: bool,
        /// Optional delay between typed characters, in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_ms: Option<u64>,
    },
    /// Perform one explicit accessibility action on an element.
    ///
    /// Unlike a click or a typed value this does not walk a pixel/keyboard
    /// fallback ladder: the caller asked for a semantic control action, so an
    /// unsupported platform refuses instead of simulating something nearby.
    Semantic {
        target: ClickTarget,
        action: AxAction,
    },
    /// Press key combination (e.g. ["ctrl", "c"]).
    KeyPress { keys: Vec<String> },
    /// Scroll at a location.
    Scroll {
        target: ClickTarget,
        direction: ScrollDirection,
        amount: i32,
    },
    /// Drag from one point to another.
    ///
    /// `duration_ms` spreads the gesture over time and `steps` asks for that
    /// many intermediate motion events. Both are optional; without them the
    /// adapter performs its default drag.
    Drag {
        from: ClickTarget,
        to: ClickTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<u32>,
    },
    /// Read the accessibility UI tree of the active (or named) app.
    ReadUiTree { app: Option<String> },
    /// Launch an application.
    LaunchApp {
        name: String,
        args: Vec<String>,
        /// Wait for the app to be ready (window appears).
        wait_for_ready: bool,
    },
    /// Activate / focus a window by title pattern.
    ActivateWindow { title_pattern: String },
    /// Close a window by title pattern.
    CloseWindow { title_pattern: String },
    /// List all visible windows on the desktop.
    ListWindows,
    /// Get the geometry (position + size) of a specific window.
    GetWindowGeometry { title_pattern: String },
    /// Move a window to an absolute screen position.
    MoveWindow {
        title_pattern: String,
        x: i32,
        y: i32,
    },
    /// Resize a window to an absolute width and height.
    ResizeWindow {
        title_pattern: String,
        width: u32,
        height: u32,
    },
    /// Minimize (iconify) a window.
    MinimizeWindow { title_pattern: String },
    /// Maximize (zoom) a window.
    MaximizeWindow { title_pattern: String },
    /// Wait for a duration.
    Wait { milliseconds: u64 },
    /// Read clipboard.
    ClipboardGet,
    /// Write to clipboard.
    ClipboardSet { text: String },
    /// Query system resource status (CPU, memory, disk, network, uptime).
    GetSystemStatus,
    /// List running processes, optionally filtered by name.
    ListProcesses {
        filter: Option<String>,
        limit: Option<usize>,
    },
    /// Kill a process by PID or name.
    KillProcess {
        pid: Option<u32>,
        name: Option<String>,
        force: bool,
    },
    /// Restart a process by PID or name.
    RestartProcess {
        pid: Option<u32>,
        name: Option<String>,
        force: bool,
    },
    /// Set process priority (nice value on Unix, priority class on Windows).
    SetProcessPriority {
        pid: Option<u32>,
        name: Option<String>,
        /// Unix nice value: -20 (highest) to 19 (lowest).
        /// Windows priority class: 0=Idle, 1=BelowNormal, 2=Normal,
        /// 3=AboveNormal, 4=High, 5=Realtime.
        priority: i32,
    },
}

/// Upper bounds for model-supplied gesture timing. They keep a single step
/// from turning into an unbounded sleep while leaving room for slow human-like
/// drags and deliberate inter-key delays.
pub const MAX_DRAG_DURATION_MS: u64 = 60_000;
pub const MAX_DRAG_STEPS: u32 = 500;
pub const MAX_TYPE_INTERVAL_MS: u64 = 5_000;

impl DesktopAction {
    /// Reject timing options that are negative-like (zero steps) or outside
    /// the bounded ranges, before any platform process is started.
    pub fn option_error(&self) -> Option<String> {
        match self {
            DesktopAction::Drag { duration_ms, steps, .. } => {
                if let Some(ms) = duration_ms {
                    if *ms > MAX_DRAG_DURATION_MS {
                        return Some(format!(
                            "drag duration_ms {ms} exceeds the {MAX_DRAG_DURATION_MS} ms bound"
                        ));
                    }
                }
                if let Some(steps) = steps {
                    if *steps == 0 || *steps > MAX_DRAG_STEPS {
                        return Some(format!(
                            "drag steps {steps} must be between 1 and {MAX_DRAG_STEPS}"
                        ));
                    }
                }
                None
            }
            DesktopAction::Type { interval_ms, .. } => {
                if let Some(ms) = interval_ms {
                    if *ms > MAX_TYPE_INTERVAL_MS {
                        return Some(format!(
                            "type interval_ms {ms} exceeds the {MAX_TYPE_INTERVAL_MS} ms bound"
                        ));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Whether acting on this needs the one input handle a display has.
    ///
    /// A machine has one pointer and one focus. Two tasks injecting input at
    /// the same time interleave: one types into a field while the other
    /// clicks elsewhere, and both report success. This is the classification
    /// the planner's concurrent batch uses to decide which tasks may overlap
    /// — observation may, input may not.
    ///
    /// The line is drawn wide on purpose. Scrolling moves the content under
    /// the pointer and a window action moves the focus, so both are input even
    /// though neither types a character: after either, an unaimed keystroke
    /// lands somewhere it was not meant to. A `hover` and a `pointer_move`
    /// are input for the same reason — the pointer is the one thing this
    /// machine has one of, and a keystroke after a hover lands wherever the
    /// hover left focus. Callers that are unsure belong on the input side,
    /// where the cost is waiting and the alternative is a wrong action
    /// reported as a right one.
    pub fn needs_input_lock(&self) -> bool {
        !matches!(
            self,
            DesktopAction::Screenshot { .. }
                | DesktopAction::ReadUiTree { .. }
                | DesktopAction::ListWindows
                | DesktopAction::GetWindowGeometry { .. }
                | DesktopAction::ListProcesses { .. }
                | DesktopAction::GetSystemStatus
                | DesktopAction::ClipboardGet
                | DesktopAction::Wait { .. }
        )
    }
}

/// A file entry returned by BrowseFiles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
    pub modified_secs: u64,
    pub is_directory: bool,
}

/// Which rung of the action ladder produced a result.
///
/// The ladder is about *how the action was aimed*, not about how the screen
/// was captured: the same snapshot supports an accessibility action on an
/// element and a click on its center.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rung {
    /// Accessibility action on the element itself
    /// (`AXPress` / UIA `Invoke` / AT-SPI `doAction`). Independent of
    /// z-order and of where the window happens to be.
    AxAction,
    /// A click at the element's center, or at a coordinate.
    Pixel,
    /// Keyboard: focus the element, then drive it with keys.
    Keyboard,
    /// The page itself, through the browser's protocol: the element is found
    /// in the document by role and name instead of by picture or by focus.
    /// Only web content has this rung.
    Page,
}

impl Rung {
    /// The rung's stable wire name (`ax_action` / `pixel` / `keyboard` /
    /// `page`), as the evidence object and the run timeline spell it.
    pub fn rung_name(self) -> &'static str {
        rung_name(self)
    }
}

/// A native accessibility action to perform on an element.
///
/// These map onto the platform's own action vocabulary rather than guessed
/// pointer gestures. A provider advertises the actions it can actually carry;
/// an unsupported action is refused, never simulated with a nearby click.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxAction {
    /// Press the element as its control type understands it.
    Press,
    /// Invoke the element's primary action where the platform distinguishes it.
    Invoke,
    /// Toggle a checkable/openable control.
    Toggle,
    /// Select an item.
    Select,
    /// Add an item to a multi-selection.
    AddToSelection,
    /// Remove an item from a multi-selection.
    RemoveFromSelection,
    /// Expand an expandable control.
    Expand,
    /// Collapse a collapsible control.
    Collapse,
    /// Increment a range or spin control.
    Increment,
    /// Decrement a range or spin control.
    Decrement,
    /// Open a control's context/menu action.
    ShowMenu,
    /// Scroll the element through its native scroll action.
    ///
    /// Direction-specific provider actions map to `scroll_up`, `scroll_down`,
    /// `scroll_left` and `scroll_right`; a platform that exposes no semantic
    /// scroll action refuses instead of injecting wheel input.
    Scroll { direction: ScrollDirection },
    /// Set the element's value (text fields, editable combos, range values).
    SetValue { value: String },
    /// Give the element keyboard focus.
    Focus,
}

impl AxAction {
    /// Short name, for evidence and logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Invoke => "invoke",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::AddToSelection => "add_to_selection",
            Self::RemoveFromSelection => "remove_from_selection",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
            Self::ShowMenu => "show_menu",
            Self::Scroll { direction: ScrollDirection::Up } => "scroll_up",
            Self::Scroll {
                direction: ScrollDirection::Down,
            } => "scroll_down",
            Self::Scroll {
                direction: ScrollDirection::Left,
            } => "scroll_left",
            Self::Scroll {
                direction: ScrollDirection::Right,
            } => "scroll_right",
            Self::SetValue { .. } => "set_value",
            Self::Focus => "focus",
        }
    }

    /// Parse a wire action name plus optional value.
    pub fn from_name(name: &str, value: Option<String>) -> Option<Self> {
        match name.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "press" => Some(Self::Press),
            "invoke" => Some(Self::Invoke),
            "toggle" => Some(Self::Toggle),
            "select" => Some(Self::Select),
            "add_to_selection" | "add_selection" => Some(Self::AddToSelection),
            "remove_from_selection" | "remove_selection" => Some(Self::RemoveFromSelection),
            "expand" => Some(Self::Expand),
            "collapse" => Some(Self::Collapse),
            "increment" => Some(Self::Increment),
            "decrement" => Some(Self::Decrement),
            "show_menu" | "showmenu" | "menu" => Some(Self::ShowMenu),
            "scroll_up" | "scrollup" => Some(Self::Scroll { direction: ScrollDirection::Up }),
            "scroll_down" | "scrolldown" => Some(Self::Scroll {
                direction: ScrollDirection::Down,
            }),
            "scroll_left" | "scrollleft" => Some(Self::Scroll {
                direction: ScrollDirection::Left,
            }),
            "scroll_right" | "scrollright" => Some(Self::Scroll {
                direction: ScrollDirection::Right,
            }),
            "scroll" => {
                value.and_then(|direction| match direction.trim().to_ascii_lowercase().as_str() {
                    "up" => Some(Self::Scroll { direction: ScrollDirection::Up }),
                    "down" => Some(Self::Scroll {
                        direction: ScrollDirection::Down,
                    }),
                    "left" => Some(Self::Scroll {
                        direction: ScrollDirection::Left,
                    }),
                    "right" => Some(Self::Scroll {
                        direction: ScrollDirection::Right,
                    }),
                    _ => None,
                })
            }
            "set_value" | "set_text" => value.map(|value| Self::SetValue { value }),
            "focus" => Some(Self::Focus),
            _ => None,
        }
    }

    /// The names a platform may publish for "this element supports me".
    ///
    /// Three vocabularies answer the same question: macOS `AXActions`
    /// (`AXPress`, `AXValueChanged`), UIA patterns (`Invoke`, `Value`,
    /// `SelectionItem`), and AT-SPI action names (`click`, `set-value`,
    /// `grab-focus`). Matching is case-insensitive and ignores punctuation,
    /// because each platform spells its own list differently.
    pub fn declared_names(&self) -> &'static [&'static str] {
        match self {
            Self::Press => &[
                // macOS
                "AXPress",
                // UIA patterns
                "Invoke",
                "Toggle",
                "ExpandCollapse",
                "SelectionItem",
                // AT-SPI
                "click",
                "press",
                "activate",
                "toggle",
            ],
            Self::Invoke => &["AXPress", "Invoke", "activate", "invoke"],
            Self::Toggle => &["AXPress", "Toggle", "check", "toggle"],
            Self::Select => &["SelectionItem", "select"],
            Self::AddToSelection => &["SelectionItem", "add_to_selection", "add-selection"],
            Self::RemoveFromSelection => {
                &["SelectionItem", "remove_from_selection", "remove-selection"]
            }
            Self::Expand => &["ExpandCollapse", "expand"],
            Self::Collapse => &["ExpandCollapse", "collapse"],
            Self::Increment => &["AXIncrement", "increment"],
            Self::Decrement => &["AXDecrement", "decrement"],
            Self::ShowMenu => &["AXShowMenu", "show-menu", "show_menu", "showmenu"],
            Self::Scroll { .. } => &[
                "Scroll",
                "scroll_up",
                "scroll-up",
                "scroll_down",
                "scroll-down",
                "scroll_left",
                "scroll-left",
                "scroll_right",
                "scroll-right",
            ],
            Self::SetValue { .. } => &[
                // macOS
                "AXValueChanged",
                "AXConfirm",
                // UIA patterns
                "Value",
                "RangeValue",
                "ExpandCollapse",
                "Text",
                // AT-SPI
                "set-value",
                "set_text",
                "set_text_contents",
            ],
            Self::Focus => &[
                // macOS
                "AXFocused",
                // UIA patterns
                "SelectionItem",
                "Value",
                // AT-SPI
                "grab-focus",
                "grab_focus",
            ],
        }
    }
}

/// What is known about whether an action reached the element at all.
///
/// Separate from [`ActionEffect`], which answers a different question. A
/// platform can deliver an action reliably and still tell you nothing about
/// what happened there — that is `DeliveredUnverified`, and it is the honest
/// answer for an accessibility action that returned no error but was never
/// observed. Collapsing it into `Confirmed` is how "sent" quietly becomes
/// "done".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryDisposition {
    /// Nothing was established: the rung could not run, or did not report.
    #[default]
    Unknown,
    /// The action never reached the element.
    NotDelivered,
    /// The request was sent and the platform's answer cannot be trusted.
    DeliveryUncertain,
    /// The action reached the element but its effect was not observed.
    DeliveredUnverified,
    /// The action reached the element and its effect was observed.
    DeliveredVerified,
}

impl DeliveryDisposition {
    /// Machine-readable name, for the tool result payload.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::NotDelivered => "not_delivered",
            Self::DeliveryUncertain => "delivery_uncertain",
            Self::DeliveredUnverified => "delivered_unverified",
            Self::DeliveredVerified => "delivered_verified",
        }
    }

    /// Whether repeating the action is safe.
    ///
    /// Only a delivery that never happened is safe to repeat. Anything that
    /// reached the element may or may not have taken, so a retry either
    /// doubles the effect or is pointless.
    pub fn retry(self) -> RetryDisposition {
        match self {
            Self::NotDelivered => RetryDisposition::Safe,
            Self::Unknown => RetryDisposition::Unknown,
            Self::DeliveryUncertain | Self::DeliveredUnverified | Self::DeliveredVerified => {
                RetryDisposition::Unsafe
            }
        }
    }

    /// Whether the effect was observed.
    pub fn verified(self) -> bool {
        matches!(self, Self::DeliveredVerified)
    }
}

/// Whether the caller may repeat an action that did not visibly succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryDisposition {
    /// Nothing is known about delivery, so a retry is a guess.
    #[default]
    Unknown,
    /// The action never reached anything; repeating it is safe.
    Safe,
    /// The action may have taken; repeating it compounds the effect.
    Unsafe,
}

impl RetryDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Safe => "safe",
            Self::Unsafe => "unsafe",
        }
    }

    pub fn is_safe(self) -> bool {
        matches!(self, Self::Safe)
    }
}

/// What is known about whether an action took effect.
///
/// Five values, because fewer cannot hold the truth. `Confirmed` is reserved
/// for an effect that was actually observed: an accessibility action that
/// reported no error, or a screen that changed as intended. A pixel click that
/// "succeeded" in the sense that the pointer moved is `Unverifiable`.
///
/// `Partial` and `Refused` separate two failures that used to look alike:
/// an action that was delivered but only partly applied (the click landed in
/// the field, only some of the text arrived) must not be retried blindly —
/// retrying compounds it — while one the platform refused never ran at all,
/// and needs the *caller* to change something (a fresh element id, a
/// permission, a different rung) rather than another attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionEffect {
    /// The effect was observed.
    Confirmed,
    /// Nothing was established: no read-back was possible.
    Unverifiable,
    /// The action was delivered but the screen did not change when it should
    /// have.
    SuspectedNoop,
    /// The action was delivered and something changed, but not all of what
    /// was asked for — inspect before retrying, or the retry doubles it.
    Partial,
    /// The action never ran: the platform rejected it (stale element,
    /// missing permission, unsupported control). The caller must change the
    /// request; repeating it produces the same refusal.
    Refused,
}

impl ActionEffect {
    /// Machine-readable effect name, for the tool result payload.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Unverifiable => "unverifiable",
            Self::SuspectedNoop => "suspected_noop",
            Self::Partial => "partial",
            Self::Refused => "refused",
        }
    }

    /// Whether this effect means the caller should try a higher rung.
    ///
    /// Not for `Partial` or `Refused`: a partial action already changed
    /// something (escalating would apply it twice), and a refused one was
    /// never delivered (escalating re-sends the same refused request).
    pub fn should_escalate(self) -> bool {
        matches!(self, Self::SuspectedNoop | Self::Unverifiable)
    }

    /// Whether the action needs a human/model decision before anything else
    /// happens: the screen may now be in a half-applied state.
    pub fn needs_inspection(self) -> bool {
        matches!(self, Self::Partial | Self::Refused)
    }
}

/// The next rung to try when an action did not take.
///
/// Mirrors the escalation hints Cua emits: a pixel rung is offered when an
/// accessibility action failed, a foreground rung when a pixel click may have
/// gone to the wrong window, and a page rung when neither worked and the
/// caller should re-observe instead of retrying blindly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Escalation {
    /// Retry aimed at the element's pixels.
    Px,
    /// Bring the window to the front, then retry.
    Foreground,
    /// Stop retrying this action; re-read the page/tree.
    Page,
}

/// How input may be delivered to the machine.
///
/// Accessibility actions and the page rung are background by nature: they act
/// on an element, not on the pointer or the focus. The input-layer rungs
/// (pixel, keyboard) are not, and on a desktop someone else is using they are
/// the difference between doing the work and taking over the screen. A
/// session asked for `Background` must refuse an input-layer action that has
/// no background mechanism rather than quietly deliver it in the foreground.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// Deliver wherever the action lands: the pointer may move and the focus
    /// may change.
    #[default]
    Foreground,
    /// Deliver only if the action can reach the app without taking the
    /// foreground; otherwise refuse and say why.
    Background,
}

/// A snapshot of the observation a desktop action was chosen against.
///
/// This is the shared safety contract between perception and dispatch. A
/// caller records the binding produced by the most recent observation and
/// passes it back with a mutating request. Adapters and the desktop authority
/// may then refuse an action when the window, focus, display or backend
/// changed after that observation, instead of delivering input to a screen
/// that no longer exists.
///
/// Every extension field is optional so bindings serialized before the
/// platform plans landed keep deserializing. `coordinate_space_known` is
/// deliberately fail-closed: an old JSON payload where it is absent reads as
/// `false` and is treated as unknown rather than as a valid mapping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationBinding {
    /// Snapshot id the observation came from, when the adapter indexes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<u64>,
    /// Monotonic sequence number for the observation in its backend.
    #[serde(default)]
    pub observation_seq: u64,
    /// Backend that produced the observation (`x11_native`, `atspi_worker`,
    /// `wgc`, `dxgi`, `uia`, `legacy`, ...). Free-form so platform adapters
    /// can name their native path without a shared enum growing per OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Generation of the observing session, when the backend tracks one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_generation: Option<u64>,
    /// Display the observation covers (platform-defined identifier as text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    /// Display pixel dimensions at capture time, when known. Together with
    /// `display_bounds` this pins the capture scale so a later preflight can
    /// refuse an action planned against a different geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_pixel_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_pixel_height: Option<u32>,
    /// Bounds of that display in screen points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_bounds: Option<Rect>,
    /// Scale factor between captured pixels and screen points.
    #[serde(default = "default_display_scale")]
    pub display_scale: f64,
    /// Window the observation was taken from, as opaque platform text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    /// macOS window number, when the backend reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_number: Option<u64>,
    /// Windows HWND token, when the backend reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_hwnd_token: Option<String>,
    /// Generation of that window handle, when tracked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_generation: Option<u64>,
    /// Window bounds in screen points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<Rect>,
    /// Owning application pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_pid: Option<i32>,
    /// Generation of that process, when tracked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_generation: Option<u64>,
    /// Owning application name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Window that held focus at capture time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<String>,
    /// Focused window identity at capture time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_window: Option<String>,
    /// Whether the pixel-to-point mapping is known for this capture.
    #[serde(default)]
    pub coordinate_space_known: bool,
    /// Capture timestamp in Unix milliseconds, when the backend has one.
    #[serde(default)]
    pub captured_at_ms: u64,
    /// Bounds of the element the action targets, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_bounds: Option<Rect>,
}

fn default_display_scale() -> f64 {
    1.0
}

impl Default for ObservationBinding {
    fn default() -> Self {
        Self {
            snapshot_id: None,
            observation_seq: 0,
            backend: None,
            session_generation: None,
            display_id: None,
            display_pixel_width: None,
            display_pixel_height: None,
            display_bounds: None,
            display_scale: 1.0,
            window_id: None,
            window_number: None,
            window_hwnd_token: None,
            window_generation: None,
            window_bounds: None,
            app_pid: None,
            process_generation: None,
            app_name: None,
            active_window: None,
            focus_window: None,
            coordinate_space_known: false,
            captured_at_ms: 0,
            target_bounds: None,
        }
    }
}

impl ObservationBinding {
    /// Whether this binding names enough context to prove an observation.
    ///
    /// A default/legacy binding (no backend, sequence or window) cannot claim
    /// an observed window; adapters that do not publish a binding return
    /// `None` instead.
    pub fn is_known(&self) -> bool {
        self.backend.is_some()
            || self.observation_seq > 0
            || self.snapshot_id.is_some()
            || self.window_id.is_some()
            || self.window_number.is_some()
            || self.window_hwnd_token.is_some()
    }

    /// Current wall-clock time in milliseconds since the Unix epoch.
    pub fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// A binding with the minimum identity fields for a backend.
    pub fn new(backend: impl Into<String>) -> Self {
        Self {
            backend: Some(backend.into()),
            captured_at_ms: Self::now_ms(),
            ..Self::default()
        }
    }

    /// Record the backend-local observation sequence number.
    pub fn with_observation_seq(mut self, observation_seq: u64) -> Self {
        self.observation_seq = observation_seq;
        self
    }

    /// Record the display geometry the observation was taken from.
    pub fn with_display(mut self, display_id: impl Into<String>, bounds: Rect, scale: f64) -> Self {
        self.display_id = Some(display_id.into());
        self.display_bounds = Some(bounds);
        self.display_scale = if scale > 0.0 { scale } else { 1.0 };
        self.coordinate_space_known = true;
        self
    }

    /// Record the window the observation was bound to.
    pub fn with_window(
        mut self,
        window_id: impl Into<String>,
        bounds: Option<Rect>,
        app_name: Option<String>,
        app_pid: Option<i32>,
        process_generation: Option<u64>,
    ) -> Self {
        self.window_id = Some(window_id.into());
        self.window_bounds = bounds;
        self.app_name = app_name;
        self.app_pid = app_pid;
        self.process_generation = process_generation;
        self
    }

    /// Record the observing session generation.
    pub fn with_generation(mut self, session_generation: u64) -> Self {
        self.session_generation = Some(session_generation);
        self
    }

    /// Record the active/focused window identities.
    pub fn with_active_focus(
        mut self,
        active_window: Option<String>,
        focus_window: Option<String>,
    ) -> Self {
        self.active_window = active_window;
        self.focus_window = focus_window;
        self
    }

    /// Record the bounds of the element the action targets.
    pub fn with_target_bounds(mut self, bounds: Option<Rect>) -> Self {
        self.target_bounds = bounds;
        self
    }
}

/// What an adapter is asked to validate immediately before dispatch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreflightRequest {
    /// The action about to be dispatched.
    pub action: DesktopAction,
    /// Resolved target, when the ladder has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ActionTarget>,
    /// Observation the action was chosen against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ObservationBinding>,
    /// Session mutation epoch expected by this dispatch.
    #[serde(default)]
    pub expected_epoch: u64,
    /// The session's current mutation epoch, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_epoch: Option<u64>,
    /// How the action is expected to be delivered; focus checks differ for
    /// background delivery.
    #[serde(default)]
    pub delivery: DeliveryMode,
    /// The ladder rung being preflighted, when the caller knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rung: Option<Rung>,
    /// Desktop session id the caller believes it owns, when the platform
    /// tracks session ownership (Windows desktop sessions). Optional so
    /// adapters without a session concept ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Whether the session classified the target as sensitive/protected.
    /// Canonical session-level policy still refuses sensitive targets before
    /// preflight unless the caller opted in; native adapters use this for
    /// their own sensitive-control gate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sensitive: bool,
}

impl PreflightRequest {
    /// Build a preflight request for an action at the expected mutation epoch.
    pub fn new(action: DesktopAction, expected_epoch: u64) -> Self {
        Self {
            action,
            target: None,
            binding: None,
            expected_epoch,
            current_epoch: None,
            delivery: DeliveryMode::Foreground,
            rung: None,
            session_id: None,
            sensitive: false,
        }
    }

    /// Attach the desktop session id the caller believes it owns.
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    /// Mark this request as targeting a sensitive/protected control.
    pub fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.sensitive = sensitive;
        self
    }

    /// Attach the ladder rung being preflighted.
    pub fn with_rung(mut self, rung: Rung) -> Self {
        self.rung = Some(rung);
        self
    }

    /// Attach the requested delivery mode.
    pub fn with_delivery(mut self, delivery: DeliveryMode) -> Self {
        self.delivery = delivery;
        self
    }

    /// Attach the resolved target.
    pub fn with_target(mut self, target: Option<ActionTarget>) -> Self {
        self.target = target;
        self
    }

    /// Attach the observation the action was chosen against.
    pub fn with_binding(mut self, binding: Option<ObservationBinding>) -> Self {
        self.binding = binding;
        self
    }
}

/// The adapter's answer to a preflight check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum PreflightVerdict {
    /// The action may be dispatched.
    Proceed,
    /// The action must not be dispatched; nothing was delivered.
    Refused(PreflightRefusal),
}

impl PreflightVerdict {
    /// Whether the action may be dispatched.
    pub fn is_proceed(&self) -> bool {
        matches!(self, Self::Proceed)
    }

    /// The refusal, when the adapter refused.
    pub fn refusal(&self) -> Option<&PreflightRefusal> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Proceed => None,
        }
    }
}

/// Why a preflight check refused an action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightRefusal {
    /// Stable machine-readable reason (`stale_observation`, `occluded`,
    /// `focus_changed`, `allowlist_unresolved`, ...).
    pub code: String,
    /// What the caller must do before trying again.
    pub recovery: String,
    /// Platform detail retained by native evaluators for diagnostics.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// What was in the way, when the backend can name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occluder: Option<Occluder>,
    /// Application that currently owns the target, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_app: Option<String>,
}

/// Input accepted as a refusal code.
///
/// Shared callers pass a string code and recovery text. Platform-native
/// evaluators pass a typed [`PreflightRefusalCode`] and diagnostic detail;
/// its default recovery guidance is filled in automatically so both collapse
/// into the canonical refusal schema.
pub trait PreflightCodeInput {
    /// Split into `(code, detail, recovery)`.
    fn refusal_parts(self, message: String) -> (String, String, String);
}

impl PreflightCodeInput for PreflightRefusalCode {
    fn refusal_parts(self, message: String) -> (String, String, String) {
        (self.as_str().to_string(), message, self.recovery().to_string())
    }
}

impl PreflightCodeInput for &str {
    fn refusal_parts(self, message: String) -> (String, String, String) {
        (self.to_string(), String::new(), message)
    }
}

impl PreflightCodeInput for String {
    fn refusal_parts(self, message: String) -> (String, String, String) {
        (self, String::new(), message)
    }
}

impl PreflightCodeInput for &String {
    fn refusal_parts(self, message: String) -> (String, String, String) {
        (self.clone(), String::new(), message)
    }
}

impl PreflightRefusal {
    /// Build a refusal with its recovery guidance.
    pub fn new<C, M>(code: C, message: M) -> Self
    where
        C: PreflightCodeInput,
        M: Into<String>,
    {
        let (code, detail, recovery) = code.refusal_parts(message.into());
        Self {
            code,
            recovery,
            detail,
            occluder: None,
            current_app: None,
        }
    }

    /// Override the recovery guidance.
    pub fn with_recovery(mut self, recovery: impl Into<String>) -> Self {
        self.recovery = recovery.into();
        self
    }

    /// Attach diagnostic detail.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// Attach the occluding element, when one was identified.
    pub fn with_occluder(mut self, occluder: Occluder) -> Self {
        self.occluder = Some(occluder);
        self
    }

    /// Attach the application the platform currently sees.
    pub fn with_current_app(mut self, app: impl Into<Option<String>>) -> Self {
        self.current_app = app.into();
        self
    }

    /// Default recovery guidance for a refusal code.
    pub fn recovery_for(code: &str) -> &'static str {
        match code {
            "stale_observation" => {
                "re-observe the screen and resolve the target again before acting"
            }
            "display_changed" => {
                "the display layout changed since the observation; re-observe and re-plan"
            }
            "session_reconnected" => {
                "the desktop session reconnected; re-observe the new session before acting"
            }
            "window_missing" => {
                "the window the observation was bound to is gone or belongs to a new process; \
                 re-observe and target the current window"
            }
            "minimized" => "the target window is minimized; restore it or choose a visible window",
            "occluded" => {
                "another window is in the way; dismiss or move it, re-observe and target again"
            }
            "focus_changed" => {
                "focus changed since the observation; re-observe before sending keys or text"
            }
            "geometry_changed" => {
                "the target moved or resized since the observation; re-observe and re-plan"
            }
            "provider_unavailable" => {
                "the native desktop provider is unavailable; restore the session or use the \
                 documented legacy fallback"
            }
            "text_unmappable" => {
                "the text contains characters the current keyboard map cannot produce; \
                 change the layout or paste instead"
            }
            "protected_control" => {
                "the target is a protected password/credential control; it cannot be written \
                 or read through automation"
            }
            "allowlist_unresolved" => {
                "the receiving application could not be established for the allowlist; make the \
                 target explicit or resolve the allowlist failure first"
            }
            "input_not_ready" => {
                "confirm held-input cleanup before sending any further input; input is blocked \
                 until cleanup succeeds"
            }
            _ => "re-observe the screen and re-plan the action",
        }
    }

    /// Build a refusal using the default recovery guidance for its code.
    pub fn for_code(code: &str) -> Self {
        Self::new(code, Self::recovery_for(code))
    }

    /// A one-line explanation suitable for an `ActionResult` message.
    pub fn summary(&self) -> String {
        let mut line = if self.detail.is_empty() {
            format!("{} — {}", self.code, self.recovery)
        } else {
            format!("{}: {} — {}", self.code, self.detail, self.recovery)
        };
        if let Some(occluder) = &self.occluder {
            line.push_str(&format!(" (occluded by {})", occluder.summary()));
        }
        if let Some(app) = &self.current_app {
            line.push_str(&format!(" (current app: {app})"));
        }
        line
    }

    /// The canonical `refused: ...` message for this refusal.
    ///
    /// A typed code's diagnostic detail is placed between the code and the
    /// recovery guidance; legacy string-code refusals carry their text in the
    /// recovery field, so their message keeps the original shape.
    pub fn message(&self) -> String {
        let mut line = if self.detail.is_empty() {
            format!("refused: {} — {}", self.code, self.recovery)
        } else {
            format!("refused: {}: {} — {}", self.code, self.detail, self.recovery)
        };
        if let Some(occluder) = &self.occluder {
            line.push_str(&format!(" (occluded by {})", occluder.summary()));
        }
        if let Some(app) = &self.current_app {
            line.push_str(&format!(" (current app: {app})"));
        }
        line
    }
}

/// The lifecycle of held input (keys or pointer buttons still down).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupState {
    /// The action never held input, or cleanup is unnecessary.
    #[default]
    NotNeeded,
    /// Held input was released and confirmed.
    Completed,
    /// Held input may still be down; new input is blocked until cleanup.
    Pending,
    /// An attempt to release held input failed; still blocked.
    Failed,
    /// The backend cannot say whether input is still held; still blocked.
    Unknown,
}

impl CleanupState {
    /// Machine-readable cleanup state name, for diagnostics and evidence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotNeeded => "not_needed",
            Self::Completed => "completed",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this state permits new input.
    pub fn permits_input(self) -> bool {
        matches!(self, Self::NotNeeded | Self::Completed)
    }

    /// Whether this cleanup result blocks a new input dispatch.
    pub fn blocks_new_input(self) -> bool {
        !self.permits_input()
    }
}

/// A prefix of a batch that the input backend reported accepting before it
/// stopped. Indices are zero-based; `accepted` is the leading event count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AcceptedInputPrefix {
    pub requested: usize,
    pub accepted: usize,
}

impl<'de> Deserialize<'de> for AcceptedInputPrefix {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Map { requested: usize, accepted: usize },
            Text(String),
        }

        match Repr::deserialize(deserializer)? {
            Repr::Map { requested, accepted } => Ok(Self::new(requested, accepted)),
            Repr::Text(text) => parse_legacy_accepted_prefix(&text).ok_or_else(|| {
                serde::de::Error::custom(format!("invalid accepted prefix: {text}"))
            }),
        }
    }
}

/// Parse the legacy `"accepted/requested"` prefix string so older serialized
/// evidence keeps loading after the canonical typed schema replaced it.
fn parse_legacy_accepted_prefix(text: &str) -> Option<AcceptedInputPrefix> {
    let (accepted, requested) = text.trim().split_once('/')?;
    Some(AcceptedInputPrefix::new(
        requested.trim().parse().ok()?,
        accepted.trim().parse().ok()?,
    ))
}

impl AcceptedInputPrefix {
    pub fn new(requested: usize, accepted: usize) -> Self {
        Self {
            requested,
            accepted: accepted.min(requested),
        }
    }

    pub fn is_partial(self) -> bool {
        self.accepted < self.requested
    }
}

/// Legacy Windows-native refusal codes. Shared refusals use the stable string
/// in [`PreflightRefusal::code`]; this enum keeps the platform-native
/// evaluator's typed codes and maps them into that canonical vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightRefusalCode {
    StaleObservation,
    FocusChanged,
    GeometryChanged,
    Minimized,
    Occluded,
    TargetMissing,
    WrongSession,
    SecureDesktop,
    UipiDenied,
    PermissionUnavailable,
    BackendUnavailable,
    TargetSensitive,
    InputNotReady,
}

impl PreflightRefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaleObservation => "stale_observation",
            Self::FocusChanged => "focus_changed",
            Self::GeometryChanged => "geometry_changed",
            Self::Minimized => "minimized",
            Self::Occluded => "occluded",
            Self::TargetMissing => "target_missing",
            Self::WrongSession => "wrong_session",
            Self::SecureDesktop => "secure_desktop",
            Self::UipiDenied => "uipi_denied",
            Self::PermissionUnavailable => "permission_unavailable",
            Self::BackendUnavailable => "backend_unavailable",
            Self::TargetSensitive => "target_sensitive",
            Self::InputNotReady => "input_not_ready",
        }
    }

    /// Default recovery guidance for the code.
    pub fn recovery(self) -> &'static str {
        PreflightRefusal::recovery_for(self.as_str())
    }
}

impl From<PreflightRefusalCode> for String {
    fn from(code: PreflightRefusalCode) -> Self {
        code.as_str().to_string()
    }
}

impl PartialEq<PreflightRefusalCode> for String {
    fn eq(&self, other: &PreflightRefusalCode) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<String> for PreflightRefusalCode {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

/// The ledger entry for input that this session may still be holding down.
///
/// A drag or a chord leaves a button or key pressed if the driving task is
/// cancelled, times out or panics mid-gesture. The next action must not be
/// delivered into that state; the originating owner/backend is the only one
/// allowed to release it. This is checkpointable so resume blocks input until
/// cleanup is confirmed rather than replaying.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HeldInputState {
    /// Keys currently believed held, in press order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    /// Pointer buttons currently believed held (`left`, `right`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<String>,
    /// Cleanup lifecycle.
    #[serde(default)]
    pub cleanup: CleanupState,
    /// Session owner expected to release the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Backend that pressed the input; only it may release it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Observation current when the held input was pressed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ObservationBinding>,
    /// Human-readable cleanup reason carried by legacy checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Wall-clock time the held record was last reserved, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at_ms: Option<u64>,
}

impl HeldInputState {
    /// Whether any key or button is recorded as held.
    pub fn has_held(&self) -> bool {
        !self.keys.is_empty() || !self.buttons.is_empty()
    }

    /// Whether new input must be refused until cleanup succeeds.
    pub fn blocks_input(&self) -> bool {
        !self.cleanup.permits_input()
            || (self.has_held() && self.cleanup != CleanupState::Completed)
    }

    /// Whether cleanup is outstanding.
    pub fn pending(&self) -> bool {
        matches!(
            self.cleanup,
            CleanupState::Pending | CleanupState::Failed | CleanupState::Unknown
        )
    }

    /// Record that input was pressed and needs cleanup if the gesture does not
    /// finish cleanly.
    pub fn record_held(
        &mut self,
        owner: Option<String>,
        backend: Option<String>,
        key: Option<String>,
        button: Option<String>,
    ) {
        self.owner = owner;
        self.backend = backend;
        self.cleanup = CleanupState::Pending;
        self.recorded_at_ms = Some(ObservationBinding::now_ms());
        if let Some(key) = key {
            if !self.keys.contains(&key) {
                self.keys.push(key);
            }
        }
        if let Some(button) = button {
            if !self.buttons.contains(&button) {
                self.buttons.push(button);
            }
        }
    }

    /// Clear the ledger after cleanup is confirmed.
    pub fn mark_completed(&mut self) {
        self.keys.clear();
        self.buttons.clear();
        self.cleanup = CleanupState::Completed;
        self.recorded_at_ms = None;
    }

    /// Age of this held record at `now_ms`, when it carries a timestamp.
    pub fn age_ms(&self, now_ms: u64) -> Option<u64> {
        self.recorded_at_ms
            .map(|recorded| now_ms.saturating_sub(recorded))
    }

    /// Mark a cleanup attempt failed or unknown; input stays blocked.
    pub fn mark_blocked(&mut self, cleanup: CleanupState) {
        self.cleanup = if matches!(
            cleanup,
            CleanupState::Pending | CleanupState::Failed | CleanupState::Unknown
        ) {
            cleanup
        } else {
            CleanupState::Unknown
        };
    }

    /// Whether new input is allowed. An empty fresh state allows input.
    pub fn permits_input(&self) -> bool {
        !self.blocks_input()
    }

    /// One-line summary of the held input and cleanup state.
    pub fn summary(&self) -> String {
        if let Some(reason) = &self.reason {
            return reason.clone();
        }
        let held = self
            .keys
            .iter()
            .chain(self.buttons.iter())
            .cloned()
            .collect::<Vec<_>>();
        if held.is_empty() {
            format!("held input cleanup: {:?}", self.cleanup)
        } else {
            format!("held input ({}) cleanup: {:?}", held.join(", "), self.cleanup)
        }
    }
}

/// Evidence attached to an action result: which rung ran and what it
/// established.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionEvidence {
    pub rung: Rung,
    pub effect: ActionEffect,
    /// Whether the action reached the element, as the driver reported it.
    ///
    /// Kept apart from `effect` because the platform usually knows this and
    /// rarely knows the effect: "delivered, unverified" must not be told as
    /// "confirmed", and must not be told as "failed" either.
    pub delivery: DeliveryDisposition,
    /// Whether repeating the action is safe — derived from `delivery`, unless
    /// the adapter explicitly overrides it.
    pub retry: RetryDisposition,
    pub escalation: Option<Escalation>,
    /// Rungs that were tried and rejected, lowest first.
    pub tried: Vec<Rung>,
    /// What the caller must change for a refused (or half-applied) action to
    /// succeed — e.g. "re-read the UI tree and use a fresh element id".
    pub recovery: Option<String>,
    /// The element that was in the way, when the platform could name it.
    ///
    /// Present when a hit test found something other than the target at the
    /// point the action would land on. This is the difference between "the
    /// click did nothing" and "the click went to the dialog on top".
    pub occluder: Option<Occluder>,
    /// Held-input cleanup status for this action.
    pub cleanup: Option<CleanupState>,
    /// Whether the action reached native dispatch. `Some(false)` means it
    /// was refused or failed before calling the backend.
    pub dispatched: Option<bool>,
    /// Whether a side effect may have happened even though the result is
    /// uncertain. When true a caller must re-observe, never auto-retry.
    pub mutation_may_have_occurred: Option<bool>,
    /// A prefix of input that the backend accepted before an error/timeout.
    pub accepted_prefix: Option<AcceptedInputPrefix>,
    /// Native backend that handled the action (`x11`, `wgc`, `uia`, ...).
    pub backend: Option<String>,
    /// Preflight refusal that stopped the action before dispatch.
    pub preflight_refusal: Option<PreflightRefusal>,
    /// Observation binding the action was dispatched against.
    pub observation: Option<ObservationBinding>,
    /// Session mutation epoch when the action was considered.
    pub mutation_epoch: Option<u64>,
    /// Pending held-input cleanup that blocks further input, if any.
    pub held_input: Option<String>,
    /// Identifier of the filesystem rollback snapshot taken before this step,
    /// when one exists. This is only a file/directory snapshot — never a UI
    /// undo claim.
    pub rollback_snapshot_id: Option<String>,
}

impl Serialize for ActionEvidence {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("rung", &self.rung)?;
        map.serialize_entry("effect", &self.effect)?;
        map.serialize_entry("delivery", &self.delivery)?;
        map.serialize_entry("retry", &self.retry)?;
        if let Some(escalation) = &self.escalation {
            map.serialize_entry("escalation", escalation)?;
        }
        if !self.tried.is_empty() {
            map.serialize_entry("tried", &self.tried)?;
        }
        if let Some(recovery) = &self.recovery {
            map.serialize_entry("recovery", recovery)?;
        }
        if let Some(occluder) = &self.occluder {
            map.serialize_entry("occluder", occluder)?;
        }
        if let Some(cleanup) = &self.cleanup {
            map.serialize_entry("cleanup", cleanup)?;
        }
        if let Some(dispatched) = &self.dispatched {
            map.serialize_entry("dispatched", dispatched)?;
        }
        if let Some(may) = &self.mutation_may_have_occurred {
            map.serialize_entry("mutation_may_have_occurred", may)?;
        }
        if let Some(prefix) = &self.accepted_prefix {
            map.serialize_entry("accepted_prefix", prefix)?;
        }
        if let Some(backend) = &self.backend {
            map.serialize_entry("backend", backend)?;
            // Legacy Windows-branch key; kept so existing callers that
            // read `native_backend` keep working.
            map.serialize_entry("native_backend", backend)?;
        }
        if let Some(refusal) = &self.preflight_refusal {
            map.serialize_entry("preflight_refusal", refusal)?;
        }
        if let Some(observation) = &self.observation {
            map.serialize_entry("observation", observation)?;
        }
        if let Some(epoch) = &self.mutation_epoch {
            map.serialize_entry("mutation_epoch", epoch)?;
        }
        if let Some(held_input) = &self.held_input {
            map.serialize_entry("held_input", held_input)?;
        }
        if let Some(rollback) = &self.rollback_snapshot_id {
            map.serialize_entry("rollback_snapshot_id", rollback)?;
        }
        map.end()
    }
}

#[derive(Deserialize)]
struct ActionEvidenceWire {
    rung: Rung,
    effect: ActionEffect,
    #[serde(default)]
    delivery: DeliveryDisposition,
    #[serde(default)]
    retry: RetryDisposition,
    #[serde(default)]
    escalation: Option<Escalation>,
    #[serde(default)]
    tried: Vec<Rung>,
    #[serde(default)]
    recovery: Option<String>,
    #[serde(default)]
    occluder: Option<Occluder>,
    #[serde(default)]
    cleanup: Option<CleanupState>,
    #[serde(default)]
    dispatched: Option<bool>,
    #[serde(default)]
    mutation_may_have_occurred: Option<bool>,
    #[serde(default)]
    accepted_prefix: Option<AcceptedInputPrefix>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    native_backend: Option<String>,
    #[serde(default)]
    preflight_refusal: Option<PreflightRefusal>,
    #[serde(default)]
    observation: Option<ObservationBinding>,
    #[serde(default)]
    mutation_epoch: Option<u64>,
    #[serde(default)]
    held_input: Option<String>,
    #[serde(default)]
    rollback_snapshot_id: Option<String>,
}

impl<'de> Deserialize<'de> for ActionEvidence {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ActionEvidenceWire::deserialize(deserializer)?;
        Ok(Self {
            rung: wire.rung,
            effect: wire.effect,
            delivery: wire.delivery,
            retry: wire.retry,
            escalation: wire.escalation,
            tried: wire.tried,
            recovery: wire.recovery,
            occluder: wire.occluder,
            cleanup: wire.cleanup,
            dispatched: wire.dispatched,
            mutation_may_have_occurred: wire.mutation_may_have_occurred,
            accepted_prefix: wire.accepted_prefix,
            backend: wire.backend.or(wire.native_backend),
            preflight_refusal: wire.preflight_refusal,
            observation: wire.observation,
            mutation_epoch: wire.mutation_epoch,
            held_input: wire.held_input,
            rollback_snapshot_id: wire.rollback_snapshot_id,
        })
    }
}

/// Something other than the target that receives events at the action point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occluder {
    /// Role of the element that would receive the click / key event.
    pub role: String,
    /// Its accessibility label, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
}

/// What the platform's hit test says about a point.
///
/// This is the answer to "what would receive a click here", which is a
/// different question from "where is the element I named". An action aimed at
/// a point is only the action the caller intended when the two are the same
/// element, and only the platform can say whether they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTestResult {
    /// The target itself receives the event.
    ReachesTarget,
    /// Something else does; it is named so the refusal can say what.
    InterceptedBy(Occluder),
    /// The platform could not answer — no hit test, no permission, or the
    /// point is outside every window. Never treated as "clear": an answer
    /// nobody got is not a yes.
    Unknown,
}

impl HitTestResult {
    /// The occluder, when the point was intercepted.
    pub fn occluder(&self) -> Option<&Occluder> {
        match self {
            Self::InterceptedBy(occluder) => Some(occluder),
            _ => None,
        }
    }

    /// Whether this result positively says the point is clear.
    ///
    /// Only `ReachesTarget` does. `Unknown` is not clearance.
    pub fn is_clear(&self) -> bool {
        matches!(self, Self::ReachesTarget)
    }
}

impl Occluder {
    pub fn new(role: impl Into<String>, label: Option<String>) -> Self {
        Self {
            role: role.into(),
            label,
            bounds: None,
        }
    }

    pub fn with_bounds(mut self, bounds: Rect) -> Self {
        self.bounds = Some(bounds);
        self
    }

    /// One-line rendering, for evidence summaries.
    pub fn summary(&self) -> String {
        match self.label.as_deref().filter(|l| !l.is_empty()) {
            Some(label) => format!("{} {:?}", self.role, label),
            None => self.role.clone(),
        }
    }
}

impl ActionEvidence {
    pub fn new(rung: Rung, effect: ActionEffect) -> Self {
        Self {
            rung,
            effect,
            delivery: DeliveryDisposition::Unknown,
            retry: RetryDisposition::Unknown,
            escalation: None,
            tried: Vec::new(),
            recovery: None,
            occluder: None,
            cleanup: None,
            dispatched: None,
            mutation_may_have_occurred: None,
            accepted_prefix: None,
            backend: None,
            preflight_refusal: None,
            observation: None,
            mutation_epoch: None,
            held_input: None,
            rollback_snapshot_id: None,
        }
    }

    /// Attach the held-input cleanup status.
    pub fn with_cleanup(mut self, cleanup: CleanupState) -> Self {
        self.cleanup = Some(cleanup);
        self
    }

    /// Mark whether native dispatch was attempted.
    pub fn with_dispatched(mut self, dispatched: bool) -> Self {
        self.dispatched = Some(dispatched);
        self
    }

    /// Mark whether a side effect may have occurred without a confirmed
    /// result.
    pub fn with_mutation_may_have_occurred(mut self, may_have: bool) -> Self {
        self.mutation_may_have_occurred = Some(may_have);
        self
    }

    /// Record a partial native batch prefix as `accepted/requested`.
    pub fn with_accepted_prefix(mut self, prefix: AcceptedInputPrefix) -> Self {
        self.accepted_prefix = Some(prefix);
        self
    }

    /// Mark an uncertain mutation: delivery is uncertain and retrying is
    /// unsafe unless the caller re-observes.
    pub fn with_uncertain_mutation(mut self, accepted_prefix: Option<AcceptedInputPrefix>) -> Self {
        self.delivery = DeliveryDisposition::DeliveryUncertain;
        self.retry = RetryDisposition::Unsafe;
        self.dispatched = Some(true);
        self.mutation_may_have_occurred = Some(true);
        if accepted_prefix.is_some() {
            self.accepted_prefix = accepted_prefix;
        }
        self
    }

    /// Attach a preflight refusal.
    pub fn with_preflight_refusal(mut self, refusal: PreflightRefusal) -> Self {
        self.preflight_refusal = Some(refusal);
        self
    }

    /// Attach the observation and mutation epoch this action was judged on.
    pub fn with_observation(mut self, binding: Option<ObservationBinding>, epoch: u64) -> Self {
        self.observation = binding;
        self.mutation_epoch = Some(epoch);
        self
    }

    /// Attach the native backend name.
    pub fn with_native_backend(mut self, backend: impl Into<String>) -> Self {
        self.backend = Some(backend.into());
        self
    }

    /// Attach the backend label that produced the observation/action.
    pub fn with_backend(mut self, backend: impl Into<String>) -> Self {
        self.backend = Some(backend.into());
        self
    }

    /// Record how far the action got, and derive retry safety from it.
    pub fn with_delivery(mut self, delivery: DeliveryDisposition) -> Self {
        self.delivery = delivery;
        self.retry = delivery.retry();
        self
    }

    /// An adapter that knows better than the delivery table may say so.
    pub fn with_retry(mut self, retry: RetryDisposition) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_occluder(mut self, occluder: Occluder) -> Self {
        self.occluder = Some(occluder);
        self
    }

    pub fn with_recovery(mut self, recovery: impl Into<String>) -> Self {
        self.recovery = Some(recovery.into());
        self
    }

    pub fn with_escalation(mut self, escalation: Escalation) -> Self {
        self.escalation = Some(escalation);
        self
    }

    pub fn with_tried(mut self, tried: Vec<Rung>) -> Self {
        self.tried = tried;
        self
    }

    /// Whether this evidence says the action was dispatched or may have
    /// mutated the target.
    pub fn may_have_dispatched(&self) -> bool {
        self.dispatched == Some(true)
            || self.mutation_may_have_occurred == Some(true)
            || matches!(
                self.delivery,
                DeliveryDisposition::DeliveryUncertain
                    | DeliveryDisposition::DeliveredUnverified
                    | DeliveryDisposition::DeliveredVerified
            )
    }

    /// Attach the observation/epoch/cleanup facts a checkpoint needs.
    pub fn with_checkpoint_state(
        mut self,
        observation: Option<crate::ObservationBinding>,
        mutation_epoch: Option<u64>,
        backend: Option<String>,
        held_input: Option<String>,
        rollback_snapshot_id: Option<String>,
    ) -> Self {
        self.observation = observation;
        self.mutation_epoch = mutation_epoch;
        self.backend = backend;
        self.held_input = held_input;
        self.rollback_snapshot_id = rollback_snapshot_id;
        self
    }

    /// One-line rendering for the tool output the model reads.
    pub fn summary(&self) -> String {
        let mut line = format!("rung={} effect={}", rung_name(self.rung), self.effect.as_str());
        if self.delivery != DeliveryDisposition::Unknown {
            line.push_str(&format!(" delivered={}", self.delivery.as_str()));
            line.push_str(&format!(" retry={}", self.retry.as_str()));
        }
        if !self.tried.is_empty() {
            let previous: Vec<&str> = self.tried.iter().map(|r| rung_name(*r)).collect();
            line.push_str(&format!(" tried={}", previous.join(",")));
        }
        if let Some(next) = self.escalation {
            let next = match next {
                Escalation::Px => "px",
                Escalation::Foreground => "foreground",
                Escalation::Page => "page",
            };
            line.push_str(&format!(" escalate={next}"));
        }
        if let Some(occluder) = &self.occluder {
            line.push_str(&format!(" occluded_by={}", occluder.summary()));
        }
        if let Some(recovery) = &self.recovery {
            line.push_str(&format!(" recovery={recovery}"));
        }
        if self.dispatched == Some(true) {
            line.push_str(" dispatched=true");
        }
        if let Some(cleanup) = self.cleanup {
            if cleanup != CleanupState::NotNeeded {
                line.push_str(&format!(" cleanup={}", cleanup.as_str()));
            }
        }
        if let Some(prefix) = &self.accepted_prefix {
            line.push_str(&format!(" accepted_prefix={}/{}", prefix.accepted, prefix.requested));
        }
        if let Some(refusal) = &self.preflight_refusal {
            line.push_str(&format!(" preflight_refused={}", refusal.code));
        }
        line
    }

    /// The rung's stable name.
    pub fn rung_name(&self) -> &'static str {
        rung_name(self.rung)
    }

    /// The stable name of any rung.
    pub fn rung_of(rung: Rung) -> &'static str {
        rung_name(rung)
    }
}

fn rung_name(rung: Rung) -> &'static str {
    match rung {
        Rung::AxAction => "ax_action",
        Rung::Pixel => "pixel",
        Rung::Keyboard => "keyboard",
        Rung::Page => "page",
    }
}

fn escalation_name(escalation: Escalation) -> &'static str {
    match escalation {
        Escalation::Px => "px",
        Escalation::Foreground => "foreground",
        Escalation::Page => "page",
    }
}

/// Result of executing a desktop action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionResult {
    pub success: bool,
    pub message: String,
    /// Screenshot taken after the action (for verification).
    pub screenshot_after: Option<Screenshot>,
    /// Structured data (e.g. UI tree after the action).
    pub data: Option<serde_json::Value>,
    /// Which rung ran and what it established, when the adapter can say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ActionEvidence>,
}

impl ActionResult {
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            success: true,
            message: message.into(),
            screenshot_after: None,
            data: None,
            evidence: None,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            screenshot_after: None,
            data: None,
            evidence: None,
        }
    }

    /// This result, with everything it established in `data`.
    ///
    /// The model does not read the typed fields — it reads the tool result's
    /// text and, when the harness lets it through, the `data` object. The
    /// structured evidence is written here so `ActionEvidence`'s machine
    /// vocabulary survives the trip to the caller.
    pub fn with_evidence(mut self, evidence: ActionEvidence) -> Self {
        let data = self.data.get_or_insert_with(|| serde_json::json!({}));
        if let Some(obj) = data.as_object_mut() {
            obj.insert("rung".to_string(), serde_json::json!(rung_name(evidence.rung)));
            obj.insert("effect".to_string(), serde_json::json!(evidence.effect.as_str()));
            obj.insert("delivered".to_string(), serde_json::json!(evidence.delivery.as_str()));
            obj.insert("retry".to_string(), serde_json::json!(evidence.retry.as_str()));
            if let Some(next) = evidence.escalation {
                obj.insert("escalation".to_string(), serde_json::json!(escalation_name(next)));
            }
            if !evidence.tried.is_empty() {
                obj.insert(
                    "tried".to_string(),
                    serde_json::json!(evidence
                        .tried
                        .iter()
                        .map(|r| rung_name(*r))
                        .collect::<Vec<_>>()),
                );
            }
            if let Some(recovery) = &evidence.recovery {
                obj.insert("recovery".to_string(), serde_json::json!(recovery));
            }
            if let Some(occluder) = &evidence.occluder {
                obj.insert(
                    "occluder".to_string(),
                    serde_json::to_value(occluder).unwrap_or_default(),
                );
            }
            obj.insert(
                "dispatched".to_string(),
                serde_json::json!(evidence.dispatched.unwrap_or(false)),
            );
            obj.insert(
                "cleanup".to_string(),
                serde_json::json!(evidence.cleanup.unwrap_or_default().as_str()),
            );
            obj.insert(
                "mutation_may_have_occurred".to_string(),
                serde_json::json!(evidence.mutation_may_have_occurred.unwrap_or(false)),
            );
            if let Some(prefix) = &evidence.accepted_prefix {
                obj.insert("accepted_prefix".to_string(), serde_json::json!(prefix));
            }
            if let Some(backend) = &evidence.backend {
                obj.insert("backend".to_string(), serde_json::json!(backend));
                // Legacy Windows-branch key; kept so existing callers that
                // read `native_backend` keep working.
                obj.insert("native_backend".to_string(), serde_json::json!(backend));
            }
            if let Some(refusal) = &evidence.preflight_refusal {
                obj.insert(
                    "preflight_refusal".to_string(),
                    serde_json::to_value(refusal).unwrap_or_default(),
                );
            }
        }
        self.evidence = Some(evidence);
        self
    }

    pub fn with_screenshot(mut self, screenshot: Screenshot) -> Self {
        self.screenshot_after = Some(screenshot);
        self
    }

    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Condition to wait for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitCondition {
    /// Wait for an element with the given role to appear in the UI tree.
    UiTreeContains { role: String, label: Option<String> },
    /// Wait for the window title to contain a pattern.
    WindowTitleContains { pattern: String },
    /// Wait for a process with the given name to be running.
    ProcessRunning { name: String },
    /// Wait for a process with the given name to exit.
    ProcessExited { name: String },
    /// Wait for the screenshot to differ from the baseline by less than a
    /// threshold.
    ScreenshotStable {
        max_pixel_diff: u32,
        timeout_ms: u64,
    },
    /// Wait for a file to appear.
    FileExists { path: String },
}

/// Cross-platform system resource snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemStatus {
    pub hostname: String,
    pub os_name: String,
    pub os_version: String,
    pub kernel_version: String,
    pub uptime_seconds: u64,
    pub cpu_usage_percent: f32,
    pub cpu_count: usize,
    pub memory_total_mb: u64,
    pub memory_used_mb: u64,
    pub memory_available_mb: u64,
    pub swap_total_mb: u64,
    pub swap_used_mb: u64,
    pub disks: Vec<DiskStatus>,
    pub networks: Vec<NetworkStatus>,
    /// Wall-clock snapshot timestamp. Skipped in serialization since Instant is
    /// not natively supported by serde.
    #[serde(skip, default = "instant_now")]
    pub timestamp: std::time::Instant,
}

/// Disk usage information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskStatus {
    pub name: String,
    pub mount_point: String,
    pub total_gb: f64,
    pub used_gb: f64,
    pub available_gb: f64,
}

/// Network interface statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub name: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

/// A single running process entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub memory_mb: u64,
    pub status: String,
    pub start_time: Option<String>,
}

/// A window discovered on the desktop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    /// Platform-specific window identifier.
    pub id: String,
    /// Human-readable window title.
    pub title: String,
    /// Application / process name that owns this window.
    pub app_name: Option<String>,
    /// Process ID of the owning process.
    pub pid: Option<u32>,
    /// Current position and size.
    pub bounds: Option<Rect>,
    /// Whether the window is minimized / iconic.
    pub minimized: bool,
    /// Whether the window is maximized / zoomed.
    pub maximized: bool,
    /// Whether this window is the currently focused window.
    pub focused: bool,
}

/// Which macOS privacy permission a failure is about.
///
/// Kept as a typed field on [`crate::ComputerError::PermissionMissing`] so a
/// caller can tell Accessibility from Screen Recording without parsing a
/// message, and so the guide can name the missing pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacosPermissionKind {
    /// Accessibility / assistive access (`AXIsProcessTrusted`).
    Accessibility,
    /// Screen Recording (`CGPreflightScreenCaptureAccess`).
    ScreenRecording,
    /// Posting synthetic input events (`CGPreflightPostEventAccess`).
    PostEvent,
    /// Listening to input events (`CGPreflightListenEventAccess`).
    ListenEvent,
}

impl MacosPermissionKind {
    /// Stable wire name, matching the `serde` representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accessibility => "accessibility",
            Self::ScreenRecording => "screen_recording",
            Self::PostEvent => "post_event",
            Self::ListenEvent => "listen_event",
        }
    }

    /// The System Settings pane that grants this permission.
    pub fn settings_pane(self) -> &'static str {
        match self {
            Self::Accessibility | Self::PostEvent => "Privacy & Security → Accessibility",
            Self::ScreenRecording => "Privacy & Security → Screen Recording",
            Self::ListenEvent => "Privacy & Security → Input Monitoring",
        }
    }

    /// The permission's human name.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Accessibility => "Accessibility",
            Self::ScreenRecording => "Screen Recording",
            Self::PostEvent => "Post Event",
            Self::ListenEvent => "Input Monitoring",
        }
    }
}

/// Which backend answered a preflight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightBackend {
    Native,
    Legacy,
    /// The adapter has no preflight-specific backend (default or synthetic).
    Default,
}

impl PreflightBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Legacy => "legacy",
            Self::Default => "default",
        }
    }
}

/// Outcome class of a preflight attempt, for timing telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightResult {
    Proceed,
    Refused,
    Error,
}

impl PreflightResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::Refused => "refused",
            Self::Error => "error",
        }
    }
}

/// Stable preflight refusal codes, kept typed so timing stays `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightCode {
    StaleObservation,
    FocusChanged,
    GeometryChanged,
    Occluded,
    TargetMissing,
    PermissionMissing,
    Minimized,
    WrongSession,
    SecureDesktop,
    UipiDenied,
    PermissionUnavailable,
    BackendUnavailable,
    TargetSensitive,
    InputNotReady,
    Error,
    Other,
}

impl PreflightCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StaleObservation => "stale_observation",
            Self::FocusChanged => "focus_changed",
            Self::GeometryChanged => "geometry_changed",
            Self::Occluded => "occluded",
            Self::TargetMissing => "target_missing",
            Self::PermissionMissing => "permission_missing",
            Self::Minimized => "minimized",
            Self::WrongSession => "wrong_session",
            Self::SecureDesktop => "secure_desktop",
            Self::UipiDenied => "uipi_denied",
            Self::PermissionUnavailable => "permission_unavailable",
            Self::BackendUnavailable => "backend_unavailable",
            Self::TargetSensitive => "target_sensitive",
            Self::InputNotReady => "input_not_ready",
            Self::Error => "preflight_error",
            Self::Other => "other",
        }
    }

    pub fn from_code(code: &str) -> Self {
        match code {
            "stale_observation" => Self::StaleObservation,
            "focus_changed" => Self::FocusChanged,
            "geometry_changed" => Self::GeometryChanged,
            "occluded" => Self::Occluded,
            "target_missing" => Self::TargetMissing,
            "permission_missing" => Self::PermissionMissing,
            "minimized" => Self::Minimized,
            "wrong_session" => Self::WrongSession,
            "secure_desktop" => Self::SecureDesktop,
            "uipi_denied" => Self::UipiDenied,
            "permission_unavailable" => Self::PermissionUnavailable,
            "backend_unavailable" => Self::BackendUnavailable,
            "target_sensitive" => Self::TargetSensitive,
            "input_not_ready" => Self::InputNotReady,
            "preflight_error" => Self::Error,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click() -> DesktopAction {
        DesktopAction::Click {
            target: ClickTarget::Coordinate(Point::new(1, 2)),
            button: MouseButton::Left,
        }
    }

    /// Input actions take the one display's lock; observation must not, or a
    /// batch of twenty window reads would run one at a time for no reason.
    #[test]
    fn input_needs_the_display_and_observation_does_not() {
        for action in [
            click(),
            DesktopAction::DoubleClick {
                target: ClickTarget::Coordinate(Point::new(1, 2)),
                button: MouseButton::Left,
            },
            DesktopAction::Type {
                text: "x".to_string(),
                target: None,
                replace: false,
                interval_ms: None,
            },
            DesktopAction::KeyPress {
                keys: vec!["cmd".to_string(), "s".to_string()],
            },
            DesktopAction::Drag {
                from: ClickTarget::Coordinate(Point::new(1, 2)),
                to: ClickTarget::Coordinate(Point::new(3, 4)),
                duration_ms: None,
                steps: None,
            },
            DesktopAction::Scroll {
                target: ClickTarget::Coordinate(Point::new(1, 2)),
                direction: ScrollDirection::Down,
                amount: 1,
            },
            // Window actions move the focus, so an unaimed keystroke after one
            // lands somewhere it was not meant to.
            DesktopAction::ActivateWindow {
                title_pattern: "Safari".to_string(),
            },
            DesktopAction::LaunchApp {
                name: "Safari".to_string(),
                args: vec![],
                wait_for_ready: false,
            },
            // Pointing actions look like observation and are not: they move
            // the one real pointer, so a coordinated click in another loop
            // lands wherever this one left the cursor. A hover also opens the
            // tooltip that changes the next frame.
            DesktopAction::Hover {
                target: ClickTarget::Coordinate(Point::new(1, 2)),
            },
            DesktopAction::PointerMove { to: Point::new(3, 4) },
            // Writing the clipboard is not observation either: it replaces
            // what the machine's copy-paste will deliver.
            DesktopAction::ClipboardSet { text: "x".to_string() },
        ] {
            assert!(action.needs_input_lock(), "{action:?} must take the display lock");
        }

        for action in [
            DesktopAction::Screenshot { region: None },
            DesktopAction::ReadUiTree { app: None },
            DesktopAction::ListWindows,
            DesktopAction::GetWindowGeometry {
                title_pattern: "Safari".to_string(),
            },
            DesktopAction::ListProcesses { filter: None, limit: None },
            DesktopAction::GetSystemStatus,
            DesktopAction::ClipboardGet,
            DesktopAction::Wait { milliseconds: 0 },
        ] {
            assert!(!action.needs_input_lock(), "{action:?} must not serialise the batch");
        }
    }

    #[test]
    fn drag_and_type_option_bounds_are_enforced() {
        let base_from = ClickTarget::Coordinate(Point::new(1, 2));
        let base_to = ClickTarget::Coordinate(Point::new(3, 4));
        let ok = DesktopAction::Drag {
            from: base_from.clone(),
            to: base_to.clone(),
            duration_ms: Some(500),
            steps: Some(10),
        };
        assert!(ok.option_error().is_none());
        let too_long = DesktopAction::Drag {
            from: base_from.clone(),
            to: base_to.clone(),
            duration_ms: Some(MAX_DRAG_DURATION_MS + 1),
            steps: Some(1),
        };
        assert!(too_long.option_error().is_some());
        let zero_steps = DesktopAction::Drag {
            from: base_from,
            to: base_to,
            duration_ms: None,
            steps: Some(0),
        };
        assert!(zero_steps.option_error().is_some());
        let fast = DesktopAction::Type {
            text: "x".into(),
            target: None,
            replace: true,
            interval_ms: Some(MAX_TYPE_INTERVAL_MS + 1),
        };
        assert!(fast.option_error().is_some());
    }

    #[test]
    fn semantic_scroll_parses_all_direction_spellings() {
        for (name, value, expected) in [
            ("scroll_up", None, ScrollDirection::Up),
            ("scroll-down", None, ScrollDirection::Down),
            ("scroll_left", None, ScrollDirection::Left),
            ("scroll_right", None, ScrollDirection::Right),
            ("scroll", Some("up".to_string()), ScrollDirection::Up),
            ("scroll", Some("DOWN".to_string()), ScrollDirection::Down),
            ("scroll", Some("left".to_string()), ScrollDirection::Left),
            ("scroll", Some("right".to_string()), ScrollDirection::Right),
        ] {
            assert_eq!(
                AxAction::from_name(name, value),
                Some(AxAction::Scroll { direction: expected }),
                "{name}"
            );
        }
        assert_eq!(AxAction::from_name("scroll", None), None);
        assert_eq!(AxAction::from_name("scroll", Some("sideways".to_string())), None);
        assert_eq!(AxAction::Scroll { direction: ScrollDirection::Up }.as_str(), "scroll_up");
    }

    #[test]
    fn a_missing_permission_is_not_a_timeout() {
        let data = serde_json::json!({ "needs_permission": true });
        let err = accessibility_read_error(Some(&data), "timed out", true);
        assert!(matches!(err, crate::ComputerError::AccessibilityDenied), "{err:?}");
    }

    #[test]
    fn a_read_that_ran_out_of_time_is_a_timeout() {
        let err = accessibility_read_error(None, "osascript timed out after 15 seconds", false);
        assert!(matches!(err, crate::ComputerError::Timeout), "{err:?}");
        // Many producers only put the fact in the flag.
        let err = accessibility_read_error(None, "", true);
        assert!(matches!(err, crate::ComputerError::Timeout), "{err:?}");
    }

    #[test]
    fn any_other_read_failure_keeps_its_message() {
        let err = accessibility_read_error(None, "PowerShell spawn error: not found", false);
        match err {
            crate::ComputerError::ToolFailed(message) => {
                assert!(message.contains("PowerShell spawn error"), "{message}");
            }
            other => panic!("expected ToolFailed, got {other:?}"),
        }
    }
}
