//! Live Linux qualification probes.
//!
//! These tests touch a real display server only when the host provides one.
//! Every missing prerequisite is reported loudly with `eprintln!("SKIP ...")`
//! and the test returns early; a green run on a headless host is therefore
//! accompanied by the reason it did not qualify the real stack. Fake-backed
//! unit tests in `src/platform_linux` cover the full protocol/state matrix on
//! every host.
//!
//! CI sets `SYSCITY_REQUIRE_LIVE_X11=1` and
//! `SYSCITY_REQUIRE_LIVE_ATSPI=1` in the Linux live qualification job so a
//! missing Xvfb/AT-SPI prerequisite fails instead of turning green with a skip.
//! Wayland qualification uses `SYSCITY_REQUIRE_LIVE_WAYLAND=1` on a Wayland
//! host.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use syscity_computer::backend::NativePlatformBackend;
use syscity_computer::headless::{HeadlessComputerAdapter, HeadlessOptions};
use syscity_computer::platform_linux::atspi::shared_service;
use syscity_computer::platform_linux::atspi_worker::AtspiEnvironment;
use syscity_computer::platform_linux::preflight::ObservationTracker;
use syscity_computer::platform_linux::wayland;
use syscity_computer::platform_linux::x11_native::{LinuxNativeBackend, BACKEND_X11_NATIVE};
use syscity_computer::platform_linux::X11ComputerAdapter;
use syscity_computer::{
    ActionEffect, AxAction, ClickTarget, ComputerAdapter, DeliveryMode, DesktopAction,
    HitTestResult, IsolationTarget, MouseButton, Point, PreflightRequest, PreflightVerdict, Rung,
    ScrollDirection, UiElement,
};

fn command_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

fn live_required(flag: &str) -> bool {
    std::env::var(flag)
        .map(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
}

/// Report a missing live prerequisite loudly, or fail when this suite is the
/// CI/deployment qualification gate for that subsystem.
fn skip_live(flag: &str, reason: String) {
    if live_required(flag) {
        panic!("LIVE QUALIFICATION FAILED ({flag}): {reason}");
    }
    eprintln!("SKIP {reason}");
}

/// Kill and reap an Xvfb process even if an assertion unwinds.
struct XvfbGuard(Child);

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("failed to kill Xvfb: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("failed to reap Xvfb: {error}");
        }
    }
}

fn first_free_display() -> Option<u32> {
    (90..190).find(|n| !PathBuf::from(format!("/tmp/.X11-unix/X{n}")).exists())
}

fn start_xvfb() -> Result<(u32, XvfbGuard), String> {
    if !cfg!(target_os = "linux") {
        return Err(format!(
            "Xvfb live test: host is {}, not Linux; X11/XTest/RandR live qualification needs a \
             Linux display server",
            std::env::consts::OS
        ));
    }
    if !command_on_path("Xvfb") {
        return Err("Xvfb live test: `Xvfb` is not on PATH. Install xvfb to qualify native X11 \
                    geometry, capture, cursor, and XTest on a virtual display"
            .to_string());
    }
    let number = first_free_display()
        .ok_or_else(|| "Xvfb live test: no free X display in 90..190".to_string())?;
    let child = Command::new("Xvfb")
        .arg(format!(":{number}"))
        .args([
            "-screen",
            "0",
            "640x480x24",
            "+extension",
            "RANDR",
            "-ac",
            "-nolisten",
            "tcp",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Xvfb live test: failed to spawn Xvfb: {error}"))?;
    Ok((number, XvfbGuard(child)))
}

#[test]
fn live_x11_probe_observes_geometry_and_binding_when_a_display_is_available() {
    if std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_none()
    {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            "live X11 observation test: DISPLAY is not set. Run inside an X11 session or start \
             Xvfb and export DISPLAY=:<n>."
                .to_string(),
        );
        return;
    }
    let backend = LinuxNativeBackend::connect();
    let diagnostics = backend.diagnostics();
    if !backend.is_available() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!(
                "live X11 observation test: DISPLAY is set but the native X11 connection failed: \
                 {}",
                diagnostics
                    .error
                    .as_deref()
                    .unwrap_or("no diagnostic reason reported")
            ),
        );
        return;
    }
    if !diagnostics.randr {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            "live X11 geometry assertion: the X server did not advertise RandR; \
             observation/input remain unqualified on this server"
                .to_string(),
        );
        return;
    }
    assert!(backend.session_generation() > 0);
    let geometry = backend
        .display_geometry()
        .expect("native RandR geometry on a live X11 display");
    assert!(!geometry.is_empty(), "live X11 geometry must not be empty");
    let observation = backend.observe();
    assert!(
        observation.error.is_none(),
        "live X11 observation failed: {:?}",
        observation.error
    );
    assert_eq!(observation.backend, BACKEND_X11_NATIVE);
    let tracker = ObservationTracker::new();
    let binding = backend.binding(None, &tracker);
    assert_eq!(binding.backend.as_deref(), Some(BACKEND_X11_NATIVE));
    assert_eq!(binding.session_generation, Some(backend.session_generation()));
    assert!(
        observation.coordinate_space_known,
        "live X11 observation should expose a coordinate space"
    );
    // Read-only hit-test must return a real verdict (never panic or invent an
    // occluder).
    let point = geometry
        .primary()
        .map(|d| syscity_computer::Point::new(d.x.max(0), d.y.max(0)))
        .unwrap_or(syscity_computer::Point::new(0, 0));
    match backend.hit_test(point, None) {
        HitTestResult::InterceptedBy(occluder) => {
            assert!(!occluder.role.is_empty(), "live occluder must name a role");
        }
        HitTestResult::ReachesTarget | HitTestResult::Unknown => {}
    }
}

