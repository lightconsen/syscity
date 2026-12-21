#![cfg(target_os = "windows")]
//! Live Windows qualification against a controlled WinForms fixture.
//!
//! Runs in CI's interactive `windows-latest` desktop after the UIA worker is
//! built. The fixture is never part of the production package.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use syscity_computer::backend::NativePlatformBackend;
use syscity_computer::platform_windows::WindowsComputerAdapter;
use syscity_computer::{
    ActionEffect, AxAction, ClickTarget, ComputerAdapter, DesktopAction, MouseButton, Point,
    UiElement,
};

const APP_TITLE: &str = "Syscity Win Fixture Target";

struct FixtureProcess(Child);

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("windows_fixture.ps1")
}

fn spawn_fixture(state: &Path) -> FixtureProcess {
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(fixture_script())
        .arg("-StatePath")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn WinForms fixture");
    FixtureProcess(child)
}

fn read_state(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn wait_state(path: &Path, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = read_state(path);
        if text.contains(needle) {
            return text;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for fixture state {needle:?}; state={text:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn find_label<'a>(roots: &'a [UiElement], label: &str) -> Option<&'a UiElement> {
    roots.iter().find_map(|element| {
        if element.label.as_deref() == Some(label) {
            Some(element)
        } else {
            find_label(&element.children, label)
        }
    })
}

fn find_protected(roots: &[UiElement]) -> Option<&UiElement> {
    roots.iter().find_map(|element| {
        if element.protected {
            Some(element)
        } else {
            find_protected(&element.children)
        }
    })
}

async fn wait_tree(
    adapter: &WindowsComputerAdapter,
    label: &str,
    state_path: &Path,
) -> Vec<UiElement> {
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut errors: Vec<String> = Vec::new();
    loop {
        match adapter.read_ui_tree(Some(APP_TITLE)).await {
            Ok(roots) if find_label(&roots, label).is_some() => return roots,
            Ok(_) => errors.push(format!("label {label:?} not present yet")),
            Err(error) => errors.push(error.to_string()),
        }
        if Instant::now() >= deadline {
            panic!(
                "Windows fixture tree/label {label:?} did not appear: {}; state={:?}",
                errors
                    .last()
                    .map(String::as_str)
                    .unwrap_or("no read attempt"),
                read_state(state_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

#[tokio::test]
#[ignore = "CI/manual live Windows qualification: needs interactive desktop and built syscity-uia-worker"]
async fn live_windows_fixture_actions_uia_and_worker_restart() {
    let dir = tempfile::tempdir().expect("fixture temp dir");
    let state_path = dir.path().join("fixture-state.log");
    let fixture = spawn_fixture(&state_path);
    wait_state(&state_path, "ready pid=", Duration::from_secs(8));
    tokio::time::sleep(Duration::from_millis(500)).await;

    let adapter = WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path())));

    let shot = adapter
        .screenshot(None)
        .await
        .expect("native Windows screenshot");
    assert!(shot.width > 0 && shot.height > 0, "{shot:?}");
    let fresh = adapter
        .screenshot_fresh(None)
        .await
        .expect("native Windows fresh screenshot");
    assert!(fresh.width > 0 && fresh.height > 0, "{fresh:?}");
    println!("[LIVE WIN] capture {}x{}", shot.width, shot.height);

    let roots = wait_tree(&adapter, "Press Me", &state_path).await;
    let button = find_label(&roots, "Press Me").expect("Press Me button");
    let ax_target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve UIA button target");
    let pressed = adapter
        .perform_ax_action(&ax_target, AxAction::Press)
        .await
        .expect("native UIA Press result");
    assert!(pressed.success, "native UIA Press failed: {pressed:?}");
    wait_state(&state_path, "press count=1", Duration::from_secs(3));
    println!("[LIVE WIN] native UIA Press ok");

    // The accepted action advances the UIA look generation/tokens; re-read a
    // fresh tree so the protected-control assertion exercises the provider's
    // sensitive-target refusal rather than a stale-token refusal.
    let roots = wait_tree(&adapter, "Press Me", &state_path).await;
    let password = find_protected(&roots).expect("protected password field in UIA tree");
    let password_target = adapter
        .resolve_target(&ClickTarget::ElementId(password.id.clone()))
        .await
        .expect("resolve protected target");
    let refused = adapter
        .perform_ax_action(&password_target, AxAction::SetValue { value: "hacked".to_string() })
        .await
        .expect("protected UIA refusal result");
    assert!(!refused.success, "protected UIA SetValue unexpectedly succeeded");
    assert_eq!(
        refused.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Refused),
        "protected refusal must carry Refused evidence: {refused:?}"
    );
    assert!(
        !read_state(&state_path).contains("password_changed"),
        "protected SetValue changed the password field"
    );
    println!("[LIVE WIN] protected control refused");

    let roots = wait_tree(&adapter, "Toggle Option", &state_path).await;
    let toggle = find_label(&roots, "Toggle Option").expect("Toggle Option check box");
    let toggle_target = adapter
        .resolve_target(&ClickTarget::ElementId(toggle.id.clone()))
        .await
        .expect("resolve UIA toggle target");
    let toggled = adapter
        .perform_ax_action(&toggle_target, AxAction::Toggle)
        .await
        .expect("native UIA Toggle result");
    assert!(toggled.success, "native UIA Toggle failed: {toggled:?}");
    wait_state(&state_path, "toggle checked=true", Duration::from_secs(3));
    println!("[LIVE WIN] native UIA Toggle ok");

    let roots = wait_tree(&adapter, "Input Field", &state_path).await;
    let input_field = find_label(&roots, "Input Field").expect("Input Field");
    let input_target = adapter
        .resolve_target(&ClickTarget::ElementId(input_field.id.clone()))
        .await
        .expect("resolve UIA input target");
    let set_value = adapter
        .perform_ax_action(&input_target, AxAction::SetValue { value: "semantic".to_string() })
        .await
        .expect("native UIA SetValue result");
    assert!(set_value.success, "native UIA SetValue failed: {set_value:?}");
    wait_state(&state_path, "text=semantic", Duration::from_secs(3));
    println!("[LIVE WIN] native UIA SetValue ok");

    let rename = find_label(&roots, "Rename Target").expect("Rename Target button");
    let rename_center = rename.center().expect("rename center");
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(rename_center),
            button: MouseButton::Left,
        })
        .await
        .expect("native SendInput click Rename Target");
    assert!(clicked.success, "rename click failed: {clicked:?}");
    wait_state(&state_path, "rename label=Press Me Changed", Duration::from_secs(3));
    println!("[LIVE WIN] native SendInput click ok");

    let roots = wait_tree(&adapter, "Press Me Changed", &state_path).await;
    let renamed = find_label(&roots, "Press Me Changed").expect("renamed button");
    let renamed_center = renamed.center().expect("renamed button center");
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(renamed_center),
            button: MouseButton::Left,
        })
        .await
        .expect("native SendInput click renamed button");
    assert!(clicked.success, "renamed button click failed: {clicked:?}");
    wait_state(&state_path, "press count=2", Duration::from_secs(3));

    let entry = find_label(&roots, "Input Field").expect("Input Field");
    let entry_center = entry.center().expect("entry center");
    let focused = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(entry_center),
            button: MouseButton::Left,
        })
        .await
        .expect("native SendInput click Input Field");
    assert!(focused.success, "entry click failed: {focused:?}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let typed = adapter
        .execute(DesktopAction::Type {
            text: "XYZ".to_string(),
            target: None,
        })
        .await
        .expect("native SendInput type");
    assert!(typed.success, "type failed: {typed:?}");
    wait_state(&state_path, "XYZ", Duration::from_secs(4));
    println!("[LIVE WIN] native SendInput type ok");

    let drag = find_label(&roots, "Drag Area").expect("Drag Area");
    let drag_center = drag.center().expect("drag center");
    let dragged = adapter
        .execute(DesktopAction::Drag {
            from: ClickTarget::Coordinate(drag_center),
            to: ClickTarget::Coordinate(Point::new(drag_center.x + 60, drag_center.y + 5)),
        })
        .await
        .expect("native SendInput drag");
    assert!(dragged.success, "drag failed: {dragged:?}");
    let drag_state = wait_state(&state_path, "mouse_up", Duration::from_secs(4));
    assert!(drag_state.contains("mouse_down"), "missing mouse_down: {drag_state:?}");
    assert!(drag_state.contains("mouse_dragged"), "missing mouse_dragged: {drag_state:?}");
    println!("[LIVE WIN] native SendInput drag ok");

    // Kill the out-of-process worker; the next UIA read must restart it and
    // issue fresh tokens, and a fresh Press must still work.
    let killed = Command::new("taskkill")
        .args(["/F", "/IM", "syscity-uia-worker.exe"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(
        killed.is_ok_and(|status| status.success()),
        "syscity-uia-worker.exe was not running or could not be stopped"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    let roots = wait_tree(&adapter, "Press Me Changed", &state_path).await;
    let button = find_label(&roots, "Press Me Changed").expect("button after worker restart");
    let target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve button after worker restart");
    let pressed = adapter
        .perform_ax_action(&target, AxAction::Press)
        .await
        .expect("UIA Press after worker restart");
    assert!(pressed.success, "Press after worker restart failed: {pressed:?}");
    wait_state(&state_path, "press count=3", Duration::from_secs(3));
    println!("[LIVE WIN] worker restart/generation ok");

    drop(fixture);
}
