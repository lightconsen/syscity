//! Computer adapter — cross-platform unified desktop interface.
//!
//! This layer sits **above** `CapabilitySet` + `ToolRegistry` and provides
//! a platform-agnostic API for screenshots, UI-tree reading, and desktop
//! actions.  The LLM still interacts with individual `Tool`s via
//! `ToolRegistry`; `ComputerAdapter` is consumed by the higher-level
//! `GoalPlanner` and `ComputerUseLoop`.
//!
//! Architecture:
//! ```text
//! Agent / Planner
//!       |
//! ComputerAdapter  ←── 统一接口（你在这里）
//!       |
//! ToolRegistry ──→ CapabilitySet ──→ xdotool / SendKeys / AXUIElement
//! ```
// INVARIANTS-NONE: device-automation drivers; every action is request-scoped and leaves no local persistent state.

use std::sync::Arc;

use crate::tools::ToolRegistry;

pub mod driver;
pub mod failure;
pub mod handoff;
pub mod headless;
pub mod image_budget;
pub mod page;
pub mod perception;
pub mod recording;
pub mod reflection;
/// Clients for a desktop that lives on another machine — the benchmark
/// harnesses (OSWorld, Cua Bench) own the VM and this side drives it.
pub mod remote;
pub mod remote_control;
pub mod replay_preflight;
pub mod rollback;
pub mod run_budget;
pub mod run_executor;
pub mod run_registry;
pub mod run_store;
pub mod session;
pub mod system;
pub mod use_loop;
// The vision module itself is always compiled: its heavy ONNX/OCR
// submodules are feature-gated internally, while `screen_state` (used by
// `use_loop` and the computer/screen_state tools) is pure data structures.
pub mod vision;

// Platform adapters
#[cfg(target_os = "linux")]
pub mod platform_linux;
#[cfg(target_os = "macos")]
pub mod platform_macos;
#[cfg(target_os = "windows")]
pub mod platform_windows;

pub mod platform;

pub use headless::{HeadlessComputerAdapter, VirtualDisplay};
pub use page::{PageAction, PageActor, PageTarget};
pub use perception::{PerceptionConfig, PerceptionHub};
pub use remote_control::{RemoteControlAdapter, RemoteControlConfig, RemoteProtocol};
pub use rollback::{RollbackManager, Snapshot};
pub use use_loop::{ComputerUseLoop, LoopConfig, LoopDecision, LoopResult, LoopState, StepRecord};

pub use syscity_computer::*;

/// Create the appropriate adapter for the current platform.
///
/// - macOS → `MacosComputerAdapter`
/// - Windows → `WindowsComputerAdapter`
/// - Linux + X11 → `X11ComputerAdapter`
/// - Linux + Wayland → `WaylandComputerAdapter`
/// - Linux headless → `HeadlessComputerAdapter` (starts Xvfb when available)
#[allow(unreachable_code, unused_variables)] // mobile targets take none of the platform arms
pub async fn create_adapter(registry: Arc<ToolRegistry>) -> Result<Box<dyn ComputerAdapter>> {
    #[cfg(target_os = "macos")]
    {
        return platform_macos::create(registry).await;
    }

    #[cfg(target_os = "windows")]
    {
        return platform_windows::create(registry).await;
    }

    #[cfg(target_os = "linux")]
    {
        return platform_linux::create(registry).await;
    }

    Err(ComputerError::UnsupportedPlatform(std::env::consts::OS.to_string()))
}

/// Detect whether a display server is available at runtime.
pub fn has_display_server() -> bool {
    has_x11() || has_wayland() || cfg!(target_os = "macos") || cfg!(target_os = "windows")
}

/// Detect X11.
pub fn has_x11() -> bool {
    std::env::var("DISPLAY").is_ok() && std::env::var("WAYLAND_DISPLAY").is_err()
}

/// Detect Wayland.
pub fn has_wayland() -> bool {
    std::env::var("WAYLAND_DISPLAY").is_ok()
}

/// Canonical name for a key, so callers can say "enter" and each backend gets
/// the spelling it understands.
///
/// The session picks activation keys by element role and hands over lowercase
/// tokens; xdotool, ydotool and SendKeys each spell those differently, and a
/// mistranslation is not a no-op — the literal word ends up typed into the
/// focused field.
pub fn canonical_key(key: &str) -> &str {
    match key.trim().to_ascii_lowercase().as_str() {
        "return" | "enter" => "enter",
        "space" | "spacebar" => "space",
        "tab" => "tab",
        "esc" | "escape" => "escape",
        "backspace" | "delete" => "backspace",
        _ => key,
    }
}

