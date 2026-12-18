//! `ToolRegistry`-backed implementation of the driver crate's platform seam.

use std::sync::Arc;

use serde_json::Value;
use syscity_computer::backend::{PlatformBackend, ToolResult};

use crate::tools::{ToolContext, ToolRegistry};

/// Executes platform tool names (macOS/Windows/Linux desktop tools) through
/// the agent's [`ToolRegistry`], preserving its policy and approval checks.
pub struct RegistryPlatformBackend {
    registry: Arc<ToolRegistry>,
}

impl RegistryPlatformBackend {
    /// Wrap `registry` as a [`PlatformBackend`].
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait::async_trait]
impl PlatformBackend for RegistryPlatformBackend {
    async fn execute(&self, tool: &str, args: Value) -> Option<Result<ToolResult, String>> {
        self.registry
            .execute(tool, args, &ToolContext::default())
            .await
            .map(|result| {
                result
                    .map(|r| ToolResult {
                        success: r.success,
                        output: r.output,
                        error: r.error,
                        data: r.data,
                    })
                    .map_err(|e| e.to_string())
            })
    }
}
