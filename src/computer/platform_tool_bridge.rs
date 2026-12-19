//! Bridges driver-crate platform tools onto syscity's `Tool` trait.
//!
//! Platform implementations live in `syscity-computer::platform_tools`; this
//! thin adapter maps their context/result/capability types onto the root
//! registry's types so the existing `PlatformToolSet` exposure keeps working.

use std::time::Duration;

use syscity_computer::platform_tools::{
    attachments::{AttachmentRef, AttachmentStore},
    media_provider::MediaProvider,
    sdk as crate_sdk, Tool as CrateTool, ToolContext as CrateToolContext,
    ToolExecutionResult as CrateToolExecutionResult,
};

fn convert_capabilities(caps: crate_sdk::ToolCapabilities) -> crate::tools::sdk::ToolCapabilities {
    let risk_level = match caps.risk_level {
        crate_sdk::RiskLevel::Low => crate::tools::approval::RiskLevel::Low,
        crate_sdk::RiskLevel::Medium => crate::tools::approval::RiskLevel::Medium,
        crate_sdk::RiskLevel::High => crate::tools::approval::RiskLevel::High,
        crate_sdk::RiskLevel::Critical => crate::tools::approval::RiskLevel::Critical,
    };
    crate::tools::sdk::ToolCapabilities {
        requires_approval: caps.requires_approval,
        sandboxed: caps.sandboxed,
        streaming: caps.streaming,
        risk_level,
        categories: caps.categories,
        idempotent: caps.idempotent,
        compensation: caps.compensation,
        read_only: caps.read_only,
        deduplicate_identical_calls: caps.deduplicate_identical_calls,
        may_run_concurrently: caps.may_run_concurrently,
    }
}

#[derive(Debug)]
struct RootAttachmentStore;

#[async_trait::async_trait]
impl AttachmentStore for RootAttachmentStore {
    async fn store_image(&self, bytes: Vec<u8>, mime: &str) -> Result<AttachmentRef, String> {
        crate::attachments::store_bytes_async(bytes, mime)
            .await
            .map_err(|e| e.to_string())
    }
}

struct RootMediaProvider(std::sync::Arc<dyn crate::providers::Provider>);

impl std::fmt::Debug for RootMediaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RootMediaProvider")
            .field(&self.0.name())
            .finish()
    }
}

#[async_trait::async_trait]
impl MediaProvider for RootMediaProvider {
    async fn complete_vision(
        &self,
        system_prompt: &str,
        prompt: &str,
        image_base64: &str,
        mime: &str,
        max_tokens: u32,
        temperature: f32,
    ) -> Result<String, String> {
        use crate::providers::{CompletionRequest, Message};
        let request = CompletionRequest {
            messages: vec![
                Message::system(system_prompt),
                Message::user(prompt).with_image(image_base64.to_string(), mime),
            ],
            temperature: Some(temperature),
            max_tokens: Some(max_tokens),
            stream: false,
            requires_vision: true,
            ..Default::default()
        };
        self.0
            .complete(request)
            .await
            .map(|response| response.message.content)
            .map_err(|e| e.to_string())
    }
}

struct RootProcessBackend;

