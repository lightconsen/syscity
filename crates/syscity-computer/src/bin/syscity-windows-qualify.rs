//! Read-only Windows desktop qualification probe.
//!
//! Checks DPI awareness, the input desktop identity, one in-memory capture
//! and the native UIA worker availability. Emits bounded JSON without pixels,
//! window titles, paths or secrets. Exit codes: 0 pass, 2 correctly unavailable
//! (not Windows, secure/locked desktop, or native runtime unavailable), 1 a
//! native check failed.

#[cfg(not(target_os = "windows"))]
fn main() {
    let report = serde_json::json!({
        "platform": std::env::consts::OS,
        "available": false,
        "reason": "Windows desktop qualification is only available on Windows",
    });
    println!("{report}");
    std::process::exit(2);
}

#[cfg(target_os = "windows")]
fn main() {
    use std::sync::Arc;

    use syscity_computer::backend::NativePlatformBackend;
    use syscity_computer::platform_windows::win32;
    use syscity_computer::platform_windows::WindowsComputerAdapter;
    use syscity_computer::ComputerAdapter;

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let report = serde_json::json!({
                "platform": "windows",
                "available": false,
                "reason": format!("could not start qualification runtime: {error}"),
            });
            println!("{report}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async {
        let dpi = win32::ensure_process_dpi_awareness();
        let desktop = win32::probe_input_desktop();
        let interactive = desktop.kind.is_interactive() && dpi.ready;
        let mut report = serde_json::json!({
            "platform": "windows",
            "available": interactive,
            "dpi": {
                "initial": format!("{:?}", dpi.initial),
                "effective": format!("{:?}", dpi.effective),
                "ready": dpi.ready,
                "detail": dpi.detail,
            },
            "input_desktop": format!("{:?}", desktop.kind),
            "window_station": desktop.station,
            "desktop": desktop.desktop,
        });
        if !interactive {
            println!("{report}");
            std::process::exit(2);
        }
        let workspace =
            std::env::temp_dir().join(format!("syscity-windows-qualify-{}", std::process::id()));
        if let Err(error) = std::fs::create_dir_all(&workspace) {
            report["available"] = serde_json::json!(false);
            report["reason"] = serde_json::json!(format!("workspace unavailable: {error}"));
            println!("{report}");
            std::process::exit(1);
        }
        let adapter =
            WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(workspace.clone())));
        match adapter.screenshot(None).await {
            Ok(shot) if shot.width > 0 && shot.height > 0 => {
                report["capture"] = serde_json::json!({
                    "width": shot.width,
                    "height": shot.height,
                });
            }
            Ok(shot) => {
                report["capture_error"] = serde_json::json!(format!(
                    "capture returned empty dimensions {}x{}",
                    shot.width, shot.height
                ));
                println!("{report}");
                std::process::exit(1);
            }
            Err(error) => {
                let message = error.to_string();
                report["capture_error"] = serde_json::json!(message);
                let unavailable = message.to_ascii_lowercase().contains("unavailable");
                println!("{report}");
                std::process::exit(if unavailable { 2 } else { 1 });
            }
        }
        println!("{report}");
        if let Err(error) = std::fs::remove_dir_all(&workspace) {
            eprintln!("windows qualification cleanup failed: {error}");
        }
    });
}
