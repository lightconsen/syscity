//! Out-of-process Windows UIA worker.
//!
//! Speaks the framed JSON protocol from
//! [`syscity_computer::platform_windows::uia_worker`] over stdin/stdout. The
//! gateway launches this executable so a hung `IUIAutomation` provider call
//! can be killed without taking down the gateway process.

#[cfg(target_os = "windows")]
fn main() {
    let code = syscity_computer::platform_windows::win32::run_uia_stdio_worker();
    std::process::exit(code);
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("syscity-uia-worker is only supported on Windows");
    std::process::exit(2);
}
