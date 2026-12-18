//! Bridges driver-crate platform tools onto syscity's `Tool` trait.
//!
//! Platform implementations live in `syscity-computer::platform_tools`; this
//! thin adapter maps their context/result/capability types onto the root
//! registry's types so the existing `PlatformToolSet` exposure keeps working.

use std::time::Duration;

use syscity_computer::platform_tools::{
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

fn convert_context(context: &crate::tools::ToolContext) -> CrateToolContext {
    CrateToolContext::default().with_workspace_root(context.workspace_root())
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
    syscity_computer::platform_tools::ios::IdeviceIdTool,
    syscity_computer::platform_tools::ios::IdeviceScreenshotTool,
    syscity_computer::platform_tools::ios::IdeviceInstallerTool,
);