#[tokio::test]
async fn live_xvfb_native_adapter_captures_and_exposes_geometry() {
    let (number, _guard) = match start_xvfb() {
        Ok(started) => started,
        Err(reason) => {
            skip_live("SYSCITY_REQUIRE_LIVE_X11", format!("live {reason}"));
            return;
        }
    };
    let display = format!(":{number}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut native = LinuxNativeBackend::connect_fixed_display(&display, 640, 480);
    while !native.is_available() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        native = LinuxNativeBackend::connect_fixed_display(&display, 640, 480);
    }
    if !native.is_available() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!(
                "Xvfb live test: Xvfb started on {display} but the native X11 backend could not \
                 connect or probe extensions: {}",
                native
                    .diagnostics()
                    .error
                    .as_deref()
                    .unwrap_or("no diagnostic reason reported")
            ),
        );
        return;
    }
    let workspace = tempfile::tempdir().expect("temp workspaces");
    let adapter = X11ComputerAdapter::with_native(
        Arc::new(NativePlatformBackend::new(workspace.path())),
        Arc::new(native),
        Arc::new(ObservationTracker::new()),
    );
    assert!(adapter.native_is_available());
    let geometry = adapter
        .display_geometry()
        .await
        .expect("Xvfb native geometry");
    assert!(!geometry.is_empty());
    assert_eq!(geometry.primary().map(|d| (d.width, d.height)), Some((640, 480)));

    let screenshot = adapter
        .screenshot(None)
        .await
        .expect("native Xvfb capture should not fall through to missing legacy tools");
    assert_eq!((screenshot.width, screenshot.height), (640, 480));
    assert!(!screenshot.base64.is_empty());
    assert!(adapter.observation_binding().is_some());
    assert_eq!(adapter.mutation_epoch(), 0);
    assert!(adapter.input_ready());

    // XTest pointer movement must reach the live X server and read back from
    // a separate connection; this is the live half of the input ledger tests.
    let probe = LinuxNativeBackend::connect_fixed_display(&display, 640, 480);
    let moved = adapter
        .execute(DesktopAction::PointerMove { to: Point::new(123, 234) })
        .await
        .expect("live XTest pointer move");
    assert!(moved.success, "live XTest pointer move failed: {moved:?}");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut pointer = probe.pointer_position();
    while !matches!(&pointer, Ok(Some(point)) if *point == Point::new(123, 234))
        && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
        pointer = probe.pointer_position();
    }
    assert_eq!(
        pointer,
        Ok(Some(Point::new(123, 234))),
        "XTest pointer move must be observable through XQueryPointer"
    );

    // A harmless wait action still runs through the same adapter without
    // touching the desktop. Mutating actions require a real target and are
    // covered by the fake XTest inventory tests.
    let waited = adapter
        .execute(DesktopAction::Wait { milliseconds: 1 })
        .await
        .expect("live Xvfb adapter wait");
    assert!(waited.success);

    // The headless adapter must apply configured display/size/depth rather
    // than its old fixed 1920x1080 defaults. Use another free display while
    // the first Xvfb remains owned by the guard above.
    let configured_number = first_free_display()
        .filter(|candidate| *candidate != number)
        .expect("a second free X display for the headless option test");
    let configured = HeadlessOptions {
        display: Some(configured_number as u16),
        width: 800,
        height: 600,
        depth: 24,
    };
    let headless = HeadlessComputerAdapter::with_xvfb_options(configured).await;
    assert!(
        PathBuf::from(format!("/tmp/.X11-unix/X{configured_number}")).exists(),
        "headless adapter must start Xvfb on the configured display :{configured_number}"
    );
    assert_eq!(headless.isolation_target(), IsolationTarget::HeadlessXvfb);
    let headless_shot = headless
        .screenshot(None)
        .await
        .expect("configured headless Xvfb must honor width/height/display");
    assert_eq!((headless_shot.width, headless_shot.height), (800, 600));
    let headless_geometry = headless
        .display_geometry()
        .await
        .expect("headless Xvfb geometry");
    assert_eq!(headless_geometry.primary().map(|d| (d.width, d.height)), Some((800, 600)));
}

