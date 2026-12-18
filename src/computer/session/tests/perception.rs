//! Push-perception settle and the seq-bound safety gate.

use super::*;
use crate::computer::perception::{PerceptionConfig, PerceptionHub};
use std::sync::atomic::{AtomicUsize, Ordering};

fn password_tree() -> Vec<UiElement> {
    vec![UiElement {
        id: "container".to_string(),
        role: "window".to_string(),
        label: Some("Login".to_string()),
        value: None,
        bounds: Some(Rect::new(0, 0, 400, 300)),
        enabled: Tri::Known(true),
        focused: Tri::Unknown,
        actions: None,
        children: vec![UiElement {
            id: "pw".to_string(),
            role: "password_field".to_string(),
            label: Some("Password".to_string()),
            value: None,
            bounds: Some(Rect::new(20, 40, 200, 24)),
            enabled: Tri::Known(true),
            focused: Tri::Known(true),
            actions: None,
            children: vec![],
            children_count: Some(0),
            truncated: false,
        }],
        children_count: Some(1),
        truncated: false,
    }]
}

fn password_target() -> ActionTarget {
    ActionTarget {
        point: Some(crate::computer::Point::new(100, 52)),
        element: Some(crate::computer::element_index::ResolvedElement {
            id: "pw".to_string(),
            role: "password_field".to_string(),
            label: Some("Password".to_string()),
            center: Some(crate::computer::Point::new(100, 52)),
            bounds: Some(Rect::new(20, 40, 200, 24)),
            path: vec![0, 0],
            actions: None,
            enabled: Tri::Known(true),
        }),
        app: Some("Test".to_string()),
        snapshot: None,
    }
}

/// Paints after a click; `screenshot_fresh` refuses, so a passing run proves
/// settle came from the hub's frame stream and never fell back to polling.
struct HubPaintingAdapter {
    painted: std::sync::atomic::AtomicBool,
    fresh_calls: AtomicUsize,
}

impl HubPaintingAdapter {
    fn new() -> Self {
        Self {
            painted: std::sync::atomic::AtomicBool::new(false),
            fresh_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for HubPaintingAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::computer::Result<Screenshot> {
        let frame = if self.painted.load(Ordering::SeqCst) {
            "after"
        } else {
            "before"
        };
        Ok(Screenshot::test_frame(frame))
    }

    async fn screenshot_fresh(&self, _region: Option<Rect>) -> crate::computer::Result<Screenshot> {
        self.fresh_calls.fetch_add(1, Ordering::SeqCst);
        Err(ComputerError::ToolFailed(
            "polling must not run when the perception hub settles the step".to_string(),
        ))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::computer::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn execute(&self, action: DesktopAction) -> crate::computer::Result<ActionResult> {
        if matches!(action, DesktopAction::Click { .. }) {
            self.painted.store(true, Ordering::SeqCst);
        }
        Ok(ActionResult::success("clicked"))
    }

    async fn wait_for(
        &self,
        _condition: WaitCondition,
        _timeout: Duration,
    ) -> crate::computer::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::computer::Result<crate::computer::DisplayGeometry> {
        Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
            0, 0, 100, 100,
        )
        .primary()]))
    }
}

