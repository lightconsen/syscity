//! Shared safety boundaries exercised through the session: preflight refusal,
//! uncertain mutations, held-input cleanup, cancellation and resume posture.

use super::fixtures::*;
use super::*;
use crate::types::{PreflightRequest, PreflightVerdict};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy)]
enum ExecuteBehavior {
    HangThenOk,
    Ok,
}

#[derive(Debug, Clone, Copy)]
enum AxBehavior {
    Ok,
    Slow,
    ToolFailed,
}

#[derive(Debug, Clone, Copy)]
enum CleanupBehavior {
    Completed,
    Failed,
    Unknown,
    Error,
}

#[derive(Debug)]
struct SafetyAdapter {
    execute_behavior: ExecuteBehavior,
    ax_behavior: AxBehavior,
    cleanup_behavior: StdMutex<CleanupBehavior>,
    started: Notify,
    hung_once: AtomicBool,
    executes: AtomicUsize,
    ax_calls: AtomicUsize,
    cleanups: AtomicUsize,
    preflight_calls: AtomicUsize,
    isolation_target: crate::IsolationTarget,
    binding: StdMutex<Option<ObservationBinding>>,
    preflight_refusal: StdMutex<Option<PreflightRefusal>>,
}

impl SafetyAdapter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            execute_behavior: ExecuteBehavior::Ok,
            ax_behavior: AxBehavior::Ok,
            cleanup_behavior: StdMutex::new(CleanupBehavior::Completed),
            started: Notify::new(),
            hung_once: AtomicBool::new(false),
            executes: AtomicUsize::new(0),
            ax_calls: AtomicUsize::new(0),
            cleanups: AtomicUsize::new(0),
            preflight_calls: AtomicUsize::new(0),
            isolation_target: crate::IsolationTarget::Local,
            binding: StdMutex::new(None),
            preflight_refusal: StdMutex::new(None),
        })
    }

    fn set_cleanup(&self, behavior: CleanupBehavior) {
        *self.cleanup_behavior.lock().unwrap() = behavior;
    }

    fn executes(&self) -> usize {
        self.executes.load(Ordering::SeqCst)
    }

    fn ax_calls(&self) -> usize {
        self.ax_calls.load(Ordering::SeqCst)
    }

    fn cleanups(&self) -> usize {
        self.cleanups.load(Ordering::SeqCst)
    }

    fn preflight_calls(&self) -> usize {
        self.preflight_calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for SafetyAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::new(String::new(), 100, 100))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn execute(&self, _action: DesktopAction) -> crate::Result<ActionResult> {
        self.executes.fetch_add(1, Ordering::SeqCst);
        match self.execute_behavior {
            ExecuteBehavior::HangThenOk => {
                if self.hung_once.swap(true, Ordering::SeqCst) {
                    Ok(ActionResult::success("ok after cleanup"))
                } else {
                    self.started.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!("pending never completes")
                }
            }
            ExecuteBehavior::Ok => Ok(ActionResult::success("ok")),
        }
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.binding.lock().unwrap().clone()
    }

    fn isolation_target(&self) -> crate::IsolationTarget {
        self.isolation_target
    }

    async fn preflight(&self, _request: &PreflightRequest) -> crate::Result<PreflightVerdict> {
        self.preflight_calls.fetch_add(1, Ordering::SeqCst);
        Ok(match self.preflight_refusal.lock().unwrap().clone() {
            Some(refusal) => PreflightVerdict::Refused(refusal),
            None => PreflightVerdict::Proceed,
        })
    }

    async fn cleanup_input(
        &self,
        _binding: Option<&ObservationBinding>,
    ) -> crate::Result<CleanupState> {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        match *self.cleanup_behavior.lock().unwrap() {
            CleanupBehavior::Completed => Ok(CleanupState::Completed),
            CleanupBehavior::Failed => Ok(CleanupState::Failed),
            CleanupBehavior::Unknown => Ok(CleanupState::Unknown),
            CleanupBehavior::Error => {
                Err(ComputerError::ToolFailed("cannot confirm release".to_string()))
            }
        }
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        match target {
            ClickTarget::Coordinate(point) => Ok(ActionTarget::point(point.x, point.y)),
            _ => Ok(ActionTarget {
                point: Some(crate::Point::new(10, 20)),
                element: Some(crate::element_index::ResolvedElement {
                    id: "e1".to_string(),
                    role: "AXButton".to_string(),
                    label: Some("Save".to_string()),
                    center: Some(crate::Point::new(10, 20)),
                    bounds: Some(Rect::new(10, 20, 20, 10)),
                    path: vec![0],
                    actions: None,
                    enabled: Tri::Known(true),
                    protected: false,
                }),
                app: Some("Test".to_string()),
                snapshot: None,
            }),
        }
    }

    async fn perform_ax_action(
        &self,
        _target: &ActionTarget,
        _action: crate::AxAction,
    ) -> crate::Result<ActionResult> {
        self.ax_calls.fetch_add(1, Ordering::SeqCst);
        match self.ax_behavior {
            AxBehavior::Ok => Ok(ActionResult::success("pressed")),
            AxBehavior::Slow => {
                tokio::time::sleep(Duration::from_millis(800)).await;
                Ok(ActionResult::success("pressed"))
            }
            AxBehavior::ToolFailed => {
                Err(ComputerError::ToolFailed("injected partial press".to_string()))
            }
        }
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }
}

