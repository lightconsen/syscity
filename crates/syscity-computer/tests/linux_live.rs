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

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use syscity_computer::backend::NativePlatformBackend;
use syscity_computer::headless::{HeadlessComputerAdapter, HeadlessOptions};
use syscity_computer::platform_linux::atspi::shared_service;
use syscity_computer::platform_linux::preflight::ObservationTracker;
use syscity_computer::platform_linux::wayland;
use syscity_computer::platform_linux::x11_native::{LinuxNativeBackend, BACKEND_X11_NATIVE};
use syscity_computer::platform_linux::X11ComputerAdapter;
use syscity_computer::{ComputerAdapter, DesktopAction, HitTestResult, IsolationTarget, Point};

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