#[tokio::test]
async fn an_attached_hub_settles_a_step_event_driven() {
    let hub = Arc::new(PerceptionHub::new(PerceptionConfig {
        capture_interval_ms: 5,
        stable_threshold: 0.5,
        min_window_ms: 100,
    }));
    let adapter = Arc::new(HubPaintingAdapter::new());
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 5,
            poll_interval_ms: 5,
            max_rounds: 20,
            stable_threshold: 0.5,
            min_window_ms: 100,
        },
        ..SessionConfig::default()
    });
    session.attach_perception(hub.clone());

    // A tiny capture task: publishes the adapter's current frame every 5 ms.
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let publisher = {
        let hub = hub.clone();
        let adapter = adapter.clone();
        tokio::spawn(async move {
            loop {
                if let Ok(shot) = adapter.screenshot(None).await {
                    hub.publish_screenshot(shot);
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    };

    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::computer::Point::new(10, 10)),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");
    stop_tx.send_replace(true);
    publisher.abort();

    assert_eq!(
        adapter.fresh_calls.load(Ordering::SeqCst),
        0,
        "the settle used the hub stream, not the polling fallback"
    );
    assert!(outcome.timing.event_driven_settle);
    assert_eq!(outcome.verification, StepVerification::Verified);
    let diff = outcome.diff.expect("a diff");
    assert!(diff.has_meaningful_changes(), "{}", diff.summary());
}

/// An adapter whose `resolve_target` publishes a changed frame every time it
/// is asked. The first call after the tree read makes the tree stale; the
/// call after the re-read makes it stale again, so the step must refuse.
struct ChangingTreeAdapter {
    hub: Arc<PerceptionHub>,
    resolves: AtomicUsize,
    dispatches: AtomicUsize,
}

#[async_trait::async_trait]
impl ComputerAdapter for ChangingTreeAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::computer::Result<Screenshot> {
        Ok(Screenshot::test_frame("stable-tree"))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::computer::Result<Vec<UiElement>> {
        Ok(password_tree())
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::computer::Result<ActionTarget> {
        let n = self.resolves.fetch_add(1, Ordering::SeqCst);
        let frame = if n % 2 == 0 { "before" } else { "after" };
        self.hub.publish_screenshot(Screenshot::test_frame(frame));
        let mut resolved = password_target();
        if let ClickTarget::Coordinate(point) = target {
            resolved.point = Some(*point);
        }
        Ok(resolved)
    }

    async fn execute(&self, _action: DesktopAction) -> crate::computer::Result<ActionResult> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        Ok(ActionResult::success("clicked"))
    }

    async fn wait_for(
        &self,
        _condition: WaitCondition,
        _timeout: Duration,
    ) -> crate::computer::Result<bool> {
        Ok(true)
    }

    async fn display_geometry(&self) -> crate::computer::Result<crate::computer::DisplayGeometry> {
        Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
            0, 0, 100, 100,
        )
        .primary()]))
    }
}

#[tokio::test]
async fn the_safety_gate_refuses_an_action_whose_tree_kept_changing() {
    let hub = Arc::new(PerceptionHub::new(PerceptionConfig::default()));
    // Seed a previous frame so every published frame counts as a change.
    hub.publish_screenshot(Screenshot::test_frame("seed"));
    let adapter = Arc::new(ChangingTreeAdapter {
        hub: hub.clone(),
        resolves: AtomicUsize::new(0),
        dispatches: AtomicUsize::new(0),
    });
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 5,
            max_rounds: 2,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        // This test is about the stale-tree gate, not the sensitive-target
        // gate; opt in so the step reaches the seq check.
        allow_sensitive_targets: true,
        ..SessionConfig::default()
    });
    session.attach_perception(hub.clone());

    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::ElementId("pw".to_string()),
            button: MouseButton::Left,
        })
        .await
        .expect("a refusal outcome");

    assert_eq!(
        adapter.dispatches.load(Ordering::SeqCst),
        0,
        "a stale tree must not be dispatched against"
    );
    assert!(
        outcome.result.message.contains("screen changed again"),
        "the refusal explains the stale tree: {}",
        outcome.result.message
    );
    assert_eq!(
        outcome.evidence.as_ref().map(|e| e.effect),
        Some(crate::computer::ActionEffect::Refused)
    );
}

