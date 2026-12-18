//! Host-platform tool backend seam.
//!
//! Platform adapters issue named tool invocations (screenshots, accessibility,
//! desktop control, AppleScript/PowerShell). The embedding application supplies
//! that execution through [`PlatformBackend`], so the driver crate does not
//! depend on the agent tool registry.

use serde_json::Value;

/// Neutral result of one platform tool invocation.
#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    /// Whether the tool reported success.
    pub success: bool,
    /// Human-readable output.
    pub output: String,
    /// Failure message, when the tool reported one.
    pub error: Option<String>,
    /// Structured payload (screenshots, accessibility data, script envelope).
    pub data: Option<Value>,
}

impl ToolResult {
    /// A successful result with the given output and no data.
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            data: None,
        }
    }

    /// A failed result carrying `error`.
    pub fn error(error: impl Into<String>) -> Self {
        let error = error.into();
        Self {
            success: false,
            output: String::new(),
            error: Some(error),
            data: None,
        }
    }

    /// Attach structured data to this result.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Run a named platform tool with JSON arguments.
///
/// `None` means no tool with that name is registered — the same distinction
/// the embedding tool registry makes between an unknown tool and a tool that
/// ran and failed. `Some(Err(message))` is a tool that ran or was refused and
/// reported a failure.
#[async_trait::async_trait]
pub trait PlatformBackend: Send + Sync {
    /// Execute `tool` with `args`.
    async fn execute(&self, tool: &str, args: Value) -> Option<Result<ToolResult, String>>;
}