#[async_trait::async_trait]
impl syscity_computer::platform_common::ProcessBackend for RootProcessBackend {
    async fn run_argv(
        &self,
        argv: &[String],
        timeout: Option<std::time::Duration>,
    ) -> std::io::Result<syscity_computer::platform_common::ProcessOutput> {
        use syscity_computer::platform_common::ProcessOutput;
        let mut request = crate::tools::process_runner::ProcessRequest::argv(
            &argv.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        request.timeout = timeout;
        let out = crate::tools::process_runner::run_collect(&request)
            .await
            .map_err(|e| match e {
                crate::tools::process_runner::ProcessError::Spawn { source, .. } => source,
                other => std::io::Error::other(format!("{other}")),
            })?;
        Ok(ProcessOutput {
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
            timed_out: out.timed_out,
        })
    }
}

/// Install syscity's process-runner backend for crate platform helpers.
pub(crate) fn install_process_backend() -> bool {
    syscity_computer::platform_common::install_process_backend(std::sync::Arc::new(
        RootProcessBackend,
    ))
}

fn convert_context(context: &crate::tools::ToolContext) -> CrateToolContext {
    let mut out = CrateToolContext::new(
        context.identity.user_id.clone(),
        context.identity.conversation_id.clone(),
    )
    .with_workspace_root(context.workspace_root())
    .with_attachment_store(std::sync::Arc::new(RootAttachmentStore))
    .with_steers(context.steers.clone())
    .with_delegation(context.delegation.is_some());
    if let Some(queue) = context.ask_queue.clone() {
        out = out.with_ask_queue(queue);
    }
    out = out.with_mobile_control(context.mobile_control());
    if let Some(provider) = context.media_provider() {
        out = out.with_media_provider(std::sync::Arc::new(RootMediaProvider(provider.clone())));
    }
    out
}

fn convert_result(result: CrateToolExecutionResult) -> crate::tools::ToolExecutionResult {
    crate::tools::ToolExecutionResult {
        success: result.success,
        output: result.output,
        error: result.error,
        data: result.data,
        execution_time: Duration::default(),
    }
}

macro_rules! bridge_platform_tool {
    ($($ty:ty),+ $(,)?) => {
        $(
            #[async_trait::async_trait]
            impl crate::tools::Tool for $ty {
                fn name(&self) -> &str {
                    <Self as CrateTool>::name(self)
                }

                fn description(&self) -> &str {
                    <Self as CrateTool>::description(self)
                }

                fn parameters_schema(&self) -> serde_json::Value {
                    <Self as CrateTool>::parameters_schema(self)
                }

                async fn execute(
                    &self,
                    args: serde_json::Value,
                    context: &crate::tools::ToolContext,
                ) -> crate::Result<crate::tools::ToolExecutionResult> {
                    let ctx = convert_context(context);
                    <Self as CrateTool>::execute(self, args, &ctx)
                        .await
                        .map(convert_result)
                        .map_err(crate::error::SyscityError::from)
                }

                fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
                    convert_capabilities(<Self as CrateTool>::capabilities(self))
                }

                fn is_available(&self, context: &crate::tools::ToolContext) -> bool {
                    let ctx = convert_context(context);
                    <Self as CrateTool>::is_available(self, &ctx)
                }

                fn skip_content_filter(&self) -> bool {
                    <Self as CrateTool>::skip_content_filter(self)
                }
            }
        )+
    };
}

#[cfg(target_os = "macos")]
bridge_platform_tool!(
    syscity_computer::platform_tools::macos::accessibility::AccessibilityTool,
    syscity_computer::platform_tools::macos::applescript::AppleScriptTool,
    syscity_computer::platform_tools::macos::desktop_control::DesktopControlTool,
    syscity_computer::platform_tools::macos::notification::NotificationTool,
    syscity_computer::platform_tools::macos::screenshot::ScreenshotTool,
);