fn coordinate_click() -> DesktopAction {
    DesktopAction::Click {
        target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
        button: crate::MouseButton::Left,
    }
}

/// A preflight refusal stops the action before native dispatch, leaves the
/// mutation epoch unchanged, and records no held input.
#[tokio::test]
async fn a_stale_observation_is_refused_before_dispatch_and_does_not_advance_epoch() {
    let adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    *adapter.binding.lock().unwrap() = Some(ObservationBinding {
        backend: Some("fake_native".to_string()),
        observation_seq: 7,
        window_id: Some("window-1".to_string()),
        ..Default::default()
    });
    *adapter.preflight_refusal.lock().unwrap() = Some(PreflightRefusal::new(
        "stale_observation",
        "the window moved after the observation; re-observe before acting",
    ));
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());

    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("a refusal outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.dispatched, Some(false));
    assert_eq!(evidence.mutation_epoch, Some(0));
    let refusal = evidence.preflight_refusal.expect("refusal recorded");
    assert_eq!(refusal.code, "stale_observation");
    assert_eq!(adapter.executes(), 0, "no native call may run after refusal");
    assert_eq!(session.mutation_epoch().await, 0);
    assert!(session.pending_cleanup().await.is_none());
    assert!(session.input_ready().await);
}

/// A dispatch timeout happens after the native call may have started: it is
/// delivery-uncertain, advances the epoch, blocks on held input, and does not
/// fall through to another rung.
#[tokio::test]
async fn a_dispatch_timeout_is_uncertain_and_never_escalates() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.ax_behavior = AxBehavior::Slow;
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());
    let budget = StepBudget::new(Duration::from_millis(250));

    let outcome = session
        .execute_with_budget(click_element("e1"), Some(budget))
        .await
        .expect("uncertain outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::DeliveryUncertain);
    assert_eq!(evidence.retry, crate::RetryDisposition::Unsafe);
    assert_eq!(evidence.mutation_may_have_occurred, Some(true));
    assert!(evidence.preflight_refusal.is_none());
    assert_ne!(evidence.mutation_epoch, Some(0), "the attempt advanced the epoch");
    assert_eq!(adapter.ax_calls(), 1, "one native attempt only");
    assert_eq!(adapter.executes(), 0, "the pixel rung was not tried");
    assert!(!session.input_ready().await, "held input blocks further input");
    assert!(session.pending_cleanup().await.is_some());
}

/// A native error after the gesture may have been accepted is reported as
/// uncertain, never retried on the next rung, and keeps input blocked until
/// cleanup is confirmed.
#[tokio::test]
async fn an_uncertain_dispatch_error_stops_the_ladder_and_keeps_cleanup_pending() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.ax_behavior = AxBehavior::ToolFailed;
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("uncertain outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::DeliveryUncertain);
    assert_eq!(evidence.retry, crate::RetryDisposition::Unsafe);
    assert_eq!(evidence.cleanup, Some(CleanupState::Pending));
    assert_eq!(adapter.ax_calls(), 1, "no automatic retry on another rung");
    assert_eq!(adapter.executes(), 0, "the pixel fallback never ran");
    assert!(!session.input_ready().await);
    assert!(session.pending_cleanup().await.is_some());

    // A failed release keeps the ledger blocked.
    adapter.set_cleanup(CleanupBehavior::Failed);
    let failed = session.cleanup_held_input().await;
    assert_eq!(failed, CleanupState::Failed);
    assert!(!session.input_ready().await, "failed cleanup must not unblock input");
    assert!(session.pending_cleanup().await.is_some());
    assert_eq!(adapter.cleanups(), 1);

    // Only a confirmed cleanup releases input.
    adapter.set_cleanup(CleanupBehavior::Completed);
    let cleaned = session.cleanup_held_input().await;
    assert_eq!(cleaned, CleanupState::Completed);
    assert!(session.input_ready().await);
    assert!(session.pending_cleanup().await.is_none());
    assert_eq!(adapter.cleanups(), 2);
}