#[test]
fn live_wayland_probe_reports_honest_capabilities_when_available() {
    let caps = wayland::probe();
    if !caps
        .session_type
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("wayland"))
        && caps.wayland_display.is_none()
    {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_WAYLAND",
            "live Wayland probe test: not a Wayland session (WAYLAND_DISPLAY/\
             XDG_SESSION_TYPE=wayland absent). Run inside GNOME/KDE/Sway Wayland to \
             qualify the live capability report."
                .to_string(),
        );
        return;
    }
    assert!(!caps.window_management.available);
    assert!(!caps.window_enumeration.available);
    assert!(!caps.native_geometry.available);
    assert!(!caps.active_app.available);
    assert!(!caps.hit_test.available);
    assert!(!caps.observation_provider().available);
    for capability in [
        &caps.screenshot,
        &caps.pointer,
        &caps.keyboard,
        &caps.type_text,
        &caps.clipboard_read,
        &caps.clipboard_write,
    ] {
        if capability.available {
            assert!(capability.backend.is_some());
            assert!(capability.reason.is_none());
        } else {
            assert!(capability.reason.is_some(), "unavailable Wayland capability must say why");
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_wayland_native_wlroots_capture_and_pointer() {
    use base64::Engine as _;
    use syscity_computer::platform_linux::WaylandComputerAdapter;

    let caps = wayland::probe();
    let has_display = caps
        .wayland_display
        .as_deref()
        .is_some_and(|display| !display.trim().is_empty());
    if !has_display {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_WAYLAND",
            "live wlroots Wayland test: WAYLAND_DISPLAY is not set. Run under Sway or another              wlroots compositor that advertises wlr-screencopy and wlr-virtual-pointer."
                .to_string(),
        );
        return;
    }
    if caps.screenshot.backend.as_deref() != Some("wlr-screencopy-native")
        || caps.pointer.backend.as_deref() != Some("wlr-virtual-pointer")
    {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_WAYLAND",
            format!(
                "live wlroots Wayland test: compositor did not advertise the native wlroots                  protocols ({})",
                caps.diagnostics()
            ),
        );
        return;
    }

    let dir = tempfile::tempdir().expect("Wayland live temp dir");
    let adapter = WaylandComputerAdapter::new(Arc::new(NativePlatformBackend::new(dir.path())));
    // Map a real Wayland client before capturing: a headless compositor with
    // no committed window may have produced no output frame yet, which would
    // leave wlr-screencopy waiting for damage.
    let state_dir = tempfile::tempdir().expect("Wayland fixture state dir");
    let state_path = state_dir.path().join("wayland-gtk.log");
    let _fixture = spawn_gtk_wayland_fixture(&state_path);
    wait_state(&state_path, "ready covered=false", Duration::from_secs(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    let (x, y, width, height) = loop {
        if let Some(origin) = last_drag_origin(&read_state(&state_path)) {
            break origin;
        }
        if Instant::now() >= deadline {
            panic!(
                "Wayland GTK fixture did not report its drag geometry; state={:?}",
                read_state(&state_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(width > 8 && height > 8, "unexpected drag area {width}x{height}");
    let (window_x, window_y) = last_window_origin(&read_state(&state_path)).unwrap_or((0, 0));
    let center = Point::new(window_x + x + (width / 2) as i32, window_y + y + (height / 2) as i32);

    let shot = adapter
        .screenshot(None)
        .await
        .expect("native wlroots screencopy");
    assert!(shot.width > 0 && shot.height > 0, "{shot:?}");
    let png = base64::engine::general_purpose::STANDARD
        .decode(&shot.base64)
        .expect("native screenshot base64");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "native screenshot must be PNG");
    println!("[LIVE WAYLAND] native screencopy {}x{}", shot.width, shot.height);

    let region = adapter
        .screenshot(Some(syscity_computer::Rect::new(0, 0, 32, 24)))
        .await
        .expect("native wlroots screencopy region");
    assert_eq!((region.width, region.height), (32, 24));

    let moved = adapter
        .execute(DesktopAction::PointerMove { to: Point::new(20, 20) })
        .await
        .expect("native virtual pointer move");
    assert!(moved.success, "native virtual pointer move failed: {moved:?}");
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(Point::new(20, 20)),
            button: MouseButton::Left,
        })
        .await
        .expect("native virtual pointer click");
    assert!(clicked.success, "native virtual pointer click failed: {clicked:?}");
    let scrolled = adapter
        .execute(DesktopAction::Scroll {
            target: ClickTarget::Coordinate(Point::new(20, 20)),
            direction: ScrollDirection::Down,
            amount: 1,
        })
        .await
        .expect("native virtual pointer scroll");
    assert!(scrolled.success, "native virtual pointer scroll failed: {scrolled:?}");
    println!("[LIVE WAYLAND] native virtual pointer move/click/scroll ok");

    let observable_click = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(center),
            button: MouseButton::Left,
        })
        .await
        .expect("native Wayland click GTK fixture");
    assert!(observable_click.success, "native Wayland click failed: {observable_click:?}");
    wait_state(&state_path, "mouse_down", Duration::from_secs(3));
    wait_state(&state_path, "mouse_up", Duration::from_secs(3));

    let observable_drag = adapter
        .execute(DesktopAction::Drag {
            from: ClickTarget::Coordinate(center),
            to: ClickTarget::Coordinate(Point::new(center.x + 40, center.y + 10)),
        })
        .await
        .expect("native Wayland drag GTK fixture");
    assert!(observable_drag.success, "native Wayland drag failed: {observable_drag:?}");
    wait_state(&state_path, "mouse_dragged", Duration::from_secs(3));

    let observable_scroll = adapter
        .execute(DesktopAction::Scroll {
            target: ClickTarget::Coordinate(center),
            direction: ScrollDirection::Down,
            amount: 1,
        })
        .await
        .expect("native Wayland scroll GTK fixture");
    assert!(observable_scroll.success, "native Wayland scroll failed: {observable_scroll:?}");
    wait_state(&state_path, "scroll direction=", Duration::from_secs(3));
    println!("[LIVE WAYLAND] observable native GTK pointer click/drag/scroll ok");
}

/// Live multi-toolkit isolation: GTK and Qt fixtures run at the same time and
/// each PID-scoped read/action reaches only its own application tree.
#[tokio::test]
async fn live_linux_multi_app_atspi_isolation() {
    if !cfg!(target_os = "linux") {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!("multi-app AT-SPI live test needs Linux, host is {}", std::env::consts::OS),
        );
        return;
    }
    if std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_none()
    {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            "multi-app AT-SPI test: DISPLAY is not set".to_string(),
        );
        return;
    }
    let atspi_problems = AtspiEnvironment::from_env().problems();
    if !atspi_problems.is_empty() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_ATSPI",
            format!("multi-app AT-SPI prerequisites missing: {}", atspi_problems.join("; ")),
        );
        return;
    }
    if !command_on_path("python3") || !python_has_qt() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_QT",
            "multi-app AT-SPI test: python3 cannot import PyQt5/PyQt6".to_string(),
        );
        return;
    }
    let native = LinuxNativeBackend::connect();
    if !native.is_available() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!(
                "multi-app AT-SPI test: native X11 backend unavailable: {}",
                native
                    .diagnostics()
                    .error
                    .as_deref()
                    .unwrap_or("no reason reported")
            ),
        );
        return;
    }
    let workspace = tempfile::tempdir().expect("multi-app adapter workspace");
    let adapter = X11ComputerAdapter::with_native(
        Arc::new(NativePlatformBackend::new(workspace.path())),
        Arc::new(native),
        Arc::new(ObservationTracker::new()),
    );
    let state_dir = tempfile::tempdir().expect("multi-app state dir");
    let gtk_state = state_dir.path().join("gtk.log");
    let qt_state = state_dir.path().join("qt.log");
    let gtk_fixture = spawn_gtk_fixture(&gtk_state, false);
    let qt_fixture = spawn_qt_fixture(&qt_state);
    let gtk_pid = gtk_fixture.0.id().to_string();
    let qt_pid = qt_fixture.0.id().to_string();
    wait_state(&gtk_state, "ready covered=false", Duration::from_secs(10));
    wait_state(&qt_state, "ready pid=", Duration::from_secs(10));
    let (_, _, worker_ready) = restart_shared_atspi_worker();
    assert!(worker_ready, "replacement AT-SPI worker did not become ready");

    let gtk_selectors = [gtk_pid.clone()];
    let qt_selectors = [qt_pid.clone(), "SyscityQtFixture".to_string()];
    let gtk_tree = wait_app_label(&adapter, &gtk_selectors, "Press Me", &gtk_state).await;
    assert!(find_label(&gtk_tree, "Press Me").is_some());
    assert!(
        find_label(&gtk_tree, "Qt Press Me").is_none(),
        "GTK root leaked Qt controls: {}",
        describe_tree(&gtk_tree, 0)
    );
    let qt_tree = wait_app_label(&adapter, &qt_selectors, "Qt Press Me", &qt_state).await;
    assert!(find_label(&qt_tree, "Qt Press Me").is_some());
    assert!(
        find_label(&qt_tree, "Press Me").is_none(),
        "Qt root leaked GTK controls: {}",
        describe_tree(&qt_tree, 0)
    );

    let qt_button = find_label(&qt_tree, "Qt Press Me").expect("Qt button");
    let qt_target = adapter
        .resolve_target(&ClickTarget::ElementId(qt_button.id.clone()))
        .await
        .expect("resolve Qt button in multi-app tree");
    let qt_pressed = adapter
        .perform_ax_action(&qt_target, AxAction::Press)
        .await
        .expect("Qt AT-SPI Press in multi-app test");
    assert!(qt_pressed.success, "Qt Press failed: {qt_pressed:?}");
    wait_state(&qt_state, "qt_press count=1", Duration::from_secs(3));
    assert!(
        !gtk_state.exists() || !read_state(&gtk_state).contains("press count="),
        "Qt action must not reach the GTK application"
    );

    let gtk_tree = wait_app_label(&adapter, &gtk_selectors, "Press Me", &gtk_state).await;
    let gtk_button = find_label(&gtk_tree, "Press Me").expect("GTK button");
    let gtk_target = adapter
        .resolve_target(&ClickTarget::ElementId(gtk_button.id.clone()))
        .await
        .expect("resolve GTK button in multi-app tree");
    let gtk_pressed = adapter
        .perform_ax_action(&gtk_target, AxAction::Press)
        .await
        .expect("GTK AT-SPI Press in multi-app test");
    assert!(gtk_pressed.success, "GTK Press failed: {gtk_pressed:?}");
    wait_state(&gtk_state, "press count=1", Duration::from_secs(3));
    assert!(
        !read_state(&qt_state).contains("qt_press count=2"),
        "GTK action must not reach the Qt application"
    );
    println!("[LIVE LINUX] multi-app GTK/Qt AT-SPI isolation ok");
}

