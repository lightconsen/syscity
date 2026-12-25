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

use syscity_computer::app_scope::AppAllowlist;
use syscity_computer::backend::NativePlatformBackend;
use syscity_computer::platform_windows::WindowsComputerAdapter;
use syscity_computer::run_store::{Checkpoint, RunCheckpointer, RunStore};
use syscity_computer::session::{ComputerSession, SessionConfig};
use syscity_computer::use_loop::LoopConfig;
use syscity_computer::{
    ActionEffect, AxAction, CleanupState, ClickTarget, ComputerAdapter, DeliveryMode,
    DesktopAction, MouseButton, ObservationBinding, Point, PreflightRequest, PreflightVerdict,
    Rung, ScrollDirection, UiElement,
};

const APP_TITLE: &str = "Syscity Win Fixture Target";
const WPF_TITLE: &str = "Syscity WPF Fixture Target";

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

fn wpf_fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("windows_wpf_fixture.ps1")
}

fn spawn_wpf_fixture(state: &Path) -> FixtureProcess {
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(wpf_fixture_script())
        .arg("-StatePath")
        .arg(state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn WPF fixture");
    FixtureProcess(child)
}

fn spawn_cover_fixture(state: &Path) -> FixtureProcess {
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(fixture_script())
        .arg("-StatePath")
        .arg(state)
        .arg("-Cover")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn WinForms cover fixture");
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

fn wait_state_count(path: &Path, needle: &str, expected: usize, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = read_state(path);
        if text.matches(needle).count() >= expected {
            return text;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {expected} occurrence(s) of {needle:?}; state={text:?}");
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

fn parse_geometry(message: &str) -> (i32, i32, u32, u32) {
    let parts: Vec<&str> = message.split(',').map(str::trim).collect();
    assert_eq!(parts.len(), 4, "unexpected geometry result: {message:?}");
    let x = parts[0].parse::<i32>().expect("geometry x");
    let y = parts[1].parse::<i32>().expect("geometry y");
    let width = parts[2].parse::<u32>().expect("geometry width");
    let height = parts[3].parse::<u32>().expect("geometry height");
    (x, y, width, height)
}

async fn wait_window_title(
    adapter: &WindowsComputerAdapter,
    title_fragment: &str,
    expected_present: bool,
) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let result = adapter
            .execute(DesktopAction::ListWindows)
            .await
            .expect("native ListWindows for fixture title");
        assert!(result.success, "ListWindows failed: {result:?}");
        let titles: Vec<String> = result
            .data
            .as_ref()
            .and_then(|data| data.get("windows"))
            .and_then(|windows| windows.as_array())
            .map(|windows| {
                windows
                    .iter()
                    .filter_map(|window| window["title"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let present = titles.iter().any(|title| title.contains(title_fragment));
        if present == expected_present {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "window {title_fragment:?} present={present}, expected {expected_present}; \
                 titles={titles:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_window_flags(
    adapter: &WindowsComputerAdapter,
    expected_minimized: Option<bool>,
    expected_maximized: Option<bool>,
) -> (bool, bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last = None;
    loop {
        let result = adapter
            .execute(DesktopAction::ListWindows)
            .await
            .expect("native ListWindows for fixture state");
        assert!(result.success, "ListWindows failed: {result:?}");
        if let Some(windows) = result
            .data
            .as_ref()
            .and_then(|data| data.get("windows"))
            .and_then(|windows| windows.as_array())
        {
            if let Some(window) = windows.iter().find(|window| {
                window["title"]
                    .as_str()
                    .is_some_and(|title| title.contains(APP_TITLE))
            }) {
                let flags = (
                    window["minimized"].as_bool().unwrap_or(false),
                    window["maximized"].as_bool().unwrap_or(false),
                );
                last = Some(flags);
                if expected_minimized.is_none_or(|expected| flags.0 == expected)
                    && expected_maximized.is_none_or(|expected| flags.1 == expected)
                {
                    return flags;
                }
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "window flags did not reach minimized={expected_minimized:?} \
                 maximized={expected_maximized:?}; last={last:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_tree_for(
    adapter: &WindowsComputerAdapter,
    title: &str,
    label: &str,
    state_path: &Path,
) -> Vec<UiElement> {
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut errors: Vec<String> = Vec::new();
    loop {
        match adapter.read_ui_tree(Some(title)).await {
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

async fn wait_tree(
    adapter: &WindowsComputerAdapter,
    label: &str,
    state_path: &Path,
) -> Vec<UiElement> {
    wait_tree_for(adapter, APP_TITLE, label, state_path).await
}

#[tokio::test]
#[ignore = "CI/manual live Windows qualification: needs interactive desktop and built syscity-uia-worker"]
async fn live_windows_fixture_actions_uia_and_worker_restart() {
    let dir = tempfile::tempdir().expect("fixture temp dir");
    let state_path = dir.path().join("fixture-state.log");
    let fixture = spawn_fixture(&state_path);
    wait_state(&state_path, "ready pid=", Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(500)).await;

    let adapter =
        Arc::new(WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path()))));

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

    let roots = wait_tree(&adapter, "Input Field", &state_path).await;
    let input_field = find_label(&roots, "Input Field").expect("Input Field for focus");
    let focus_target = adapter
        .resolve_target(&ClickTarget::ElementId(input_field.id.clone()))
        .await
        .expect("resolve focus target");
    let focused = adapter
        .perform_ax_action(&focus_target, AxAction::Focus)
        .await
        .expect("native UIA Focus result");
    assert!(focused.success, "native UIA Focus failed: {focused:?}");
    wait_state(&state_path, "focus input", Duration::from_secs(3));
    println!("[LIVE WIN] native UIA Focus ok");
    match adapter.ime_composition() {
        Some(ime) => {
            assert!(
                ime.composition.len() <= 4096,
                "IME composition unexpectedly large: {}",
                ime.composition.len()
            );
            println!("[LIVE WIN] IME readback ok (open={})", ime.open);
        }
        None => {
            println!("[LIVE WIN] IME readback unavailable for the fixture window (no IME context)")
        }
    }

    let roots = wait_tree(&adapter, "Item One", &state_path).await;
    let item_one = find_label(&roots, "Item One").expect("Item One list item");
    let item_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_one.id.clone()))
        .await
        .expect("resolve Item One");
    let selected = adapter
        .perform_ax_action(&item_one_target, AxAction::Select)
        .await
        .expect("native UIA Select result");
    assert!(selected.success, "native UIA Select failed: {selected:?}");
    assert_eq!(
        selected.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Confirmed),
        "Select should be confirmed by UIA readback: {selected:?}"
    );

    let roots = wait_tree(&adapter, "Item Two", &state_path).await;
    let item_two = find_label(&roots, "Item Two").expect("Item Two list item");
    let item_two_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_two.id.clone()))
        .await
        .expect("resolve Item Two");
    let added = adapter
        .perform_ax_action(&item_two_target, AxAction::AddToSelection)
        .await
        .expect("native UIA AddToSelection result");
    assert!(added.success, "native UIA AddToSelection failed: {added:?}");
    assert_eq!(
        added.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Confirmed),
        "AddToSelection should be confirmed by UIA readback: {added:?}"
    );

    let roots = wait_tree(&adapter, "Item One", &state_path).await;
    let item_one = find_label(&roots, "Item One").expect("Item One for remove");
    let item_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_one.id.clone()))
        .await
        .expect("resolve Item One for remove");
    let removed = adapter
        .perform_ax_action(&item_one_target, AxAction::RemoveFromSelection)
        .await
        .expect("native UIA RemoveFromSelection result");
    assert!(removed.success, "native UIA RemoveFromSelection failed: {removed:?}");
    assert_eq!(
        removed.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Confirmed),
        "RemoveFromSelection should be confirmed by UIA readback: {removed:?}"
    );
    println!("[LIVE WIN] native UIA selection actions ok");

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
    let pointer_after = clicked
        .data
        .as_ref()
        .and_then(|data| data.get("pointer_after"))
        .and_then(|value| serde_json::from_value::<Point>(value.clone()).ok())
        .expect("native input outcome must include pointer readback");
    assert!(
        (pointer_after.x - renamed_center.x).abs() <= 3
            && (pointer_after.y - renamed_center.y).abs() <= 3,
        "pointer readback {pointer_after:?} does not match click target {renamed_center:?}"
    );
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
            replace: false,
            interval_ms: None,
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
            duration_ms: None,
            steps: None,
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

    let clipboard_marker = format!("syscity-live-clipboard-{}", std::process::id());
    let copied = adapter
        .execute(DesktopAction::ClipboardSet { text: clipboard_marker.clone() })
        .await
        .expect("native Windows clipboard set");
    assert!(copied.success, "clipboard set failed: {copied:?}");
    let read = adapter
        .execute(DesktopAction::ClipboardGet)
        .await
        .expect("native Windows clipboard get");
    assert!(read.success, "clipboard get failed: {read:?}");
    assert!(
        read.message.contains(&clipboard_marker),
        "clipboard roundtrip lost the marker: {:?}",
        read.message
    );
    println!("[LIVE WIN] native clipboard roundtrip ok");

    let moved = adapter
        .execute(DesktopAction::MoveWindow {
            title_pattern: APP_TITLE.to_string(),
            x: 240,
            y: 180,
        })
        .await
        .expect("native MoveWindow");
    assert!(moved.success, "MoveWindow failed: {moved:?}");
    let resized = adapter
        .execute(DesktopAction::ResizeWindow {
            title_pattern: APP_TITLE.to_string(),
            width: 560,
            height: 420,
        })
        .await
        .expect("native ResizeWindow");
    assert!(resized.success, "ResizeWindow failed: {resized:?}");
    let geometry = adapter
        .execute(DesktopAction::GetWindowGeometry {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("native GetWindowGeometry");
    assert!(geometry.success, "GetWindowGeometry failed: {geometry:?}");
    let (x, y, width, height) = parse_geometry(&geometry.message);
    assert!(
        (x - 240).abs() <= 8 && (y - 180).abs() <= 8,
        "window moved to unexpected origin: {x},{y}"
    );
    assert!(
        (width as i32 - 560).abs() <= 8 && (height as i32 - 420).abs() <= 8,
        "window resized to unexpected dimensions: {width}x{height}"
    );
    println!("[LIVE WIN] native move/resize/geometry ok ({x},{y} {width}x{height})");

    let minimized = adapter
        .execute(DesktopAction::MinimizeWindow {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("native MinimizeWindow");
    assert!(minimized.success, "MinimizeWindow failed: {minimized:?}");
    let flags = wait_window_flags(&adapter, Some(true), None).await;
    assert!(flags.0, "window did not report minimized: {flags:?}");
    let activated = adapter
        .execute(DesktopAction::ActivateWindow {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("native ActivateWindow after minimize");
    assert!(activated.success, "ActivateWindow failed: {activated:?}");
    let flags = wait_window_flags(&adapter, Some(false), None).await;
    assert!(!flags.0, "window did not restore from minimized: {flags:?}");

    let maximized = adapter
        .execute(DesktopAction::MaximizeWindow {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("native MaximizeWindow");
    assert!(maximized.success, "MaximizeWindow failed: {maximized:?}");
    let flags = wait_window_flags(&adapter, None, Some(true)).await;
    assert!(flags.1, "window did not report maximized: {flags:?}");
    let activated = adapter
        .execute(DesktopAction::ActivateWindow {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("native ActivateWindow after maximize");
    assert!(activated.success, "ActivateWindow after maximize failed: {activated:?}");
    let flags = wait_window_flags(&adapter, None, Some(false)).await;
    assert!(!flags.1, "window did not restore from maximized: {flags:?}");
    println!("[LIVE WIN] native minimize/maximize/activate ok");

    // A topmost cover process must make the target's pixel rung refuse as
    // occluded, with the occluder named and no input dispatched.
    let cover_state = dir.path().join("cover-state.log");
    let cover = spawn_cover_fixture(&cover_state);
    wait_state(&cover_state, "cover_ready", Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(400)).await;
    // The cover is topmost but non-activating; keep the target as the
    // foreground window so preflight reaches the hit-test (occlusion) check.
    let activated_target = adapter
        .execute(DesktopAction::ActivateWindow {
            title_pattern: APP_TITLE.to_string(),
        })
        .await
        .expect("ActivateWindow target behind cover");
    assert!(
        activated_target.success,
        "ActivateWindow target behind cover failed: {activated_target:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let roots = wait_tree(&adapter, "Press Me Changed", &state_path).await;
    let covered = find_label(&roots, "Press Me Changed").expect("covered button");
    let covered_center = covered.center().expect("covered button center");
    let covered_target = adapter
        .resolve_target(&ClickTarget::ElementId(covered.id.clone()))
        .await
        .expect("resolve covered target");
    let binding = adapter
        .observation_binding()
        .expect("Windows observation binding");
    let request = PreflightRequest {
        action: DesktopAction::Click {
            target: ClickTarget::Coordinate(covered_center),
            button: MouseButton::Left,
        },
        target: Some(covered_target),
        binding: Some(binding),
        expected_epoch: adapter.mutation_epoch(),
        current_epoch: Some(adapter.mutation_epoch()),
        delivery: DeliveryMode::Foreground,
        rung: Some(Rung::Pixel),
        session_id: None,
        sensitive: false,
    };
    let verdict = adapter
        .preflight(&request)
        .await
        .expect("Windows preflight");
    match &verdict {
        PreflightVerdict::Refused(refusal) => {
            assert_eq!(refusal.code, "occluded", "unexpected refusal: {refusal:?}");
            assert!(
                refusal.occluder.is_some(),
                "occluded refusal must name the occluder: {refusal:?}"
            );
        }
        PreflightVerdict::Proceed => panic!("covered Windows target was not refused"),
    }
    drop(cover);
    tokio::time::sleep(Duration::from_millis(300)).await;
    println!("[LIVE WIN] live preflight occlusion refused");

    // The session-level app allowlist must refuse the fixture before any
    // input is dispatched.
    let session = ComputerSession::new(adapter.clone() as Arc<dyn ComputerAdapter>).with_config(
        SessionConfig {
            allow_apps: AppAllowlist::new(vec!["definitely-not-the-windows-fixture".to_string()]),
            verify: false,
            ..Default::default()
        },
    );
    let roots = wait_tree(&adapter, "Press Me Changed", &state_path).await;
    let button = find_label(&roots, "Press Me Changed").expect("button for allow_apps");
    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::ElementId(button.id.clone()),
            button: MouseButton::Left,
        })
        .await
        .expect("allow_apps refusal outcome");
    assert!(!outcome.result.success, "allow_apps refusal unexpectedly succeeded");
    assert!(
        outcome.result.message.contains("allow_apps"),
        "refusal should explain allow_apps: {}",
        outcome.result.message
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        read_state(&state_path).matches("press count=").count(),
        3,
        "allow_apps refusal must not dispatch input"
    );
    println!("[LIVE WIN] session allow_apps refusal ok");

    // Checkpoint/resume with a pending held-input posture: the persisted
    // checkpoint must keep input blocked across a fresh adapter/session until
    // cleanup is confirmed, then persist the clean posture and allow actions.
    let run_store = Arc::new(RunStore::with_dir(dir.path().join("runs")));
    let checkpoint = Checkpoint::new(
        "win-live-resume",
        "windows live checkpoint resume",
        &LoopConfig::default(),
    );
    let checkpointer = Arc::new(RunCheckpointer::new(run_store.clone(), checkpoint));
    let first_session = ComputerSession::new(adapter.clone() as Arc<dyn ComputerAdapter>)
        .with_posture_sink(checkpointer.clone());
    first_session
        .record_held_input(
            Some("windows-sendinput".to_string()),
            Some(ObservationBinding::new("windows-uia").with_observation_seq(7)),
            Some("a".to_string()),
            Some("left".to_string()),
        )
        .await;
    let saved = run_store
        .load("win-live-resume")
        .await
        .expect("checkpoint after held input");
    assert!(saved.has_pending_cleanup(), "held input must be persisted: {saved:?}");
    assert!(
        saved.held_input_pending,
        "pending flag must stay in sync with held input: {saved:?}"
    );
    let held = saved.held_input.clone().expect("held input record");
    assert!(held.blocks_input());
    assert!(held.keys.iter().any(|key| key == "a"));
    assert_eq!(held.buttons.first().map(String::as_str), Some("left"));
    let resume = saved.resume_state();
    assert!(resume.held_input_pending);
    assert_eq!(resume.run_id.as_deref(), Some("win-live-resume"));

    let resumed_adapter =
        Arc::new(WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path()))));
    let resumed_session = ComputerSession::new(resumed_adapter.clone() as Arc<dyn ComputerAdapter>)
        .with_posture_sink(checkpointer.clone());
    resumed_session
        .adopt_resume_posture(saved.mutation_epoch, Some(held))
        .await;
    assert!(
        !resumed_session.input_ready().await,
        "pending held input must block the resumed session"
    );
    assert!(resumed_session.pending_cleanup().await.is_some());
    let cleanup = resumed_session.cleanup_held_input().await;
    assert!(
        matches!(cleanup, CleanupState::Completed | CleanupState::NotNeeded),
        "live Windows cleanup should confirm release: {cleanup:?}"
    );
    assert!(
        resumed_session.input_ready().await,
        "confirmed cleanup must unblock the resumed session"
    );
    let after = run_store
        .load("win-live-resume")
        .await
        .expect("checkpoint after cleanup");
    assert!(
        !after.has_pending_cleanup(),
        "cleanup must clear persisted held input: {after:?}"
    );
    assert!(!after.held_input_pending, "pending flag must clear after cleanup");
    assert_eq!(after.input_cleanup, CleanupState::Completed);

    let roots = wait_tree(&resumed_adapter, "Press Me Changed", &state_path).await;
    let resumed_button = find_label(&roots, "Press Me Changed").expect("button after resume");
    let resumed_target = resumed_adapter
        .resolve_target(&ClickTarget::ElementId(resumed_button.id.clone()))
        .await
        .expect("resolve button after resume");
    let presses_before = read_state(&state_path).matches("press count=").count();
    let resumed_press = resumed_adapter
        .perform_ax_action(&resumed_target, AxAction::Press)
        .await
        .expect("native UIA Press after resume");
    assert!(resumed_press.success, "Press after resume failed: {resumed_press:?}");
    wait_state_count(&state_path, "press count=", presses_before + 1, Duration::from_secs(3));
    println!("[LIVE WIN] session checkpoint/resume + held-input cleanup ok");

    wait_state(&state_path, "secondary_shown", Duration::from_secs(4));
    wait_window_title(&adapter, "Syscity Win Fixture Secondary", true).await;
    let activated_secondary = adapter
        .execute(DesktopAction::ActivateWindow {
            title_pattern: "Syscity Win Fixture Secondary".to_string(),
        })
        .await
        .expect("native ActivateWindow secondary");
    assert!(
        activated_secondary.success,
        "ActivateWindow secondary failed: {activated_secondary:?}"
    );
    let closed_secondary = adapter
        .execute(DesktopAction::CloseWindow {
            title_pattern: "Syscity Win Fixture Secondary".to_string(),
        })
        .await
        .expect("native CloseWindow secondary");
    assert!(closed_secondary.success, "CloseWindow secondary failed: {closed_secondary:?}");
    wait_state(&state_path, "secondary_closed", Duration::from_secs(4));
    wait_window_title(&adapter, "Syscity Win Fixture Secondary", false).await;
    println!("[LIVE WIN] secondary window activate/close ok");

    drop(fixture);
}

#[tokio::test]
#[ignore = "CI/manual live Windows qualification: needs interactive desktop and built syscity-uia-worker"]
async fn live_windows_wpf_fixture_semantic_actions() {
    let dir = tempfile::tempdir().expect("WPF fixture temp dir");
    let state_path = dir.path().join("wpf-state.log");
    let fixture = spawn_wpf_fixture(&state_path);
    wait_state(&state_path, "wpf_ready pid=", Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(400)).await;

    let adapter =
        Arc::new(WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path()))));

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Press Me", &state_path).await;
    let button = find_label(&roots, "WPF Press Me").expect("WPF Press Me button");
    let button_target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve WPF button");
    let pressed = adapter
        .perform_ax_action(&button_target, AxAction::Press)
        .await
        .expect("WPF UIA Press result");
    assert!(pressed.success, "WPF UIA Press failed: {pressed:?}");
    wait_state(&state_path, "wpf_press count=1", Duration::from_secs(3));
    println!("[LIVE WPF] UIA Press ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Input Field", &state_path).await;
    let input = find_label(&roots, "WPF Input Field").expect("WPF Input Field");
    let input_target = adapter
        .resolve_target(&ClickTarget::ElementId(input.id.clone()))
        .await
        .expect("resolve WPF input");
    let focused = adapter
        .perform_ax_action(&input_target, AxAction::Focus)
        .await
        .expect("WPF UIA Focus result");
    assert!(focused.success, "WPF UIA Focus failed: {focused:?}");
    wait_state(&state_path, "wpf_focus input", Duration::from_secs(3));
    println!("[LIVE WPF] UIA Focus ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Item One", &state_path).await;
    let item_one = find_label(&roots, "WPF Item One").expect("WPF Item One");
    let item_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_one.id.clone()))
        .await
        .expect("resolve WPF Item One");
    let selected = adapter
        .perform_ax_action(&item_one_target, AxAction::Select)
        .await
        .expect("WPF UIA Select result");
    assert!(selected.success, "WPF UIA Select failed: {selected:?}");
    assert_eq!(
        selected.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Confirmed),
        "WPF Select should be confirmed: {selected:?}"
    );

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Item Two", &state_path).await;
    let item_two = find_label(&roots, "WPF Item Two").expect("WPF Item Two");
    let item_two_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_two.id.clone()))
        .await
        .expect("resolve WPF Item Two");
    let added = adapter
        .perform_ax_action(&item_two_target, AxAction::AddToSelection)
        .await
        .expect("WPF UIA AddToSelection result");
    assert!(added.success, "WPF UIA AddToSelection failed: {added:?}");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Item One", &state_path).await;
    let item_one = find_label(&roots, "WPF Item One").expect("WPF Item One for remove");
    let item_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(item_one.id.clone()))
        .await
        .expect("resolve WPF Item One for remove");
    let removed = adapter
        .perform_ax_action(&item_one_target, AxAction::RemoveFromSelection)
        .await
        .expect("WPF UIA RemoveFromSelection result");
    assert!(removed.success, "WPF UIA RemoveFromSelection failed: {removed:?}");
    println!("[LIVE WPF] UIA selection actions ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Expand Combo", &state_path).await;
    let combo = find_label(&roots, "WPF Expand Combo").expect("WPF Expand Combo");
    let combo_target = adapter
        .resolve_target(&ClickTarget::ElementId(combo.id.clone()))
        .await
        .expect("resolve WPF Expand Combo");
    let expanded = adapter
        .perform_ax_action(&combo_target, AxAction::Expand)
        .await
        .expect("WPF UIA Expand result");
    assert!(expanded.success, "WPF UIA Expand failed: {expanded:?}");
    wait_state(&state_path, "wpf_expand opened", Duration::from_secs(3));

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Expand Combo", &state_path).await;
    let combo = find_label(&roots, "WPF Expand Combo").expect("WPF Expand Combo for collapse");
    let combo_target = adapter
        .resolve_target(&ClickTarget::ElementId(combo.id.clone()))
        .await
        .expect("resolve WPF Expand Combo for collapse");
    let collapsed = adapter
        .perform_ax_action(&combo_target, AxAction::Collapse)
        .await
        .expect("WPF UIA Collapse result");
    assert!(collapsed.success, "WPF UIA Collapse failed: {collapsed:?}");
    wait_state(&state_path, "wpf_expand collapsed", Duration::from_secs(3));
    println!("[LIVE WPF] UIA Expand/Collapse ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Range Slider", &state_path).await;
    let slider = find_label(&roots, "WPF Range Slider").expect("WPF Range Slider");
    let slider_target = adapter
        .resolve_target(&ClickTarget::ElementId(slider.id.clone()))
        .await
        .expect("resolve WPF Range Slider");
    let range_set = adapter
        .perform_ax_action(&slider_target, AxAction::SetValue { value: "60".to_string() })
        .await
        .expect("WPF UIA RangeValue SetValue result");
    assert!(range_set.success, "WPF UIA RangeValue SetValue failed: {range_set:?}");
    wait_state(&state_path, "wpf_range value=60", Duration::from_secs(3));

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Range Slider", &state_path).await;
    let slider = find_label(&roots, "WPF Range Slider").expect("WPF Range Slider for increment");
    let slider_target = adapter
        .resolve_target(&ClickTarget::ElementId(slider.id.clone()))
        .await
        .expect("resolve WPF Range Slider for increment");
    let incremented = adapter
        .perform_ax_action(&slider_target, AxAction::Increment)
        .await
        .expect("WPF UIA Increment result");
    assert!(incremented.success, "WPF UIA Increment failed: {incremented:?}");
    wait_state(&state_path, "wpf_range value=65", Duration::from_secs(3));

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Range Slider", &state_path).await;
    let slider = find_label(&roots, "WPF Range Slider").expect("WPF Range Slider for decrement");
    let slider_target = adapter
        .resolve_target(&ClickTarget::ElementId(slider.id.clone()))
        .await
        .expect("resolve WPF Range Slider for decrement");
    let decremented = adapter
        .perform_ax_action(&slider_target, AxAction::Decrement)
        .await
        .expect("WPF UIA Decrement result");
    assert!(decremented.success, "WPF UIA Decrement failed: {decremented:?}");
    wait_state_count(&state_path, "wpf_range value=60", 2, Duration::from_secs(3));
    println!("[LIVE WPF] UIA RangeValue SetValue/Increment/Decrement ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Expand Combo", &state_path).await;
    let combo = find_label(&roots, "WPF Expand Combo").expect("WPF Expand Combo for ShowMenu");
    let combo_target = adapter
        .resolve_target(&ClickTarget::ElementId(combo.id.clone()))
        .await
        .expect("resolve WPF Expand Combo for ShowMenu");
    let shown = adapter
        .perform_ax_action(&combo_target, AxAction::ShowMenu)
        .await
        .expect("WPF UIA ShowMenu refusal result");
    assert!(
        !shown.success,
        "UIA has no standard ShowMenu pattern; it must refuse rather than expand: {shown:?}"
    );
    assert!(
        shown.message.contains("show_menu"),
        "ShowMenu refusal should name the unsupported action: {}",
        shown.message
    );
    println!("[LIVE WPF] UIA ShowMenu refused explicitly ok");

    let roots = wait_tree_for(&adapter, WPF_TITLE, "WPF Scroll List", &state_path).await;
    let scroll_list = find_label(&roots, "WPF Scroll List").expect("WPF Scroll List");
    let scroll_target = adapter
        .resolve_target(&ClickTarget::ElementId(scroll_list.id.clone()))
        .await
        .expect("resolve WPF Scroll List");
    let scrolled = adapter
        .perform_ax_action(
            &scroll_target,
            AxAction::Scroll {
                direction: ScrollDirection::Down,
            },
        )
        .await
        .expect("WPF UIA Scroll result");
    assert!(scrolled.success, "WPF UIA Scroll failed: {scrolled:?}");
    println!("[LIVE WPF] UIA Scroll ok");

    drop(fixture);
}