/// Dropping the step future mid-dispatch (cancellation) leaves the gesture
/// recorded as held; a fresh action refuses until cleanup is confirmed.
#[tokio::test]
async fn a_cancelled_dispatch_leaves_pending_cleanup_and_blocks_the_next_action() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.execute_behavior = ExecuteBehavior::HangThenOk;
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());

    {
        let fut = session.execute(coordinate_click());
        tokio::pin!(fut);
        tokio::select! {
            _ = adapter.started.notified() => {}
            result = &mut fut => panic!("step finished while the adapter was hung: {result:?}"),
        }
    }
    assert_eq!(adapter.executes(), 1);
    assert!(!session.input_ready().await, "cancelled gesture still holds input");
    let pending = session
        .pending_cleanup()
        .await
        .expect("pending cleanup recorded");
    assert_eq!(pending.cleanup, CleanupState::Pending);

    // The backend cannot confirm release: the next action is refused without
    // reaching native dispatch.
    adapter.set_cleanup(CleanupBehavior::Error);
    let refused = session
        .execute(coordinate_click())
        .await
        .expect("refusal outcome");
    let evidence = refused.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.dispatched, Some(false));
    assert_eq!(evidence.preflight_refusal.expect("refusal").code, "held_input_pending");
    assert_eq!(adapter.executes(), 1, "the second action never reached the backend");

    // Once cleanup is confirmed the next action may run.
    adapter.set_cleanup(CleanupBehavior::Completed);
    let cleaned = session.cleanup_held_input().await;
    assert_eq!(cleaned, CleanupState::Completed);
    assert!(session.input_ready().await);
    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("allowed again");
    assert!(outcome.result.success);
    assert_eq!(adapter.executes(), 2);
}

/// A held-input record older than the configured maximum age gets a cleanup
/// attempt before the next step, and stays blocked until cleanup is confirmed.
#[tokio::test]
async fn expired_held_input_attempts_cleanup_before_the_next_step() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.execute_behavior = ExecuteBehavior::HangThenOk;
    let adapter = Arc::new(adapter);
    let mut session = fast_session(adapter.clone());
    session.config.held_input_max_age_ms = Some(1_000);

    {
        let fut = session.execute(coordinate_click());
        tokio::pin!(fut);
        tokio::select! {
            _ = adapter.started.notified() => {}
            result = &mut fut => panic!("step finished while the adapter was hung: {result:?}"),
        }
    }
    assert!(!session.input_ready().await);

    // A fresh hold is below the age limit: no cleanup is attempted.
    assert_eq!(session.reap_expired_held_input().await, CleanupState::NotNeeded);
    assert_eq!(adapter.cleanups(), 0);

    // Age the record past the configured bound.
    {
        let mut state = session.state.lock().await;
        let recorded = state.held_input.recorded_at_ms.expect("record timestamp");
        state.held_input.recorded_at_ms = Some(recorded.saturating_sub(5_000));
    }

    // Cleanup failure must leave the ledger blocked.
    adapter.set_cleanup(CleanupBehavior::Error);
    assert_eq!(session.reap_expired_held_input().await, CleanupState::Unknown);
    assert!(!session.input_ready().await);
    assert_eq!(adapter.cleanups(), 1);

    // Confirmed cleanup releases input, and a second reap is a no-op.
    adapter.set_cleanup(CleanupBehavior::Completed);
    assert_eq!(session.reap_expired_held_input().await, CleanupState::Completed);
    assert_eq!(adapter.cleanups(), 2);
    assert!(session.input_ready().await);
    assert_eq!(session.reap_expired_held_input().await, CleanupState::NotNeeded);
    assert_eq!(adapter.cleanups(), 2);
}

