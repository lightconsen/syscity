//! macos platform tool implementations.

pub mod accessibility;
pub mod applescript;
pub mod desktop_control;
pub mod notification;
pub mod screenshot;

pub use crate::platform_macos::permissions;

pub use crate::platform_macos::hit_test;
pub use crate::platform_sets::MacosToolset;