#[tokio::test]
#[ignore = "CI/manual live Windows qualification: needs interactive desktop"]
async fn live_windows_native_frame_stream() {
    let dir = tempfile::tempdir().expect("frame stream temp dir");
    let state_path = dir.path().join("stream-state.log");
    let _fixture = spawn_fixture(&state_path);
    wait_state(&state_path, "ready pid=", Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(500)).await;

    let adapter =
        Arc::new(WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path()))));
    let mut stream = match adapter.native_frame_stream() {
        Some(stream) => stream,
        None => {
            // Hosted windows-latest has no usable D3D11/DXGI output
            // (D3D11CreateDevice fails with 0x80070057), just like the
            // forced-DXGI capture step above. The refusal is explicit and
            // deterministic; a GPU-equipped/self-hosted desktop exercises the
            // full stream below.
            println!(
                "[LIVE WIN] native DXGI frame stream explicitly unavailable on this host; \
                 skipping stream assertions"
            );
            return;
        }
    };
    let first = tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("timed out waiting for the first native frame")
        .expect("native frame stream closed before the first frame");
    assert!(first.width > 0 && first.height > 0, "{first:?}");
    println!("[LIVE WIN] native frame stream first frame {}x{}", first.width, first.height);

    let cover_state = dir.path().join("stream-cover.log");
    let _cover = spawn_cover_fixture(&cover_state);
    wait_state(&cover_state, "cover_ready pid=", Duration::from_secs(30));

    let changed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match stream.recv().await {
                Some(frame) if frame.base64 != first.base64 => break Some(frame),
                Some(_) => continue,
                None => break None,
            }
        }
    })
    .await
    .expect("timed out waiting for a changed frame from the native stream")
    .expect("native frame stream closed before a changed frame");
    assert_ne!(changed.base64, first.base64);
    println!("[LIVE WIN] native frame stream delivered changed frame");
}