/// Restoring a checkpoint posture forces a fresh observation and keeps a
/// pending held-input record blocking across resume; no input is replayed.
#[tokio::test]
async fn resumed_pending_cleanup_blocks_input_until_confirmed() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.cleanup_behavior = StdMutex::new(CleanupBehavior::Error);
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());
    session
        .record_observation(Some(ObservationBinding {
            backend: Some("old".to_string()),
            observation_seq: 1,
            ..Default::default()
        }))
        .await;
    session
        .adopt_resume_posture(
            41,
            Some(HeldInputState {
                cleanup: CleanupState::Pending,
                backend: Some("fake_native".to_string()),
                ..Default::default()
            }),
        )
        .await;

    assert_eq!(session.mutation_epoch().await, 41);
    assert!(
        session.observation_binding().await.is_none(),
        "resume discards the old observation"
    );
    assert!(!session.input_ready().await);
    let refused = session
        .execute(coordinate_click())
        .await
        .expect("refusal outcome");
    assert_eq!(adapter.executes(), 0, "no replayed action on resume");
    assert_eq!(
        refused
            .evidence
            .expect("evidence")
            .preflight_refusal
            .expect("refusal")
            .code,
        "held_input_pending"
    );
    // Cleanup failed, so the pending state remains.
    assert!(!session.input_ready().await);
    assert!(session.pending_cleanup().await.is_some());
}

/// A cancelled mid-dispatch worker leaves the pending held-input state on
/// disk before the native call began. A fresh process resuming that
/// checkpoint refuses new input until cleanup is confirmed, then persists
/// the cleared posture.
#[tokio::test]
async fn cancelled_dispatch_persists_pending_cleanup_and_resume_blocks_until_released() {
    use crate::run_store::{Checkpoint, RunCheckpointer, RunStore};
    use crate::use_loop::LoopConfig;

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(RunStore::with_dir(dir.path().to_path_buf()));
    let checkpoint = Checkpoint::new("cancel-run", "click", &LoopConfig::default());
    let checkpointer = Arc::new(RunCheckpointer::new(store.clone(), checkpoint));

    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.execute_behavior = ExecuteBehavior::HangThenOk;
    *adapter.binding.lock().unwrap() = Some(ObservationBinding {
        backend: Some("fake_native".to_string()),
        observation_seq: 3,
        ..Default::default()
    });
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone()).with_posture_sink(checkpointer.clone());

    {
        let fut = session.execute(coordinate_click());
        tokio::pin!(fut);
        tokio::select! {
            _ = adapter.started.notified() => {}
            result = &mut fut => panic!("step finished while the adapter was hung: {result:?}"),
        }
    }
    assert_eq!(adapter.executes(), 1);

    let persisted = store
        .load("cancel-run")
        .await
        .expect("posture checkpoint was persisted before dispatch");
    assert!(persisted.has_pending_cleanup());
    assert!(!persisted.held_input_ready());
    let held = persisted.held_input.as_ref().expect("held input record");
    assert_eq!(held.cleanup, CleanupState::Pending);
    assert_eq!(held.backend.as_deref(), Some("fake_native"));
    assert_eq!(persisted.backend.as_deref(), Some("fake_native"));
    assert_eq!(persisted.mutation_epoch, 1);

    // Next process: load the checkpoint, restore its posture, and fail
    // cleanup once. Input must remain blocked without reaching dispatch.
    let resumed_adapter = SafetyAdapter::new();
    resumed_adapter.set_cleanup(CleanupBehavior::Error);
    let resumed_store = Arc::new(RunStore::with_dir(dir.path().to_path_buf()));
    let resumed_checkpointer =
        Arc::new(RunCheckpointer::new(resumed_store.clone(), persisted.clone()));
    let resumed = fast_session(resumed_adapter.clone()).with_posture_sink(resumed_checkpointer);
    resumed
        .adopt_resume_posture(persisted.resume_mutation_epoch(), persisted.held_input.clone())
        .await;
    assert!(!resumed.input_ready().await);
    assert!(resumed.pending_cleanup().await.is_some());
    assert!(
        resumed
            .state
            .lock()
            .await
            .held_input
            .recorded_at_ms
            .is_some(),
        "a legacy resumed hold gets a max-age clock at resume"
    );

    let refused = resumed
        .execute(coordinate_click())
        .await
        .expect("refusal outcome");
    let evidence = refused.evidence.expect("evidence");
    assert_eq!(evidence.preflight_refusal.expect("refusal").code, "held_input_pending");
    assert_eq!(resumed_adapter.executes(), 0, "resume must not dispatch while pending");
    let still_pending = resumed_store
        .load("cancel-run")
        .await
        .expect("posture remains persisted");
    assert!(still_pending.has_pending_cleanup());

    // Once cleanup is confirmed the next action may dispatch, and the
    // completed gesture clears the persisted pending state.
    resumed_adapter.set_cleanup(CleanupBehavior::Completed);
    let allowed = resumed
        .execute(coordinate_click())
        .await
        .expect("allowed after cleanup");
    assert!(allowed.result.success);
    assert_eq!(resumed_adapter.executes(), 1);
    let cleared = resumed_store
        .load("cancel-run")
        .await
        .expect("cleared posture persisted");
    assert!(!cleared.has_pending_cleanup());
    assert!(cleared.held_input_ready());
}