#[test]
fn live_atspi_worker_handshakes_or_reports_skip_reason() {
    let env = syscity_computer::platform_linux::atspi_worker::AtspiEnvironment::from_env();
    let problems = env.problems();
    if !problems.is_empty() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_ATSPI",
            format!("live AT-SPI worker test: missing prerequisites: {}", problems.join("; ")),
        );
        return;
    }
    let service = shared_service();
    let readiness = service.readiness();
    if !readiness.ready {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_ATSPI",
            format!(
                "live AT-SPI worker test: worker is not ready: {}",
                if readiness.reasons.is_empty() {
                    "no reason reported".to_string()
                } else {
                    readiness.reasons.join("; ")
                }
            ),
        );
        return;
    }
    assert!(service.generation() > 0);
    assert!(readiness.worker_slot > 0);
    assert!(readiness.registry_children.is_some());
}

const GTK_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/gtk_fixture.py");
const QT_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/qt_fixture.py");

struct FixtureProcess(Child);

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("failed to kill GTK fixture: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("failed to reap GTK fixture: {error}");
        }
    }
}

fn python_has_gtk() -> bool {
    Command::new("python3")
        .args([
            "-c",
            "import gi; gi.require_version('Gtk', '3.0'); from gi.repository import Gtk, Gdk",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn python_has_qt() -> bool {
    Command::new("python3")
        .args([
            "-c",
            "try:\n    from PyQt6 import QtWidgets\nexcept ImportError:\n    from PyQt5 import QtWidgets",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn spawn_qt_fixture(state: &Path) -> FixtureProcess {
    let mut command = Command::new("python3");
    command
        .arg(QT_FIXTURE)
        .arg("--state")
        .arg(state)
        .env_remove("NO_AT_BRIDGE")
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
        .env("QT_ACCESSIBILITY", "1")
        .env("QT_LOGGING_RULES", "qt.accessibility*=true")
        .env("GNOME_ACCESSIBILITY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    FixtureProcess(command.spawn().expect("spawn Qt fixture"))
}

fn spawn_gtk_fixture(state: &Path, cover: bool) -> FixtureProcess {
    let mut command = Command::new("python3");
    command
        .arg(GTK_FIXTURE)
        .arg("--state")
        .arg(state)
        .env_remove("NO_AT_BRIDGE")
        .env("GNOME_ACCESSIBILITY", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if cover {
        command.arg("--cover");
    }
    FixtureProcess(command.spawn().expect("spawn GTK fixture"))
}

#[cfg(target_os = "linux")]
fn spawn_gtk_wayland_fixture(state: &Path) -> FixtureProcess {
    let mut command = Command::new("python3");
    command
        .arg(GTK_FIXTURE)
        .arg("--state")
        .arg(state)
        .arg("--undecorated")
        .env("GDK_BACKEND", "wayland")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    FixtureProcess(command.spawn().expect("spawn Wayland GTK fixture"))
}

#[cfg(target_os = "linux")]
fn last_drag_origin(state: &str) -> Option<(i32, i32, u32, u32)> {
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

#[cfg(target_os = "linux")]
fn last_window_origin(state: &str) -> Option<(i32, i32)> {
    state.lines().rev().find_map(|line| {
        let rest = line.strip_prefix("window_origin ")?;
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

fn has_truncated(roots: &[UiElement]) -> bool {
    roots
        .iter()
        .any(|element| element.truncated || has_truncated(&element.children))
}

async fn wait_app_label(
    adapter: &X11ComputerAdapter,
    selectors: &[String],
    label: &str,
    state_path: &Path,
) -> Vec<UiElement> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut errors: Vec<String> = Vec::new();
    loop {
        for selector in selectors {
            match adapter.read_ui_tree(Some(selector)).await {
                Ok(roots) if find_label(&roots, label).is_some() => return roots,
                Ok(roots) => {
                    errors.push(format!("{selector}: label missing: {}", describe_tree(&roots, 0)))
                }
                Err(error) => errors.push(format!("{selector}: {error}")),
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "fixture tree/label {label:?} did not appear: {}; state={:?}",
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

#[cfg(target_os = "linux")]
fn restart_shared_atspi_worker() -> (u64, u64, bool) {
    use syscity_computer::platform_linux::atspi_worker::ProcessWorkerTransport;

    let before = shared_service().generation();
    let transport = ProcessWorkerTransport::spawn().expect("spawn replacement AT-SPI worker");
    let readiness = shared_service().restart(Box::new(transport));
    let after = shared_service().generation();
    (before, after, readiness.ready)
}

#[cfg(not(target_os = "linux"))]
fn restart_shared_atspi_worker() -> (u64, u64, bool) {
    unreachable!("AT-SPI worker restart is only called on Linux")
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

fn describe_tree(roots: &[UiElement], depth: usize) -> String {
    if depth > 3 {
        return "...".to_string();
    }
    roots
        .iter()
        .map(|element| {
            let mut out = format!(
                "{}{}{}",
                "  ".repeat(depth),
                element.role,
                element
                    .label
                    .as_deref()
                    .map(|label| format!(" {label:?}"))
                    .unwrap_or_default()
            );
            if !element.children.is_empty() {
                out.push_str(&format!(" [{}]", describe_tree(&element.children, depth + 1)));
            }
            out
        })
        .collect::<Vec<_>>()
        .join("; ")
}

async fn wait_fixture_label(
    adapter: &X11ComputerAdapter,
    pid: &str,
    label: &str,
    state_path: &Path,
) -> Vec<UiElement> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut errors: Vec<String> = Vec::new();
    loop {
        match adapter.read_ui_tree(Some(pid)).await {
            Ok(roots) if find_label(&roots, label).is_some() => return roots,
            Ok(roots) => {
                errors.push(format!("label {label:?} not in tree: {}", describe_tree(&roots, 0)))
            }
            Err(error) => errors.push(error.to_string()),
        }
        if Instant::now() >= deadline {
            panic!(
                "GTK fixture tree/label {label:?} did not appear: {}; state={:?}",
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

/// Live GTK3 fixture qualification: real XTest input and AT-SPI semantic
/// actions on controlled controls, plus multi-process occlusion refusal.
#[tokio::test]
async fn live_gtk_fixture_actions_atspi_and_occlusion() {
    if !cfg!(target_os = "linux") {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!("GTK fixture live test needs Linux, host is {}", std::env::consts::OS),
        );
        return;
    }
    if std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_none()
    {
        skip_live("SYSCITY_REQUIRE_LIVE_X11", "GTK fixture test: DISPLAY is not set".to_string());
        return;
    }
    let atspi_env = AtspiEnvironment::from_env();
    let atspi_problems = atspi_env.problems();
    if !atspi_problems.is_empty() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_ATSPI",
            format!(
                "GTK fixture test: AT-SPI prerequisites missing: {}",
                atspi_problems.join("; ")
            ),
        );
        return;
    }
    if !command_on_path("python3") || !python_has_gtk() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            "GTK fixture test: python3 cannot import gi/Gtk 3.0".to_string(),
        );
        return;
    }
    let native = LinuxNativeBackend::connect();
    if !native.is_available() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!(
                "GTK fixture test: native X11 backend unavailable: {}",
                native
                    .diagnostics()
                    .error
                    .as_deref()
                    .unwrap_or("no reason reported")
            ),
        );
        return;
    }
    let workspace = tempfile::tempdir().expect("fixture adapter workspace");
    let adapter = X11ComputerAdapter::with_native(
        Arc::new(NativePlatformBackend::new(workspace.path())),
        Arc::new(native),
        Arc::new(ObservationTracker::new()),
    );

    // ── Clear fixture: AXPress, protected refusal, XTest click/type/drag ──
    let state_dir = tempfile::tempdir().expect("fixture state dir");
    let state_path = state_dir.path().join("target.log");
    let target = spawn_gtk_fixture(&state_path, false);
    let target_pid = target.0.id().to_string();
    wait_state(&state_path, "ready covered=false", Duration::from_secs(5));
    let roots = wait_fixture_label(&adapter, &target_pid, "Press Me", &state_path).await;

    let button = find_label(&roots, "Press Me").expect("Press Me button");
    let ax_target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve AT-SPI button target");
    let pressed = adapter
        .perform_ax_action(&ax_target, AxAction::Press)
        .await
        .expect("AT-SPI Press result");
    assert!(pressed.success, "AT-SPI Press failed: {pressed:?}");
    wait_state(&state_path, "press count=1", Duration::from_secs(2));
    println!("[LIVE GTK] AT-SPI Press ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Input Field", &state_path).await;
    let input_field = find_label(&roots, "Input Field").expect("Input Field for focus");
    let focus_target = adapter
        .resolve_target(&ClickTarget::ElementId(input_field.id.clone()))
        .await
        .expect("resolve AT-SPI focus target");
    let focused = adapter
        .perform_ax_action(&focus_target, AxAction::Focus)
        .await
        .expect("AT-SPI Focus result");
    assert!(focused.success, "AT-SPI Focus failed: {focused:?}");
    wait_state(&state_path, "focus input", Duration::from_secs(2));
    println!("[LIVE GTK] AT-SPI Focus ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Deep Press", &state_path).await;
    let deep_button = find_label(&roots, "Deep Press").expect("Deep Press button");
    let deep_target = adapter
        .resolve_target(&ClickTarget::ElementId(deep_button.id.clone()))
        .await
        .expect("resolve deep AT-SPI button");
    let deep_pressed = adapter
        .perform_ax_action(&deep_target, AxAction::Press)
        .await
        .expect("AT-SPI deep Press result");
    assert!(deep_pressed.success, "AT-SPI deep Press failed: {deep_pressed:?}");
    wait_state(&state_path, "deep press", Duration::from_secs(2));
    println!("[LIVE GTK] deep tree readback/Press ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Deep Truncated Tree", &state_path).await;
    assert!(
        has_truncated(&roots),
        "bounded AT-SPI tree must mark the depth cut: {}",
        describe_tree(&roots, 0)
    );
    assert!(
        find_label(&roots, "Too Deep").is_none(),
        "bounded AT-SPI tree must not include nodes below max_depth: {}",
        describe_tree(&roots, 0)
    );
    println!("[LIVE GTK] bounded depth truncation marking ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Select One", &state_path).await;
    let select_one = find_label(&roots, "Select One").expect("Select One row");
    let select_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(select_one.id.clone()))
        .await
        .expect("resolve Select One row");
    let selected = adapter
        .perform_ax_action(&select_one_target, AxAction::Select)
        .await
        .expect("AT-SPI Select result");
    assert!(selected.success, "AT-SPI Select failed: {selected:?}");

    let roots = wait_fixture_label(&adapter, &target_pid, "Select Two", &state_path).await;
    let select_two = find_label(&roots, "Select Two").expect("Select Two row");
    let select_two_target = adapter
        .resolve_target(&ClickTarget::ElementId(select_two.id.clone()))
        .await
        .expect("resolve Select Two row");
    let added = adapter
        .perform_ax_action(&select_two_target, AxAction::AddToSelection)
        .await
        .expect("AT-SPI AddToSelection result");
    assert!(added.success, "AT-SPI AddToSelection failed: {added:?}");

    let roots = wait_fixture_label(&adapter, &target_pid, "Select One", &state_path).await;
    let select_one = find_label(&roots, "Select One").expect("Select One row for remove");
    let select_one_target = adapter
        .resolve_target(&ClickTarget::ElementId(select_one.id.clone()))
        .await
        .expect("resolve Select One row for remove");
    let removed = adapter
        .perform_ax_action(&select_one_target, AxAction::RemoveFromSelection)
        .await
        .expect("AT-SPI RemoveFromSelection result");
    assert!(removed.success, "AT-SPI RemoveFromSelection failed: {removed:?}");
    println!("[LIVE GTK] AT-SPI selection actions ok");

    let password = find_protected(&roots).expect("protected password entry in AT-SPI tree");
    let password_target = adapter
        .resolve_target(&ClickTarget::ElementId(password.id.clone()))
        .await
        .expect("resolve protected target");
    let refused = adapter
        .perform_ax_action(&password_target, AxAction::SetValue { value: "hacked".to_string() })
        .await
        .expect("protected refusal result");
    assert!(!refused.success, "protected SetValue unexpectedly succeeded");
    assert_eq!(
        refused.evidence.as_ref().map(|e| e.effect),
        Some(ActionEffect::Refused),
        "protected refusal must carry Refused evidence: {refused:?}"
    );
    assert!(
        !read_state(&state_path).contains("password_changed"),
        "protected SetValue changed the GTK password field: {:?}",
        read_state(&state_path)
    );
    println!("[LIVE GTK] protected control refused");

    let roots = wait_fixture_label(&adapter, &target_pid, "Toggle Option", &state_path).await;
    let toggle = find_label(&roots, "Toggle Option").expect("Toggle Option check box");
    let toggle_target = adapter
        .resolve_target(&ClickTarget::ElementId(toggle.id.clone()))
        .await
        .expect("resolve AT-SPI toggle target");
    let toggled = adapter
        .perform_ax_action(&toggle_target, AxAction::Toggle)
        .await
        .expect("AT-SPI Toggle result");
    assert!(toggled.success, "AT-SPI Toggle failed: {toggled:?}");
    wait_state(&state_path, "toggle active=true", Duration::from_secs(2));
    println!("[LIVE GTK] AT-SPI Toggle ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Input Field", &state_path).await;
    let input_field = find_label(&roots, "Input Field").expect("Input Field entry");
    let input_target = adapter
        .resolve_target(&ClickTarget::ElementId(input_field.id.clone()))
        .await
        .expect("resolve AT-SPI input target");
    let set_value = adapter
        .perform_ax_action(&input_target, AxAction::SetValue { value: "semantic".to_string() })
        .await
        .expect("AT-SPI SetValue result");
    assert!(set_value.success, "AT-SPI SetValue failed: {set_value:?}");
    wait_state(&state_path, "text=semantic", Duration::from_secs(2));
    println!("[LIVE GTK] AT-SPI SetValue ok");

    let rename = find_label(&roots, "Rename Target").expect("Rename Target button");
    let rename_center = rename.center().expect("rename center");
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(rename_center),
            button: MouseButton::Left,
        })
        .await
        .expect("XTest click Rename Target");
    assert!(clicked.success, "rename click failed: {clicked:?}");
    wait_state(&state_path, "rename label=Press Me Changed", Duration::from_secs(2));
    println!("[LIVE GTK] XTest click ok");

    let roots = wait_fixture_label(&adapter, &target_pid, "Press Me Changed", &state_path).await;
    let renamed = find_label(&roots, "Press Me Changed").expect("renamed button");
    let renamed_center = renamed.center().expect("renamed button center");
    let clicked = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(renamed_center),
            button: MouseButton::Left,
        })
        .await
        .expect("XTest click renamed button");
    assert!(clicked.success, "renamed button click failed: {clicked:?}");
    wait_state(&state_path, "press count=2", Duration::from_secs(2));

    let roots = wait_fixture_label(&adapter, &target_pid, "Drag Area", &state_path).await;
    let interaction = find_label(&roots, "Drag Area").expect("Drag Area control");
    let interaction_center = interaction.center().expect("interaction center");

    let left_presses = read_state(&state_path)
        .matches("mouse_down button=1")
        .count();
    let double = adapter
        .execute(DesktopAction::DoubleClick {
            target: ClickTarget::Coordinate(interaction_center),
            button: MouseButton::Left,
        })
        .await
        .expect("XTest double click Interaction Area");
    assert!(double.success, "double click failed: {double:?}");
    // GTK may coalesce the second press into a GDK double-click event rather
    // than delivering two ordinary button-press callbacks. The XTest backend's
    // two click pairs are asserted in x11_input::tests; the live check only
    // requires that the double-click dispatch reached the fixture.
    wait_state_count(&state_path, "mouse_down button=1", left_presses + 1, Duration::from_secs(3));
    println!("[LIVE GTK] XTest double click ok");

    let right = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(interaction_center),
            button: MouseButton::Right,
        })
        .await
        .expect("XTest right click Interaction Area");
    assert!(right.success, "right click failed: {right:?}");
    wait_state(&state_path, "mouse_down button=3", Duration::from_secs(3));

    let middle = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(interaction_center),
            button: MouseButton::Middle,
        })
        .await
        .expect("XTest middle click Interaction Area");
    assert!(middle.success, "middle click failed: {middle:?}");
    wait_state(&state_path, "mouse_down button=2", Duration::from_secs(3));
    println!("[LIVE GTK] XTest right/middle click ok");

    let scrolled = adapter
        .execute(DesktopAction::Scroll {
            target: ClickTarget::Coordinate(interaction_center),
            direction: ScrollDirection::Down,
            amount: 2,
        })
        .await
        .expect("XTest scroll Interaction Area");
    assert!(scrolled.success, "scroll failed: {scrolled:?}");
    wait_state_count(&state_path, "scroll direction=down", 2, Duration::from_secs(3));
    println!("[LIVE GTK] XTest wheel ok");

    tokio::time::sleep(Duration::from_millis(100)).await;
    let hotkey = adapter
        .execute(DesktopAction::KeyPress {
            keys: vec!["ctrl".to_string(), "a".to_string()],
        })
        .await
        .expect("XTest ctrl+a");
    assert!(hotkey.success, "hotkey failed: {hotkey:?}");
    wait_state(&state_path, "key name=a ctrl=true", Duration::from_secs(3));
    println!("[LIVE GTK] XTest hotkey ok");

    let entry = find_label(&roots, "Input Field").expect("Input Field entry");
    let entry_center = entry.center().expect("entry center");
    let focused = adapter
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(entry_center),
            button: MouseButton::Left,
        })
        .await
        .expect("XTest click Input Field");
    assert!(focused.success, "entry click failed: {focused:?}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let typed = adapter
        .execute(DesktopAction::Type {
            text: "xyz".to_string(),
            target: None,
        })
        .await
        .expect("XTest type");
    assert!(typed.success, "type failed: {typed:?}");
    wait_state(&state_path, "xyz", Duration::from_secs(3));
    println!("[LIVE GTK] XTest type ok");

    let drag = find_label(&roots, "Drag Area").expect("Drag Area control");
    let drag_center = drag.center().expect("drag center");
    let mouse_ups = read_state(&state_path).matches("mouse_up").count();
    let dragged = adapter
        .execute(DesktopAction::Drag {
            from: ClickTarget::Coordinate(drag_center),
            to: ClickTarget::Coordinate(Point::new(drag_center.x + 60, drag_center.y + 5)),
        })
        .await
        .expect("XTest drag");
    assert!(dragged.success, "drag failed: {dragged:?}");
    let drag_state =
        wait_state_count(&state_path, "mouse_up", mouse_ups + 1, Duration::from_secs(3));
    assert!(drag_state.contains("mouse_down"), "missing mouse_down: {drag_state:?}");
    assert!(drag_state.contains("mouse_dragged"), "missing mouse_dragged: {drag_state:?}");
    println!("[LIVE GTK] XTest drag ok");

    let (before_generation, after_generation, ready) = restart_shared_atspi_worker();
    assert!(ready, "replacement AT-SPI worker did not become ready");
    assert!(
        after_generation > before_generation,
        "AT-SPI worker restart must advance generation: {before_generation} -> {after_generation}"
    );
    let roots = wait_fixture_label(&adapter, &target_pid, "Press Me Changed", &state_path).await;
    let button = find_label(&roots, "Press Me Changed").expect("button after AT-SPI restart");
    let ax_target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve AT-SPI button after restart");
    let pressed = adapter
        .perform_ax_action(&ax_target, AxAction::Press)
        .await
        .expect("AT-SPI Press after worker restart");
    assert!(pressed.success, "AT-SPI Press after restart failed: {pressed:?}");
    wait_state(&state_path, "press count=3", Duration::from_secs(3));
    println!("[LIVE GTK] AT-SPI worker restart/generation ok");
    drop(target);

    // ── Separate cover process: real EWMH stacking occlusion refusal ──
    let cover_dir = tempfile::tempdir().expect("cover fixture state dir");
    let target_state = cover_dir.path().join("target.log");
    let cover_state = cover_dir.path().join("cover.log");
    let target = spawn_gtk_fixture(&target_state, false);
    let target_pid = target.0.id().to_string();
    wait_state(&target_state, "ready covered=false", Duration::from_secs(5));
    let roots = wait_fixture_label(&adapter, &target_pid, "Press Me", &target_state).await;
    let _cover = spawn_gtk_fixture(&cover_state, true);
    wait_state(&cover_state, "ready covered=true", Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(250)).await;
    let activated = adapter
        .execute(DesktopAction::ActivateWindow {
            title_pattern: "Syscity Gtk Fixture Target".to_string(),
        })
        .await
        .expect("activate target fixture window");
    assert!(activated.success, "activating target failed: {activated:?}");
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _shot = adapter
        .screenshot(None)
        .await
        .expect("screenshot for binding");
    let binding = adapter.observation_binding().expect("observation binding");
    let button = find_label(&roots, "Press Me").expect("Press Me button");
    let center = button.center().expect("button center");
    let occluded_target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve occluded target");
    let request = PreflightRequest {
        action: DesktopAction::Click {
            target: ClickTarget::Coordinate(center),
            button: MouseButton::Left,
        },
        target: Some(occluded_target),
        binding: Some(binding.clone()),
        expected_epoch: adapter.mutation_epoch(),
        current_epoch: Some(adapter.mutation_epoch()),
        delivery: DeliveryMode::Foreground,
        rung: Some(Rung::Pixel),
        session_id: None,
        sensitive: false,
    };
    let verdict = adapter.preflight(&request).await.expect("Linux preflight");
    println!(
        "[LIVE GTK] occlusion binding_window={:?} pid={:?} verdict={verdict:?}",
        binding.window_id, binding.app_pid
    );
    match &verdict {
        PreflightVerdict::Refused(refusal) => {
            assert_eq!(refusal.code, "occluded", "unexpected refusal: {refusal:?}");
            assert!(
                refusal.occluder.is_some(),
                "occluded refusal must name the occluder: {refusal:?}"
            );
        }
        PreflightVerdict::Proceed => panic!("covered GTK target was not refused"),
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !read_state(&target_state).contains("press count="),
        "preflight refusal must not dispatch input"
    );
    println!("[LIVE GTK] separate-process occlusion refused");
}

/// Live Qt5 AT-SPI qualification: a non-GTK toolkit's accessible tree and
/// semantic Press action must work through the same adapter path.
#[tokio::test]
async fn live_qt_fixture_atspi_tree_and_press() {
    if !cfg!(target_os = "linux") {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!("Qt fixture live test needs Linux, host is {}", std::env::consts::OS),
        );
        return;
    }
    if std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .is_none()
    {
        skip_live("SYSCITY_REQUIRE_LIVE_X11", "Qt fixture test: DISPLAY is not set".to_string());
        return;
    }
    let atspi_env = AtspiEnvironment::from_env();
    let atspi_problems = atspi_env.problems();
    if !atspi_problems.is_empty() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_ATSPI",
            format!("Qt fixture test: AT-SPI prerequisites missing: {}", atspi_problems.join("; ")),
        );
        return;
    }
    if !command_on_path("python3") || !python_has_qt() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_QT",
            "Qt fixture test: python3 cannot import PyQt5".to_string(),
        );
        return;
    }
    let native = LinuxNativeBackend::connect();
    if !native.is_available() {
        skip_live(
            "SYSCITY_REQUIRE_LIVE_X11",
            format!(
                "Qt fixture test: native X11 backend unavailable: {}",
                native
                    .diagnostics()
                    .error
                    .as_deref()
                    .unwrap_or("no reason reported")
            ),
        );
        return;
    }
    let workspace = tempfile::tempdir().expect("Qt fixture adapter workspace");
    let adapter = X11ComputerAdapter::with_native(
        Arc::new(NativePlatformBackend::new(workspace.path())),
        Arc::new(native),
        Arc::new(ObservationTracker::new()),
    );
    let state_dir = tempfile::tempdir().expect("Qt fixture state dir");
    let state_path = state_dir.path().join("qt.log");
    let fixture = spawn_qt_fixture(&state_path);
    let fixture_pid = fixture.0.id().to_string();
    wait_state(&state_path, "ready pid=", Duration::from_secs(10));
    let (_, _, worker_ready) = restart_shared_atspi_worker();
    assert!(worker_ready, "replacement AT-SPI worker did not become ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut errors: Vec<String> = Vec::new();
    let roots = 'roots: loop {
        for selector in [fixture_pid.as_str(), "SyscityQtFixture", "python3"] {
            match adapter.read_ui_tree(Some(selector)).await {
                Ok(roots) if find_label(&roots, "Qt Press Me").is_some() => break 'roots roots,
                Ok(roots) => {
                    errors.push(format!("{selector}: label missing: {}", describe_tree(&roots, 0)))
                }
                Err(error) => errors.push(format!("{selector}: {error}")),
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "Qt fixture tree/label did not appear: {}; state={:?}",
                errors
                    .last()
                    .map(String::as_str)
                    .unwrap_or("no read attempt"),
                read_state(&state_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    let button = find_label(&roots, "Qt Press Me").expect("Qt Press Me button");
    let target = adapter
        .resolve_target(&ClickTarget::ElementId(button.id.clone()))
        .await
        .expect("resolve Qt AT-SPI button");
    let pressed = adapter
        .perform_ax_action(&target, AxAction::Press)
        .await
        .expect("Qt AT-SPI Press result");
    assert!(pressed.success, "Qt AT-SPI Press failed: {pressed:?}");
    wait_state(&state_path, "qt_press count=1", Duration::from_secs(3));
    println!("[LIVE QT] AT-SPI tree readback and Press ok");
}
