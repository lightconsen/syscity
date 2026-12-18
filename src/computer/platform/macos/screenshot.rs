pub use syscity_computer::platform_tools::macos::screenshot::*;

#[cfg(test)]
mod registry_tests {
    use super::*;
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