fn isolated_hover() -> DesktopAction {
    DesktopAction::Hover {
        target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
    }
}

fn isolated_binding(backend: &str) -> ObservationBinding {
    ObservationBinding {
        backend: Some(backend.to_string()),
        observation_seq: 1,
        display_id: Some("isolated-display".to_string()),
        display_bounds: Some(Rect::new(0, 0, 100, 100)),
        display_scale: 1.0,
        coordinate_space_known: true,
        ..Default::default()
    }
}

fn approved_session<A: ComputerAdapter + 'static>(
    adapter: Arc<A>,
    approved_by: &str,
) -> ComputerSession {
    ComputerSession::new(adapter)
        .with_desktop_authority(crate::authority::DesktopAuthority::new())
        .with_config(SessionConfig {
            settle: SettleConfig {
                initial_delay_ms: 0,
                poll_interval_ms: 0,
                max_rounds: 1,
                stable_threshold: 0.5,
                min_window_ms: 0,
            },
            approved_by: approved_by.to_string(),
            ..SessionConfig::default()
        })
}

/// An isolated target may not skip approval for an effectful action, even a
/// non-mutating one (hover is not a screen mutation, but it moves the remote
/// pointer). With no approval provenance it is refused before preflight or
/// dispatch.
#[tokio::test]
async fn isolated_effectful_action_without_approval_is_refused_before_preflight() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.isolation_target = crate::IsolationTarget::SshRemote;
    let adapter = Arc::new(adapter);
    let session = fast_session(adapter.clone());

    let outcome = session
        .execute(isolated_hover())
        .await
        .expect("refusal outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.dispatched, Some(false));
    assert_eq!(evidence.preflight_refusal.expect("refusal").code, "isolation_approval_required");
    assert_eq!(adapter.preflight_calls(), 0, "refused before preflight");
    assert_eq!(adapter.executes(), 0, "refused before dispatch");
    assert_eq!(session.mutation_epoch().await, 0);
    assert!(session.pending_cleanup().await.is_none());
    assert!(session.input_ready().await);
}

/// With approval provenance and a published binding, an isolated effectful
/// non-mutating action goes through preflight, advances the mutation epoch,
/// and completes its held-input record.
#[tokio::test]
async fn isolated_effectful_action_with_approval_runs_preflight_and_dispatch() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.isolation_target = crate::IsolationTarget::OsworldVm;
    *adapter.binding.lock().unwrap() = Some(isolated_binding("osworld_vm"));
    let adapter = Arc::new(adapter);
    let session = approved_session(adapter.clone(), "computer");

    let outcome = session
        .execute(isolated_hover())
        .await
        .expect("allowed outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert!(outcome.result.success);
    assert_eq!(evidence.dispatched, Some(true));
    assert_eq!(evidence.mutation_epoch, Some(1));
    assert_eq!(evidence.cleanup, Some(CleanupState::Completed));
    assert_eq!(evidence.observation.expect("binding").backend.as_deref(), Some("osworld_vm"));
    assert_eq!(adapter.preflight_calls(), 1);
    assert_eq!(adapter.executes(), 1);
    assert_eq!(session.mutation_epoch().await, 1);
    assert!(
        session.observation_binding().await.is_none(),
        "the epoch advance invalidates the prior observation"
    );
    assert!(session.input_ready().await);
}

/// A preflight refusal on an isolated target stops the action before native
/// dispatch and leaves the epoch and held-input ledger untouched.
#[tokio::test]
async fn isolated_preflight_refusal_blocks_dispatch_without_advancing_epoch() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.isolation_target = crate::IsolationTarget::HeadlessXvfb;
    *adapter.binding.lock().unwrap() = Some(isolated_binding("headless_xvfb"));
    *adapter.preflight_refusal.lock().unwrap() = Some(PreflightRefusal::new(
        "isolated_observation_required",
        "re-observe the isolated target",
    ));
    let adapter = Arc::new(adapter);
    let session = approved_session(adapter.clone(), "computer");

    let outcome = session
        .execute(isolated_hover())
        .await
        .expect("refusal outcome");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.dispatched, Some(false));
    assert_eq!(
        evidence.preflight_refusal.expect("refusal").code,
        "isolated_observation_required"
    );
    assert_eq!(adapter.preflight_calls(), 1);
    assert_eq!(adapter.executes(), 0);
    assert_eq!(session.mutation_epoch().await, 0);
    assert!(session.pending_cleanup().await.is_none());
    assert!(session.input_ready().await);
}