bridge_platform_tool!(
    syscity_computer::platform_tools::windows::accessibility::WindowsAccessibilityTool,
    syscity_computer::platform_tools::windows::clipboard::ClipboardTool,
    syscity_computer::platform_tools::windows::desktop_control::DesktopControlTool,
    syscity_computer::platform_tools::windows::notification::NotificationTool,
    syscity_computer::platform_tools::windows::powershell::PowerShellTool,
    syscity_computer::platform_tools::windows::screenshot::ScreenshotTool,
    syscity_computer::platform_tools::wayland::accessibility::WaylandAccessibilityTool,
    syscity_computer::platform_tools::wayland::clipboard::ClipboardTool,
    syscity_computer::platform_tools::wayland::desktop_control::DesktopControlTool,
    syscity_computer::platform_tools::wayland::screenshot::ScreenshotTool,
    syscity_computer::platform_tools::x11::accessibility::X11AccessibilityTool,
    syscity_computer::platform_tools::x11::clipboard::ClipboardTool,
    syscity_computer::platform_tools::x11::desktop_control::DesktopControlTool,
    syscity_computer::platform_tools::x11::screenshot::ScreenshotTool,
    syscity_computer::platform_tools::linux::cron_manager::CronManagerTool,
    syscity_computer::platform_tools::linux::firewall_manager::FirewallManagerTool,
    syscity_computer::platform_tools::linux::log_analyzer::LogAnalyzerTool,
    syscity_computer::platform_tools::linux::network_diag::NetworkDiagTool,
    syscity_computer::platform_tools::linux::notification::NotificationTool,
    syscity_computer::platform_tools::linux::package_manager::PackageManagerTool,
    syscity_computer::platform_tools::linux::service_manager::ServiceManagerTool,
    syscity_computer::platform_tools::linux::system_inspect::SystemInspectTool,
    syscity_computer::platform_tools::linux::user_manager::UserManagerTool,
    syscity_computer::platform_tools::android::tools::AdbObserveTool,
    syscity_computer::platform_tools::android::tools::AdbScreenshotTool,
    syscity_computer::platform_tools::android::tools::AdbInputTool,
    syscity_computer::platform_tools::android::tools::AdbAppManagerTool,
    syscity_computer::platform_tools::android::tools::AdbUiTreeTool,
    syscity_computer::platform_tools::android::tools::AdbVerifyTool,
    syscity_computer::platform_tools::android::tools::AdbCollectTool,
    syscity_computer::platform_tools::android::tools::AdbFindTool,
    syscity_computer::platform_tools::android::tools::AdbQueryTool,
    syscity_computer::platform_tools::android::tools::AdbWaitTool,
    syscity_computer::platform_tools::android::tools::AdbRunTool,
    syscity_computer::platform_tools::android::tools::AdbExtractTool,
    syscity_computer::platform_tools::android::tools::AdbEventTool,
    syscity_computer::platform_tools::android::tools::AdbSetWheelTool,
    syscity_computer::platform_tools::android::tools::AdbDialogTool,
    syscity_computer::platform_tools::android::tools::AdbSystemActionTool,
    syscity_computer::platform_tools::android::tools::AdbOcrTool,
    syscity_computer::platform_tools::android::tools::AdbDiagnoseTool,
    syscity_computer::platform_tools::android::tools::AdbDisplayTool,
    syscity_computer::platform_tools::android::tools::AdbHandToUserTool,
    syscity_computer::platform_tools::android::tools::AdbPairTool,
    syscity_computer::platform_tools::android::tools::AdbStatusTool,
    syscity_computer::platform_tools::android::web::AdbWebTool,
    syscity_computer::platform_tools::android::visual::AdbFindVisuallyTool,
    syscity_computer::platform_tools::ios::IdeviceIdTool,
    syscity_computer::platform_tools::ios::IdeviceScreenshotTool,
    syscity_computer::platform_tools::ios::IdeviceInstallerTool,
);

/// Root `Tool` adapter around an arbitrary crate platform tool object.
struct PlatformToolObject(Box<dyn CrateTool>);

#[async_trait::async_trait]
impl crate::tools::Tool for PlatformToolObject {
    fn name(&self) -> &str {
        CrateTool::name(self.0.as_ref())
    }

    fn description(&self) -> &str {
        CrateTool::description(self.0.as_ref())
    }

    fn parameters_schema(&self) -> serde_json::Value {
        CrateTool::parameters_schema(self.0.as_ref())
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        context: &crate::tools::ToolContext,
    ) -> crate::Result<crate::tools::ToolExecutionResult> {
        let ctx = convert_context(context);
        CrateTool::execute(self.0.as_ref(), args, &ctx)
            .await
            .map(convert_result)
            .map_err(crate::error::SyscityError::from)
    }

    fn capabilities(&self) -> crate::tools::sdk::ToolCapabilities {
        convert_capabilities(CrateTool::capabilities(self.0.as_ref()))
    }

    fn is_available(&self, context: &crate::tools::ToolContext) -> bool {
        let ctx = convert_context(context);
        CrateTool::is_available(self.0.as_ref(), &ctx)
    }

    fn skip_content_filter(&self) -> bool {
        CrateTool::skip_content_filter(self.0.as_ref())
    }
}

pub(crate) fn wrap_platform_tool(tool: Box<dyn CrateTool>) -> Box<dyn crate::tools::Tool> {
    Box::new(PlatformToolObject(tool))
}