#[tokio::test]
#[ignore = "CI/manual live Windows qualification: needs interactive desktop"]
async fn live_windows_forced_capture_backend_selection() {
    let forced = std::env::var("SYSCITY_WINDOWS_CAPTURE")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    let dir = tempfile::tempdir().expect("capture temp dir");
    let adapter = WindowsComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path())));
    let result = adapter
        .execute(DesktopAction::Screenshot { region: None })
        .await;

    let backend_of = |result: &syscity_computer::ActionResult| {
        result
            .data
            .as_ref()
            .and_then(|data| data.get("capture_backend"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };

    match forced.as_deref() {
        Some("gdi") => {
            let result = result.expect("forced gdi capture must succeed");
            assert!(result.success, "forced gdi capture failed: {result:?}");
            assert_eq!(backend_of(&result).as_deref(), Some("gdi"));
            println!("[LIVE WIN] forced capture backend gdi ok");
        }
        Some(expected @ ("dxgi" | "wgc")) => {
            match result {
                Ok(result) => {
                    assert!(result.success, "forced {expected} capture failed: {result:?}");
                    assert_eq!(
                        backend_of(&result).as_deref(),
                        Some(expected),
                        "forced {expected} silently used another backend"
                    );
                    println!("[LIVE WIN] forced capture backend {expected} ok");
                }
                Err(error) => {
                    let message = error.to_string().to_lowercase();
                    assert!(
                        message.contains("capture") || message.contains(expected),
                        "forced {expected} failed with an unexpected error: {message}"
                    );
                    println!("[LIVE WIN] forced capture backend {expected} refused explicitly: {message}");
                }
            }
        }
        None => {
            let result = result.expect("default capture must succeed");
            assert!(result.success, "default capture failed: {result:?}");
            let backend = backend_of(&result).expect("capture_backend metadata");
            assert!(
                matches!(backend.as_str(), "wgc" | "dxgi" | "gdi"),
                "unexpected default capture backend: {backend}"
            );
            println!("[LIVE WIN] default capture backend {backend} ok");
        }
        Some(other) => panic!("unexpected SYSCITY_WINDOWS_CAPTURE value: {other}"),
    }
}
