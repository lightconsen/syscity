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

/// Production Assessor model backed by the shared model router.
pub mod assessor_model;
pub mod driver;
/// Clients for a desktop that lives on another machine — the benchmark
/// harnesses (OSWorld, Cua Bench) own the VM and this side drives it.
pub mod run_executor;
// The vision module itself is always compiled: its heavy ONNX/OCR
// submodules are feature-gated internally, while `screen_state` (used by
// `use_loop` and the computer/screen_state tools) is pure data structures.
pub mod vision;

pub(crate) mod platform_tool_bridge;

pub mod platform;

pub use syscity_computer::*;

/// Options controlling how the platform adapter is created.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterOptions {
    /// Whether starting a private headless display (Xvfb on Linux) is
    /// explicitly permitted when no physical display server is present.
    ///
    /// Off by default: an implicit Xvfb would turn a server with no desktop
    /// into an isolated target the operator never asked for.
    pub allow_headless: bool,
    /// Display/size/depth passed to the private Xvfb target when it starts.
    pub headless: syscity_computer::headless::HeadlessOptions,
}

impl AdapterOptions {
    /// Derive creation options from `[computer]` configuration.
    pub fn from_computer_config(config: &crate::config::ComputerConfig) -> Self {
        let headless = &config.headless;
        Self {
            allow_headless: headless.enabled,
            headless: syscity_computer::headless::HeadlessOptions {
                display: syscity_computer::headless::parse_display_number(&headless.display),
                width: headless.width,
                height: headless.height,
                depth: headless.depth,
            },
        }
    }
}

/// Whether adapter creation may proceed given display-server availability.
///
/// A present display server always proceeds; otherwise a private headless
/// display starts only when explicitly enabled (`--headless` or
/// `[computer.headless] enabled = true`).
pub fn permits_headless_start(has_display: bool, allow_headless: bool) -> bool {
    has_display || allow_headless
}

/// Create the appropriate adapter for the current platform with default
/// options (no implicit headless display).
pub async fn create_adapter(registry: Arc<ToolRegistry>) -> Result<Box<dyn ComputerAdapter>> {
    create_adapter_with_options(registry, AdapterOptions::default()).await
}

/// Create the appropriate adapter for the current platform.
///
/// - macOS → `MacosComputerAdapter`
/// - Windows → `WindowsComputerAdapter`
/// - Linux + X11 → `X11ComputerAdapter`
/// - Linux + Wayland → `WaylandComputerAdapter`
/// - Linux with no display server → refusal unless `options.allow_headless`
///   is set, in which case `HeadlessComputerAdapter` starts Xvfb
#[allow(unreachable_code, unused_variables)] // mobile targets take none of the platform arms
pub async fn create_adapter_with_options(
    _registry: Arc<ToolRegistry>,
    options: AdapterOptions,
) -> Result<Box<dyn ComputerAdapter>> {
    let backend: Arc<dyn syscity_computer::backend::PlatformBackend> = Arc::new(
        syscity_computer::backend::NativePlatformBackend::new(crate::dirs::workspace_data_dir()),
    );
    #[cfg(target_os = "macos")]
    {
        let adapter = platform_macos::create(backend).await?;
        return Ok(syscity_computer::sidecar::SidecarComputerAdapter::wrap_from_env(adapter));
    }

    #[cfg(target_os = "windows")]
    {
        let adapter = platform_windows::create(backend).await?;
        return Ok(syscity_computer::sidecar::SidecarComputerAdapter::wrap_from_env(adapter));
    }

    #[cfg(target_os = "linux")]
    {
        let has_display = syscity_computer::has_display_server();
        if !permits_headless_start(has_display, options.allow_headless) {
            return Err(ComputerError::UnsupportedPlatform(
                "no display server (DISPLAY or WAYLAND_DISPLAY) is available; desktop \
                 automation requires a display, or explicit headless mode (--headless or \
                 [computer.headless] enabled = true)"
                    .to_string(),
            ));
        }
        let adapter = platform_linux::create_with_options(backend, options.headless).await?;
        return Ok(syscity_computer::sidecar::SidecarComputerAdapter::wrap_from_env(adapter));
    }

    Err(ComputerError::UnsupportedPlatform(std::env::consts::OS.to_string()))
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
                protected: false,
            }],
            children_count: None,
            truncated: false,
            protected: false,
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
            protected: false,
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
            protected: false,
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

    #[test]
    fn headless_start_requires_a_display_or_explicit_opt_in() {
        assert!(permits_headless_start(true, false));
        assert!(permits_headless_start(true, true));
        assert!(!permits_headless_start(false, false));
        assert!(permits_headless_start(false, true));
    }

    #[test]
    fn adapter_options_follow_the_headless_config_flag() {
        let mut computer = crate::config::ComputerConfig::default();
        assert!(!AdapterOptions::from_computer_config(&computer).allow_headless);
        computer.headless.enabled = true;
        let options = AdapterOptions::from_computer_config(&computer);
        assert!(options.allow_headless);
    }

    #[test]
    fn adapter_options_carry_headless_display_size_and_depth() {
        let mut computer = crate::config::ComputerConfig::default();
        computer.headless.enabled = true;
        computer.headless.display = ":42".to_string();
        computer.headless.width = 1280;
        computer.headless.height = 720;
        computer.headless.depth = 32;
        let options = AdapterOptions::from_computer_config(&computer);
        assert_eq!(options.headless.display, Some(42));
        assert_eq!(options.headless.width, 1280);
        assert_eq!(options.headless.height, 720);
        assert_eq!(options.headless.depth, 32);
    }
}
