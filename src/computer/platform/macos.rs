//! macOS capability set (tool implementations live in syscity-computer).

pub use syscity_computer::platform_macos::{hit_test, permissions};
pub use syscity_computer::platform_sets::MacosToolset;
pub use syscity_computer::platform_tools::macos::{
    accessibility, accessibility::AccessibilityTool, applescript, applescript::AppleScriptTool,
    desktop_control, desktop_control::DesktopControlTool, notification,
    notification::NotificationTool, screenshot, screenshot::ScreenshotTool,
};

#[cfg(test)]
mod screenshot_registry_tests {
    use super::screenshot::ScreenshotTool;
    use crate::tools::{ToolContext, ToolRegistry};
    use std::sync::Arc;

    #[tokio::test]
    async fn test_screenshot_timing_via_registry() {
        let ctx = ToolContext::default();
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(ScreenshotTool::new()));
        let result = registry
            .execute("macos_screenshot", serde_json::json!({}), &ctx)
            .await;
        assert!(result.is_some(), "tool should be found");
        assert!(result.unwrap().is_ok(), "screenshot should succeed");
    }

    #[tokio::test]
    async fn test_screenshot_timing_with_filter() {
        let ctx = ToolContext::default();
        use crate::security::content_filter::ContentFilter;
        let mut registry =
            ToolRegistry::new().with_content_filter(Arc::new(ContentFilter::default()));
        registry.register(Box::new(ScreenshotTool::new()));
        let result = registry
            .execute("macos_screenshot", serde_json::json!({}), &ctx)
            .await;
        assert!(result.is_some(), "tool should be found");
        assert!(result.unwrap().is_ok(), "screenshot should succeed");
    }
}
