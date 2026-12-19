//! macOS capability set — GUI automation and desktop control tools.

pub use accessibility::AccessibilityTool;
pub use applescript::AppleScriptTool;
pub use desktop_control::DesktopControlTool;
pub use notification::NotificationTool;
pub use screenshot::ScreenshotTool;
pub use syscity_computer::platform_tools::macos::{
    accessibility, applescript, desktop_control, notification, screenshot,
};

pub use syscity_computer::platform_macos::{hit_test, permissions};

use super::{OsControlScope, PlatformConstraints, PlatformToolSet};
use crate::tools::Tool;

/// macOS platform tool set — provides GUI automation, accessibility
/// querying, screenshots, and AppleScript execution for macOS environments.
pub struct MacosToolset;

impl MacosToolset {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MacosToolset {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformToolSet for MacosToolset {
    fn id(&self) -> &str {
        "macos"
    }

    fn name(&self) -> &str {
        "macOS Control"
    }

    fn description(&self) -> &str {
        "macOS desktop automation: accessibility UI tree queries, screenshots, AppleScript \
         execution, and hybrid desktop control (inspect, click, type, keyboard shortcuts)."
    }

    fn constraints(&self) -> &PlatformConstraints {
        static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> = std::sync::OnceLock::new();
        CONSTRAINTS.get_or_init(|| PlatformConstraints {
            target_os: vec!["macos".to_string()],
            requires_gui: true,
            requires_services: Vec::new(),
        })
    }

    fn scope(&self) -> OsControlScope {
        OsControlScope::UserSpace
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        vec![
            Box::new(AccessibilityTool::new()),
            Box::new(ScreenshotTool::new()),
            Box::new(AppleScriptTool::new()),
            Box::new(DesktopControlTool::new()),
            Box::new(NotificationTool::new()),
        ]
    }

    fn is_available(&self) -> bool {
        let base_ok = self.constraints().check();
        if !base_ok {
            return false;
        }

        // The accessibility grant does not decide availability — screenshot and
        // AppleScript work without it, and this method answers `true` either
        // way. All the probe buys is a warning and the one-time TCC dialog, and
        // it shells out to `osascript`, which takes seconds while TCC is
        // answering. This is on the system-prompt build path, so probing
        // synchronously blocked a runtime worker for that long *per fresh
        // conversation*. Run it once, off the caller's thread, and answer now.
        //
        // Not under `cfg(test)`: a test run must not shell out to the system
        // that way (it can raise a permission dialog on a developer's machine).
        #[cfg(not(test))]
        {
            static PROBE: std::sync::Once = std::sync::Once::new();
            PROBE.call_once(|| {
                std::thread::spawn(|| {
                    if !permissions::has_accessibility_permission() {
                        tracing::warn!(
                            "macOS Accessibility permission not granted. Desktop control tools \
                             (accessibility, click, type) will not work."
                        );
                        tracing::warn!("{}", permissions::accessibility_permission_guide());
                        // The dialog stays visible after `osascript` returns.
                        permissions::trigger_accessibility_prompt();
                    }
                });
            });
        }

        true
    }
}

#[cfg(test)]
mod screenshot_registry_tests {
    use super::screenshot::ScreenshotTool;
    use crate::tools::{ToolContext, ToolRegistry};
    use std::sync::Arc;

    #[tokio::test]
    async fn test_screenshot_timing_via_registry() {
        let ctx = ToolContext::default();
        let mut registry = ToolRegistry::new();

        // Register the screenshot tool into the registry
        registry.register(Box::new(ScreenshotTool::new()));

        let _t = std::time::Instant::now();
        let result = registry
            .execute("macos_screenshot", serde_json::json!({}), &ctx)
            .await;
        let elapsed = _t.elapsed();
        eprintln!(
            "[TIMING_TEST] Registry::execute(macos_screenshot) (no filter) took {:?}",
            elapsed
        );
        assert!(result.is_some(), "tool should be found");
        let inner = result.unwrap();
        assert!(inner.is_ok(), "screenshot should succeed: {:?}", inner.err());
    }

    #[tokio::test]
    async fn test_screenshot_timing_with_filter() {
        let ctx = ToolContext::default();
        use crate::security::content_filter::ContentFilter;
        let filter = Arc::new(ContentFilter::default());
        let mut registry = ToolRegistry::new().with_content_filter(filter);

        registry.register(Box::new(ScreenshotTool::new()));

        let _t = std::time::Instant::now();
        let result = registry
            .execute("macos_screenshot", serde_json::json!({}), &ctx)
            .await;
        let elapsed = _t.elapsed();
        eprintln!(
            "[TIMING_TEST] Registry::execute(macos_screenshot) (with content_filter) took {:?}",
            elapsed
        );
        assert!(result.is_some(), "tool should be found");
        let inner = result.unwrap();
        assert!(inner.is_ok(), "screenshot should succeed: {:?}", inner.err());
    }
}
