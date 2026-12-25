//! Read-only macOS visual qualification probe.
//!
//! Emits a bounded JSON report containing permission facts, one in-memory
//! capture's geometry/backend metadata, and the focused AX application
//! identity. It never writes screenshot files, never includes pixels or
//! window titles, and never posts input. Exit codes: 0 pass, 2 correctly
//! unavailable (not macOS or missing Screen Recording/Accessibility grants),
//! 1 a native check failed.

#[cfg(not(target_os = "macos"))]
fn main() {
    let report = serde_json::json!({
        "platform": std::env::consts::OS,
        "available": false,
        "reason": "macOS visual qualification is only available on macOS",
    });
    println!("{report}");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
fn main() {
    use std::time::Duration;

    use syscity_computer::platform_macos::{ax, capture, permissions};

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let report = serde_json::json!({
                "platform": "macos",
                "available": false,
                "reason": format!("could not start qualification runtime: {error}"),
            });
            println!("{report}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async {
        let status = permissions::permission_status();
        let mut report = serde_json::json!({
            "platform": "macos",
            "available": status.screen_recording && status.accessibility,
            "permissions": status.to_json(),
        });
        if !status.screen_recording || !status.accessibility {
            println!("{report}");
            std::process::exit(2);
        }
        let frame = match capture::capture_frame(None).await {
            Ok(frame) => frame,
            Err(error) => {
                report["capture_error"] = serde_json::json!(error.to_string());
                println!("{report}");
                std::process::exit(1);
            }
        };
        report["capture"] = frame.diagnostics();
        match ax::focused_application(Duration::from_secs(2)).await {
            Ok(Some(app)) => {
                report["focused_app"] = serde_json::json!({
                    "pid": app.pid,
                    "name": app.name,
                    "window_number": app.window_number,
                    "process_generation": app.process_generation,
                });
            }
            Ok(None) => {
                report["focused_app"] = serde_json::Value::Null;
            }
            Err(error) => {
                report["focused_app_error"] = serde_json::json!(error.to_string());
            }
        }
        println!("{report}");
        if frame.width == 0 || frame.height == 0 {
            std::process::exit(1);
        }
    });
}
