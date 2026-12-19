//! Linux X11 capability set (tool implementations live in syscity-computer).

pub use syscity_computer::platform_sets::LinuxDesktopX11Toolset;
pub use syscity_computer::platform_tools::x11::{
    accessibility, accessibility::X11AccessibilityTool, clipboard, clipboard::ClipboardTool,
    desktop_control, desktop_control::DesktopControlTool, screenshot, screenshot::ScreenshotTool,
};