/// A stable tree whose target is a sensitive control is refused before
/// dispatch unless the session explicitly opts in; the flag travels on the
/// outcome either way.
#[tokio::test]
async fn a_stable_sensitive_target_is_refused_unless_confirmed() {
    struct StableSensitiveAdapter {
        dispatches: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ComputerAdapter for StableSensitiveAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> crate::computer::Result<Screenshot> {
            Ok(Screenshot::test_frame("stable-sensitive"))
        }

        async fn read_ui_tree(
            &self,
            _app: Option<&str>,
        ) -> crate::computer::Result<Vec<UiElement>> {
            Ok(password_tree())
        }

        async fn resolve_target(
            &self,
            target: &ClickTarget,
        ) -> crate::computer::Result<ActionTarget> {
            let mut resolved = password_target();
            if let ClickTarget::Coordinate(point) = target {
                resolved.point = Some(*point);
            }
            Ok(resolved)
        }

        async fn execute(&self, _action: DesktopAction) -> crate::computer::Result<ActionResult> {
            self.dispatches.fetch_add(1, Ordering::SeqCst);
            Ok(ActionResult::success("clicked"))
        }

        async fn wait_for(
            &self,
            _condition: WaitCondition,
            _timeout: Duration,
        ) -> crate::computer::Result<bool> {
            Ok(true)
        }

        async fn display_geometry(
            &self,
        ) -> crate::computer::Result<crate::computer::DisplayGeometry> {
            Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 100, 100,
            )
            .primary()]))
        }
    }

    let adapter = Arc::new(StableSensitiveAdapter {
        dispatches: AtomicUsize::new(0),
    });
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 5,
            max_rounds: 2,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        verify: false,
        ..SessionConfig::default()
    });

    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::ElementId("pw".to_string()),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    assert!(outcome.sensitive_target, "clicking the password field is flagged");
    assert!(!outcome.sensitive_before.is_empty());
    assert_eq!(
        adapter.dispatches.load(Ordering::SeqCst),
        0,
        "a sensitive target is refused without explicit confirmation"
    );
    assert_eq!(
        outcome.evidence.as_ref().map(|e| e.effect),
        Some(crate::computer::ActionEffect::Refused)
    );
    assert!(outcome.result.message.contains("sensitive"), "{}", outcome.result.message);
}

/// With an explicit confirmation opt-in the same step dispatches, and the
/// sensitive flag still travels on the outcome.
#[tokio::test]
async fn a_confirmed_sensitive_target_is_dispatched() {
    struct StableSensitiveAdapter {
        dispatches: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ComputerAdapter for StableSensitiveAdapter {
        async fn screenshot(&self, _region: Option<Rect>) -> crate::computer::Result<Screenshot> {
            Ok(Screenshot::test_frame("stable-sensitive-confirmed"))
        }

        async fn read_ui_tree(
            &self,
            _app: Option<&str>,
        ) -> crate::computer::Result<Vec<UiElement>> {
            Ok(password_tree())
        }

        async fn resolve_target(
            &self,
            target: &ClickTarget,
        ) -> crate::computer::Result<ActionTarget> {
            let mut resolved = password_target();
            if let ClickTarget::Coordinate(point) = target {
                resolved.point = Some(*point);
            }
            Ok(resolved)
        }

        async fn execute(&self, _action: DesktopAction) -> crate::computer::Result<ActionResult> {
            self.dispatches.fetch_add(1, Ordering::SeqCst);
            Ok(ActionResult::success("clicked"))
        }

        async fn wait_for(
            &self,
            _condition: WaitCondition,
            _timeout: Duration,
        ) -> crate::computer::Result<bool> {
            Ok(true)
        }

        async fn display_geometry(
            &self,
        ) -> crate::computer::Result<crate::computer::DisplayGeometry> {
            Ok(crate::computer::DisplayGeometry::new(vec![crate::computer::DisplayInfo::new(
                0, 0, 100, 100,
            )
            .primary()]))
        }
    }

    let adapter = Arc::new(StableSensitiveAdapter {
        dispatches: AtomicUsize::new(0),
    });
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 5,
            max_rounds: 2,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        verify: false,
        allow_sensitive_targets: true,
        ..SessionConfig::default()
    });

    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::ElementId("pw".to_string()),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    assert!(outcome.sensitive_target);
    assert!(
        adapter.dispatches.load(Ordering::SeqCst) > 0,
        "an explicitly confirmed sensitive target is dispatched"
    );
}
