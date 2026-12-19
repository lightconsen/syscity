//! Linux capability set — system management tools for Linux.

pub use cron_manager::CronManagerTool;
pub use firewall_manager::FirewallManagerTool;
pub use log_analyzer::LogAnalyzerTool;
pub use network_diag::NetworkDiagTool;
pub use notification::NotificationTool;
pub use package_manager::PackageManagerTool;
pub use service_manager::ServiceManagerTool;
pub use syscity_computer::platform_tools::linux::{
    cron_manager, firewall_manager, log_analyzer, network_diag, notification, package_manager,
    service_manager, system_inspect, user_manager,
};
pub use system_inspect::SystemInspectTool;
pub use user_manager::UserManagerTool;

use super::{OsControlScope, PlatformConstraints, PlatformToolSet};
use crate::tools::Tool;

/// Linux platform tool set — provides system inspection and service
/// management tools for Linux environments (server and desktop).
pub struct LinuxToolset;

impl LinuxToolset {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LinuxToolset {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformToolSet for LinuxToolset {
    fn id(&self) -> &str {
        "linux"
    }

    fn name(&self) -> &str {
        "Linux Control"
    }

    fn description(&self) -> &str {
        "Linux system management: system inspection, systemd services, logs, network, packages, \
         and users."
    }

    fn constraints(&self) -> &PlatformConstraints {
        static CONSTRAINTS: std::sync::OnceLock<PlatformConstraints> = std::sync::OnceLock::new();
        CONSTRAINTS.get_or_init(|| PlatformConstraints {
            target_os: vec!["linux".to_string()],
            requires_gui: false,
            requires_services: vec!["systemd".to_string()],
        })
    }

    fn scope(&self) -> OsControlScope {
        OsControlScope::System
    }

    fn tools(&self) -> Vec<Box<dyn Tool>> {
        vec![
            Box::new(SystemInspectTool::new()),
            Box::new(ServiceManagerTool::new()),
            Box::new(LogAnalyzerTool::new()),
            Box::new(NetworkDiagTool::new()),
            Box::new(PackageManagerTool::new()),
            Box::new(FirewallManagerTool::new()),
            Box::new(UserManagerTool::new()),
            Box::new(CronManagerTool::new()),
            Box::new(NotificationTool::new()),
        ]
    }
}
