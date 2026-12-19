//! Windows capability set (tool implementations live in syscity-computer).

pub use syscity_computer::platform_sets::WindowsToolset;
pub use syscity_computer::platform_tools::windows::{
    accessibility, accessibility::WindowsAccessibilityTool, clipboard, clipboard::ClipboardTool,
    desktop_control, desktop_control::DesktopControlTool, notification,
    notification::NotificationTool, powershell, powershell::PowerShellTool, screenshot,
    screenshot::ScreenshotTool,
};
