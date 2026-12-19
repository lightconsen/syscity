//! Linux Wayland capability set (tool implementations live in syscity-computer).

pub use syscity_computer::platform_sets::LinuxDesktopWaylandToolset;
pub use syscity_computer::platform_tools::wayland::{
    accessibility, accessibility::WaylandAccessibilityTool, clipboard, clipboard::ClipboardTool,
    desktop_control, desktop_control::DesktopControlTool, screenshot, screenshot::ScreenshotTool,
};
