#![cfg(target_os = "linux")]
//! Loopback SSH qualification for the remote-control adapter.
//!
//! The CI job starts a real `sshd` on 127.0.0.1 with an ephemeral key, an
//! Xvfb display and the controlled GTK fixture. This test connects over the
//! real `ssh` client, captures the remote display with `scrot`, reads the
//! remote geometry with `xrandr`, binds the observation, and clicks a control
//! with `xdotool`, proving the remote command path end to end instead of the
//! fake-`ssh` argv contract.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syscity_computer::paths::WorkspacePaths;
use syscity_computer::remote_control::{RemoteControlAdapter, RemoteControlConfig, RemoteProtocol};
use syscity_computer::{ClickTarget, ComputerAdapter, DesktopAction, MouseButton, Point};

fn live_required() -> bool {
    std::env::var("SYSCITY_REQUIRE_LIVE_SSH")
        .map(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

fn skip(reason: String) {
    if live_required() {
        panic!("LIVE SSH QUALIFICATION FAILED (SYSCITY_REQUIRE_LIVE_SSH): {reason}");
    }
    eprintln!("SKIP {reason}");
}

fn read_state(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn wait_state(path: &std::path::Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = read_state(path);
        if text.contains(needle) {
            return text;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for SSH fixture state {needle:?}; state={text:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn last_origin(state: &str, prefix: &str) -> Option<(i32, i32)> {
    state.lines().rev().find_map(|line| {
        let rest = line.strip_prefix(prefix)?;
        let (mut x, mut y) = (None, None);
        for token in rest.split_whitespace() {
            let (key, value) = token.split_once('=')?;
            match key {
                "x" => x = value.parse::<i32>().ok(),
                "y" => y = value.parse::<i32>().ok(),
                _ => {}
            }
        }
        Some((x?, y?))
    })
}

fn last_drag_rect(state: &str) -> Option<(i32, i32, u32, u32)> {
    state.lines().rev().find_map(|line| {
        let rest = line.strip_prefix("drag_origin ")?;
        let (mut x, mut y, mut width, mut height) = (None, None, None, None);
        for token in rest.split_whitespace() {
            let (key, value) = token.split_once('=')?;
            match key {
                "x" => x = value.parse::<i32>().ok(),
                "y" => y = value.parse::<i32>().ok(),
                "width" => width = value.parse::<u32>().ok(),
                "height" => height = value.parse::<u32>().ok(),
                _ => {}
            }
        }
        Some((x?, y?, width?, height?))
    })
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[tokio::test]
async fn live_remote_ssh_loopback_capture_and_input() {
    let Some(port) = env_nonempty("SYSCITY_SSH_PORT").and_then(|p| p.parse::<u16>().ok()) else {
        skip("SYSCITY_SSH_PORT is not set".to_string());
        return;
    };
    let Some(user) = env_nonempty("SYSCITY_SSH_USER") else {
        skip("SYSCITY_SSH_USER is not set".to_string());
        return;
    };
    let Some(key_path) = env_nonempty("SYSCITY_SSH_KEY") else {
        skip("SYSCITY_SSH_KEY is not set".to_string());
        return;
    };
    let Some(display) = env_nonempty("SYSCITY_SSH_DISPLAY") else {
        skip("SYSCITY_SSH_DISPLAY is not set".to_string());
        return;
    };
    let Some(fixture_state) = env_nonempty("SYSCITY_SSH_FIXTURE_STATE").map(PathBuf::from) else {
        skip("SYSCITY_SSH_FIXTURE_STATE is not set".to_string());
        return;
    };

    let workspace = tempfile::tempdir().expect("remote adapter workspace");
    let config = RemoteControlConfig {
        host: "127.0.0.1".to_string(),
        user,
        port,
        protocol: RemoteProtocol::Ssh { key_path: Some(key_path) },
        display: Some(display),
        ssh_extra_args: vec!["-o".to_string(), "LogLevel=ERROR".to_string()],
        connect_timeout: Duration::from_secs(10),
    };
    let paths: Arc<dyn WorkspacePaths> = Arc::new(workspace.path().to_path_buf());
    let adapter =
        tokio::time::timeout(Duration::from_secs(15), RemoteControlAdapter::new(config, paths))
            .await
            .expect("SSH connect timed out")
            .expect("real loopback SSH adapter must connect");
    assert_eq!(adapter.target_os(), Some("linux"));

    let geometry = adapter
        .display_geometry()
        .await
        .expect("remote xrandr geometry");
    assert!(!geometry.is_empty(), "remote display geometry must not be empty");
    let primary = geometry.primary().expect("primary remote display");
    assert!(primary.width >= 640 && primary.height >= 480, "{primary:?}");
    println!(
        "[LIVE SSH] remote geometry {}x{} at ({},{})",
        primary.width, primary.height, primary.x, primary.y
    );

    let shot = tokio::time::timeout(Duration::from_secs(15), adapter.screenshot(None))
        .await
        .expect("remote screenshot timed out")
        .expect("remote scrot screenshot");
    assert!(shot.width > 0 && shot.height > 0, "{shot:?}");
    use base64::Engine as _;
    let image_bytes = base64::engine::general_purpose::STANDARD
        .decode(&shot.base64)
        .expect("remote screenshot base64");
    assert!(
        image_bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            || image_bytes.starts_with(b"\xff\xd8")
            || (image_bytes.starts_with(b"RIFF") && image_bytes.get(8..12) == Some(b"WEBP")),
        "remote screenshot must be PNG/JPEG/WebP, got {} bytes",
        image_bytes.len()
    );
    let binding = adapter
        .observation_binding()
        .expect("remote screenshot must publish an observation binding");
    assert!(binding.is_known(), "remote observation binding must be identifiable");
    println!("[LIVE SSH] remote screenshot {}x{}", shot.width, shot.height);

    // The splash is not the whole qualification: drive the real GTK fixture
    // through the remote xdotool path and observe its state log.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (drag_x, drag_y, drag_w, drag_h, window_x, window_y) = loop {
        let state = read_state(&fixture_state);
        if let (Some((dx, dy, dw, dh)), Some((wx, wy))) =
            (last_drag_rect(&state), last_origin(&state, "window_origin "))
        {
            break (dx, dy, dw, dh, wx, wy);
        }
        if Instant::now() >= deadline {
            panic!("GTK fixture did not report geometry over SSH; state={state:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(drag_w > 8 && drag_h > 8);
    let click = Point::new(
        window_x + drag_x + (drag_w / 2) as i32,
        window_y + drag_y + (drag_h / 2) as i32,
    );
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(click),
            button: MouseButton::Left,
        })
        .await
        .expect("remote xdotool click");
    assert!(clicked.success, "remote click failed: {clicked:?}");
    wait_state(&fixture_state, "mouse_down", Duration::from_secs(5));
    wait_state(&fixture_state, "mouse_up", Duration::from_secs(5));

    let typed = adapter
        .execute(DesktopAction::Type {
            text: "ssh".to_string(),
            target: None,
            replace: false,
            interval_ms: None,
        })
        .await
        .expect("remote xdotool type");
    assert!(typed.success, "remote type failed: {typed:?}");
    wait_state(&fixture_state, "key name=s", Duration::from_secs(5));
    println!("[LIVE SSH] remote screenshot/geometry/click/type ok");
}