/// Spelling an X11/Wayland key injector (xdotool, ydotool) accepts.
pub fn evdev_key_name(key: &str) -> String {
    match canonical_key(key) {
        "enter" => "Return".to_string(),
        "space" => "space".to_string(),
        "tab" => "Tab".to_string(),
        "escape" => "Escape".to_string(),
        "backspace" => "BackSpace".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ui_element_find_by_role() {
        let tree = UiElement {
            id: "root".to_string(),
            role: "window".to_string(),
            label: Some("Main".to_string()),
            value: None,
            bounds: Some(Rect::new(0, 0, 100, 100)),
            enabled: crate::computer::Tri::Known(true),
            focused: crate::computer::Tri::Unknown,
            actions: None,
            children: vec![UiElement {
                id: "btn".to_string(),
                role: "button".to_string(),
                label: Some("OK".to_string()),
                value: None,
                bounds: Some(Rect::new(10, 10, 50, 20)),
                enabled: crate::computer::Tri::Known(true),
                focused: crate::computer::Tri::Unknown,
                actions: None,
                children: vec![],
                children_count: None,
                truncated: false,
            }],
            children_count: None,
            truncated: false,
        };

        let btn = tree.find_by_role("button");
        assert!(btn.is_some());
        assert_eq!(btn.unwrap().label, Some("OK".to_string()));
    }

    #[test]
    fn test_ui_element_center() {
        let el = UiElement {
            id: "test".to_string(),
            role: "button".to_string(),
            label: None,
            value: None,
            bounds: Some(Rect::new(10, 20, 100, 50)),
            enabled: crate::computer::Tri::Known(true),
            focused: crate::computer::Tri::Unknown,
            actions: None,
            children: vec![],
            children_count: None,
            truncated: false,
        };
        assert_eq!(el.center(), Some(Point::new(60, 45)));
    }

    fn node(children: Vec<UiElement>, children_count: Option<u32>, truncated: bool) -> UiElement {
        UiElement {
            id: String::new(),
            role: "window".to_string(),
            label: None,
            value: None,
            bounds: None,
            enabled: crate::computer::Tri::Unknown,
            focused: crate::computer::Tri::Unknown,
            actions: None,
            children,
            children_count,
            truncated,
        }
    }

    /// A node that reports more children than it carries was cut. The count
    /// is the evidence; without a count there is nothing to contradict.
    #[test]
    fn a_short_child_list_against_a_larger_count_is_incomplete() {
        let cut = node(vec![node(vec![], None, false)], Some(3), false);
        assert!(cut.children_incomplete());
        assert!(!cut.subtree_is_complete());

        let whole = node(vec![node(vec![], None, false)], Some(1), false);
        assert!(!whole.children_incomplete());
        assert!(whole.subtree_is_complete());

        // A platform that does not report counts says nothing about
        // completeness, and nothing is all we can honestly claim.
        let unknown = node(vec![], None, false);
        assert!(unknown.subtree_is_complete());
    }

    /// A cut below the root makes the whole tree incomplete, even though the
    /// root's own child list is exactly what the platform said it would be.
    #[test]
    fn incompleteness_propagates_from_a_deep_node() {
        let root = node(vec![node(vec![node(vec![], None, true)], Some(1), false)], Some(1), false);
        assert!(!root.children_incomplete());
        assert!(!root.subtree_is_complete());
        assert!(!UiElement::tree_is_complete(&[root]));
    }

    /// The flag and the count are independent answers, and either one is
    /// enough to say the read stopped short.
    #[test]
    fn a_truncation_flag_alone_is_incomplete() {
        let flagged = node(vec![], None, true);
        assert!(flagged.children_incomplete());
        assert!(!UiElement::tree_is_complete(&[flagged]));
    }

    #[test]
    fn test_action_result_helpers() {
        let r = ActionResult::success("done").with_data(serde_json::json!({"x": 1}));
        assert!(r.success);
        assert_eq!(r.message, "done");
        assert!(r.data.is_some());
    }

    #[test]
    fn named_keys_have_one_canonical_spelling() {
        assert_eq!(canonical_key("Return"), "enter");
        assert_eq!(canonical_key("SPACE"), "space");
        assert_eq!(canonical_key("Esc"), "escape");
        assert_eq!(canonical_key("Backspace"), "backspace");
        // Anything else passes through: a printable character is a character.
        assert_eq!(canonical_key("a"), "a");
        assert_eq!(canonical_key("cmd"), "cmd");
    }

    #[test]
    fn x11_and_wayland_get_the_spelling_their_injector_understands() {
        assert_eq!(evdev_key_name("enter"), "Return");
        assert_eq!(evdev_key_name("space"), "space");
        assert_eq!(evdev_key_name("tab"), "Tab");
        assert_eq!(evdev_key_name("escape"), "Escape");
        assert_eq!(evdev_key_name("Backspace"), "BackSpace");
        assert_eq!(evdev_key_name("a"), "a");
    }

    #[test]
    fn test_click_target_serde() {
        let target = ClickTarget::Coordinate(Point::new(100, 200));
        let json = serde_json::to_string(&target).unwrap();
        assert!(json.contains("coordinate"));
    }
}
