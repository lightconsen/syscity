//! Held-input cleanup across a simulated X11 connection loss.
//!
//! A real X server disconnect surfaces as an Xlib/XCB error from the input
//! sink. This contract test drives the public `InputEventSink` boundary with
//! that failure shape: a drag presses the button, the connection drops before
//! the release, and cleanup is retried until the connection is back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use syscity_computer::platform_linux::x11_input::{
    us_keymap, InputError, InputEventSink, Keymap, NativeInputBackend,
};
use syscity_computer::{MouseButton, Point};

/// A sink that accepts the press but drops the connection before release.
struct DropOnReleaseSink {
    keymap: Keymap,
    connected: Arc<AtomicBool>,
    pointer: Point,
    drop_on_release: bool,
}

impl InputEventSink for DropOnReleaseSink {
    fn pointer_move(&mut self, x: i32, y: i32) -> Result<(), String> {
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        self.pointer = Point::new(x, y);
        Ok(())
    }

    fn button(&mut self, button: u8, press: bool) -> Result<(), String> {
        if button == 1 && !press && self.drop_on_release {
            self.drop_on_release = false;
            self.connected.store(false, Ordering::SeqCst);
        }
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        Ok(())
    }

    fn key(&mut self, _keycode: u8, _press: bool) -> Result<(), String> {
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), String> {
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        Ok(())
    }

    fn pointer_position(&mut self) -> Result<Option<Point>, String> {
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        Ok(Some(self.pointer))
    }

    fn keyboard_mapping(&mut self) -> Result<Keymap, String> {
        if !self.connected.load(Ordering::SeqCst) {
            return Err("X connection closed".to_string());
        }
        Ok(self.keymap.clone())
    }
}

#[test]
fn x_disconnect_on_button_release_fails_closed_and_recovers_after_reconnect() {
    let connected = Arc::new(AtomicBool::new(true));
    let sink = DropOnReleaseSink {
        keymap: us_keymap(),
        connected: Arc::clone(&connected),
        pointer: Point::new(0, 0),
        drop_on_release: true,
    };
    let backend =
        NativeInputBackend::new(Box::new(sink), "linux-x11").with_motion_delay(Duration::ZERO);

    let err = backend
        .drag(Point::new(10, 10), Point::new(40, 40))
        .expect_err("release after disconnect must fail");
    assert!(matches!(err, InputError::Partial { uncertain: true, .. }), "{err:?}");
    assert!(!backend.input_ready());
    let ledger = backend.ledger_snapshot();
    assert_eq!(ledger.held_count(), 1, "the unreleased button stays held");
    assert!(
        ledger
            .pending_cleanup()
            .is_some_and(|reason| reason.contains("X connection closed")),
        "pending reason should name the disconnect: {ledger:?}"
    );

    // While disconnected, cleanup cannot release the held button and must not
    // pretend the ledger is clean.
    let cleanup = backend
        .cleanup("linux-x11")
        .expect_err("cleanup must fail closed");
    let report = match cleanup {
        InputError::CleanupFailed { report, .. } => report,
        other => panic!("unexpected cleanup error: {other:?}"),
    };
    assert_eq!(report.remaining, 1);
    assert!(report
        .error
        .as_deref()
        .is_some_and(|e| e.contains("X connection closed")));
    assert!(!backend.input_ready());

    // New input is refused until cleanup has verified the release.
    let blocked = backend
        .click(5, 5, MouseButton::Left, 1)
        .expect_err("input must stay blocked");
    assert!(matches!(blocked, InputError::NotReady(_)), "{blocked:?}");

    // Reconnect: the retry releases the button, verifies, and clears pending.
    connected.store(true, Ordering::SeqCst);
    let report = backend
        .cleanup("linux-x11")
        .expect("cleanup after reconnect");
    assert!(report.verified);
    assert_eq!(report.buttons_released, vec![1]);
    assert_eq!(report.remaining, 0);
    assert!(backend.input_ready());
}