/// An isolated backend that cannot confirm held-input release keeps the
/// input ledger blocked after a cancelled gesture, and the next isolated
/// action is refused before preflight or dispatch.
#[tokio::test]
async fn isolated_cancelled_gesture_stays_blocked_when_cleanup_is_unknown() {
    let mut adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    adapter.isolation_target = crate::IsolationTarget::SshRemote;
    adapter.execute_behavior = ExecuteBehavior::HangThenOk;
    adapter.set_cleanup(CleanupBehavior::Unknown);
    *adapter.binding.lock().unwrap() = Some(isolated_binding("ssh_remote"));
    let adapter = Arc::new(adapter);
    let session = approved_session(adapter.clone(), "computer");

    {
        let fut = session.execute(isolated_hover());
        tokio::pin!(fut);
        tokio::select! {
            _ = adapter.started.notified() => {}
            result = &mut fut => panic!("step finished while the adapter was hung: {result:?}"),
        }
    }
    assert_eq!(adapter.executes(), 1);
    assert!(!session.input_ready().await);
    let pending = session.pending_cleanup().await.expect("pending cleanup");
    assert_eq!(pending.cleanup, CleanupState::Pending);

    let refused = session
        .execute(isolated_hover())
        .await
        .expect("refusal outcome");
    let evidence = refused.evidence.expect("evidence");
    assert_eq!(evidence.preflight_refusal.expect("refusal").code, "held_input_pending");
    assert_eq!(adapter.executes(), 1, "no second dispatch while input is held");
    assert_eq!(adapter.cleanups(), 1, "cleanup was tried once");
    assert_eq!(session.cleanup_held_input().await, CleanupState::Unknown);
    assert!(!session.input_ready().await);
}

/// A bare (non-isolated) headless adapter keeps its local behavior: no
/// approval provenance is required to run a headless test session.
#[tokio::test]
async fn local_adapter_does_not_require_isolation_approval() {
    let adapter = Arc::new(HeadlessComputerAdapter::new());
    let session = fast_session(adapter);
    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("local outcome");
    assert!(
        outcome.evidence.and_then(|e| e.preflight_refusal).is_none(),
        "local adapter must not be refused by the isolated-target gate"
    );
}

/// Two sessions sharing one `DesktopAuthority` cannot interleave input: while
/// the first is inside a mutating dispatch, the second is refused with
/// `desktop_busy` before its adapter is called.
#[tokio::test]
async fn a_second_session_is_refused_while_the_desktop_authority_is_held() {
    let authority = crate::authority::DesktopAuthority::new();

    let mut first_adapter = Arc::try_unwrap(SafetyAdapter::new()).expect("unique");
    first_adapter.execute_behavior = ExecuteBehavior::HangThenOk;
    let first_adapter = Arc::new(first_adapter);
    let first = fast_session(first_adapter.clone()).with_desktop_authority(authority.clone());

    let second_adapter = SafetyAdapter::new();
    let second = fast_session(second_adapter.clone()).with_desktop_authority(authority.clone());

    let first_task = tokio::spawn(async move { first.execute(coordinate_click()).await });
    first_adapter.started.notified().await;
    assert_eq!(first_adapter.executes(), 1);
    assert!(
        authority.current_owner().is_some(),
        "the first mutating dispatch must own the desktop"
    );

    let refused = second
        .execute_with_budget(coordinate_click(), Some(StepBudget::new(Duration::from_millis(80))))
        .await
        .expect("a busy desktop is a refusal outcome");
    let evidence = refused.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.dispatched, Some(false));
    let refusal = evidence.preflight_refusal.expect("authority refusal");
    assert!(
        matches!(
            refusal.code.as_str(),
            "desktop_busy" | "stale_observation" | "held_input_pending"
        ),
        "the second session must be refused by shared authority state: {refusal:?}"
    );
    assert_eq!(
        second_adapter.executes(),
        0,
        "the second session must not reach native dispatch"
    );

    first_task.abort();
    let _ = first_task.await;
    assert!(
        authority.current_owner().is_none(),
        "aborting the dispatch releases the authority lease"
    );
}
