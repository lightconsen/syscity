//! Platform tool implementations shared across native backends.

use std::path::PathBuf;

pub mod capabilities;
pub mod file_lock;
pub mod ios;
pub mod sdk;
pub mod target_lock;

pub use crate::atspi;

pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod wayland;
pub mod windows;
pub mod x11;

pub use sdk::{RiskLevel, ToolCapabilities};

/// Minimal tool context needed by platform operations.
#[derive(Debug, Clone)]
pub struct ToolContext {
    workspace_root: PathBuf,
}

impl Default for ToolContext {
    fn default() -> Self {
        Self {
            workspace_root: crate::paths::workspace_data_dir(),
        }
    }
}

impl ToolContext {
    /// Workspace boundary for temporary files.
    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.clone()
    }

    /// Override the workspace root.
    pub fn with_workspace_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace_root = path.into();
        self
    }
}

/// Result of one platform tool invocation.
#[derive(Debug, Clone)]
pub struct ToolExecutionResult {
    /// Whether the tool succeeded.
    pub success: bool,
    /// Human-readable output.
    pub output: String,
    /// Failure reason.
    pub error: Option<String>,
    /// Structured payload.
    pub data: Option<serde_json::Value>,
}

impl ToolExecutionResult {
    /// Successful result.
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            data: None,
        }
    }

    /// Error result.
    pub fn error(error: impl Into<String>) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(error.into()),
            data: None,
        }
    }

    /// Attach structured data.
    pub fn with_data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Build a JSON parameter schema.
pub fn create_schema(
    description: impl Into<String>,
    properties: serde_json::Value,
    required: Vec<impl Into<String>>,
) -> serde_json::Value {
    let required: Vec<String> = required.into_iter().map(Into::into).collect();
    serde_json::json!({
        "type": "object",
        "description": description.into(),
        "properties": properties,
        "required": required,
    })
}

/// Native platform tool implementation contract.
#[async_trait::async_trait]
pub trait Tool: Send + Sync + 'static {
    /// Stable tool name.
    fn name(&self) -> &str;
    /// Human-readable description.
    fn description(&self) -> &str;
    /// JSON schema for tool arguments.
    fn parameters_schema(&self) -> serde_json::Value;
    /// Execute one call.
    async fn execute(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> crate::Result<ToolExecutionResult>;
    /// Capability metadata.
    fn capabilities(&self) -> ToolCapabilities;
    /// Whether available in this context.
    fn is_available(&self, _context: &ToolContext) -> bool {
        true
    }
    /// Whether output should skip content filtering.
    fn skip_content_filter(&self) -> bool {
        false
    }
}

/// Compose a contextual error message preserving the underlying cause.
pub fn context_error(
    context: impl std::fmt::Display,
    cause: impl std::fmt::Display,
) -> crate::ComputerError {
    crate::ComputerError::Other(format!("{context}: {cause}"))
}
