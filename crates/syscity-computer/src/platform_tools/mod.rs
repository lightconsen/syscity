//! Platform tool implementations shared across native backends.

use std::path::PathBuf;

pub mod android;
pub mod ask_user;
pub mod attachments;
pub mod capabilities;
pub mod file_lock;
pub mod ios;
pub mod media_provider;
pub mod mobile_config;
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

/// Tool context needed by platform operations.
#[derive(Clone)]
pub struct ToolContext {
    workspace_root: PathBuf,
    /// Calling user id (identity).
    pub user_id: String,
    /// Conversation id the tool call belongs to.
    pub conversation_id: String,
    /// Interactive question queue, when a human is reachable.
    pub ask_queue: Option<std::sync::Arc<super::platform_tools::ask_user::AskQueue>>,
    mobile: Option<super::platform_tools::mobile_config::MobileControlConfig>,
    /// Execution controller for steering notices, if any.
    pub steers: Option<std::sync::Arc<crate::control::ExecutionController>>,
    /// Whether this call is inside a delegated sub-agent.
    pub delegated: bool,
    media_provider:
        Option<std::sync::Arc<dyn super::platform_tools::media_provider::MediaProvider>>,
    attachments: Option<std::sync::Arc<dyn super::platform_tools::attachments::AttachmentStore>>,
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("workspace_root", &self.workspace_root)
            .field("user_id", &self.user_id)
            .field("conversation_id", &self.conversation_id)
            .field("has_ask_queue", &self.ask_queue.is_some())
            .field("delegated", &self.delegated)
            .finish()
    }
}

impl Default for ToolContext {
    fn default() -> Self {
        Self::new("", "")
    }
}

impl ToolContext {
    /// Create a context for `user_id` in `conversation_id`.
    pub fn new(user_id: impl Into<String>, conversation_id: impl Into<String>) -> Self {
        Self {
            workspace_root: crate::paths::workspace_data_dir(),
            user_id: user_id.into(),
            conversation_id: conversation_id.into(),
            ask_queue: None,
            mobile: None,
            steers: None,
            delegated: false,
            media_provider: None,
            attachments: None,
        }
    }

    /// Workspace boundary for temporary files.
    pub fn workspace_root(&self) -> PathBuf {
        self.workspace_root.clone()
    }

    /// Override the workspace root.
    pub fn with_workspace_root(mut self, path: impl Into<PathBuf>) -> Self {
        self.workspace_root = path.into();
        self
    }

    /// Attach the interactive ask queue.
    pub fn with_ask_queue(
        mut self,
        queue: std::sync::Arc<super::platform_tools::ask_user::AskQueue>,
    ) -> Self {
        self.ask_queue = Some(queue);
        self
    }

    /// Attach mobile-control approval posture.
    pub fn with_mobile_control(
        mut self,
        config: super::platform_tools::mobile_config::MobileControlConfig,
    ) -> Self {
        self.mobile = Some(config);
        self
    }

    /// Current mobile-control posture (default when unspecified).
    pub fn mobile_control(&self) -> super::platform_tools::mobile_config::MobileControlConfig {
        self.mobile.clone().unwrap_or_default()
    }

    /// Mark this context as delegated (no interactive human).
    pub fn with_delegation(mut self, delegated: bool) -> Self {
        self.delegated = delegated;
        self
    }

    /// Attach the turn's steering controller.
    pub fn with_steers(
        mut self,
        steers: Option<std::sync::Arc<crate::control::ExecutionController>>,
    ) -> Self {
        self.steers = steers;
        self
    }

    /// Attach the vision/media provider.
    pub fn with_media_provider(
        mut self,
        provider: std::sync::Arc<dyn super::platform_tools::media_provider::MediaProvider>,
    ) -> Self {
        self.media_provider = Some(provider);
        self
    }

    /// Configured media provider, if any.
    pub fn media_provider(
        &self,
    ) -> Option<&std::sync::Arc<dyn super::platform_tools::media_provider::MediaProvider>> {
        self.media_provider.as_ref()
    }

    /// Attach an attachment store.
    pub fn with_attachment_store(
        mut self,
        store: std::sync::Arc<dyn super::platform_tools::attachments::AttachmentStore>,
    ) -> Self {
        self.attachments = Some(store);
        self
    }

    /// Store an image attachment, when a store is configured.
    pub async fn store_attachment(
        &self,
        bytes: Vec<u8>,
        mime: &str,
    ) -> Result<super::platform_tools::attachments::AttachmentRef, String> {
        match self.attachments.as_ref() {
            Some(store) => store.store_image(bytes, mime).await,
            None => Err("no attachment store configured".to_string()),
        }
    }

    /// Add a notice through the steering controller, if attached.
    pub fn note(&self, text: impl Into<String>) {
        if let Some(controller) = self.steers.as_ref() {
            controller.note(text);
        }
    }

    /// Drain notices collected by the steering controller.
    pub fn drain_notices(&self) -> Vec<String> {
        match self.steers.as_ref() {
            Some(controller) => controller.drain_notices(),
            None => Vec::new(),
        }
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
    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities::default()
    }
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
