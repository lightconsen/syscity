//! Session wiring for native preflight, observation bindings, input
//! readiness, protected targets and fail-closed allow-list receivers.

use super::fixtures::*;
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::types::{HitTestResult, Occluder};
use crate::{
    ActionEffect, CleanupState, DeliveryDisposition, ObservationBinding, PreflightRefusal,
    PreflightRequest, PreflightVerdict, RetryDisposition,
};

struct PreflightAdapter {
    protected: bool,
    native_supported: bool,
    ready: AtomicBool,
    cleanup_restores_ready: bool,
    cleanup_calls: AtomicUsize,
    preflight_calls: AtomicUsize,
    verdict: PreflightVerdict,
    binding: Option<ObservationBinding>,
    epoch: u64,
    app_at: Option<String>,
    active_app: Option<String>,
    window_app: Option<String>,
    hit: HitTestResult,
    requests: tokio::sync::Mutex<Vec<PreflightRequest>>,
    executes: tokio::sync::Mutex<Vec<DesktopAction>>,
}

impl PreflightAdapter {
    fn new() -> Self {
        Self {
            protected: false,
            native_supported: true,
            ready: AtomicBool::new(true),
            cleanup_restores_ready: false,
            cleanup_calls: AtomicUsize::new(0),
            preflight_calls: AtomicUsize::new(0),
            verdict: PreflightVerdict::Proceed,
            binding: None,
            epoch: 0,
            app_at: Some("Test".to_string()),
            active_app: Some("Test".to_string()),
            window_app: None,
            hit: HitTestResult::Unknown,
            requests: tokio::sync::Mutex::new(Vec::new()),
            executes: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    fn protected(mut self) -> Self {
        self.protected = true;
        self
    }

    fn without_native_preflight(mut self) -> Self {
        self.native_supported = false;
        self
    }

    fn not_ready(mut self, cleanup_restores_ready: bool) -> Self {
        self.ready = AtomicBool::new(false);
        self.cleanup_restores_ready = cleanup_restores_ready;
        self
    }

    fn with_verdict(mut self, verdict: PreflightVerdict) -> Self {
        self.verdict = verdict;
        self
    }

    fn with_binding_and_epoch(mut self, binding: ObservationBinding, epoch: u64) -> Self {
        self.binding = Some(binding);
        self.epoch = epoch;
        self
    }

    fn with_receiver(mut self, app_at: Option<&str>, active_app: Option<&str>) -> Self {
        self.app_at = app_at.map(str::to_string);
        self.active_app = active_app.map(str::to_string);
        self
    }

    fn with_hit(mut self, hit: HitTestResult) -> Self {
        self.hit = hit;
        self
    }

    fn with_window_app(mut self, app: Option<&str>) -> Self {
        self.window_app = app.map(str::to_string);
        self
    }

    fn preflight_calls(&self) -> usize {
        self.preflight_calls.load(Ordering::SeqCst)
    }

    fn cleanup_calls(&self) -> usize {
        self.cleanup_calls.load(Ordering::SeqCst)
    }

    async fn requests(&self) -> Vec<PreflightRequest> {
        self.requests.lock().await.clone()
    }

    async fn executes(&self) -> Vec<DesktopAction> {
        self.executes.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl ComputerAdapter for PreflightAdapter {
    async fn screenshot(&self, _region: Option<Rect>) -> crate::Result<Screenshot> {
        Ok(Screenshot::test_frame("preflight-test"))
    }

    async fn read_ui_tree(&self, _app: Option<&str>) -> crate::Result<Vec<UiElement>> {
        Ok(Vec::new())
    }

    async fn resolve_target(&self, target: &ClickTarget) -> crate::Result<ActionTarget> {
        let mut resolved = ActionTarget {
            point: Some(crate::Point::new(10, 20)),
            element: Some(crate::element_index::ResolvedElement {
                id: "e1".to_string(),
                role: "AXButton".to_string(),
                label: Some("Save".to_string()),
                center: Some(crate::Point::new(10, 20)),
                bounds: Some(Rect::new(0, 0, 20, 40)),
                path: Vec::new(),
                // Declared as supporting no accessibility actions so the click
                // starts on the pixel rung, where hit-test and preflight run.
                actions: Some(Vec::new()),
                enabled: Tri::Known(true),
                protected: self.protected,
            }),
            app: Some("Test".to_string()),
            snapshot: None,
        };
        if let ClickTarget::Coordinate(point) = target {
            resolved.point = Some(*point);
        }
        Ok(resolved)
    }

    async fn execute(&self, action: DesktopAction) -> crate::Result<ActionResult> {
        self.executes.lock().await.push(action);
        Ok(ActionResult::success("clicked"))
    }

    async fn wait_for(&self, _condition: WaitCondition, _timeout: Duration) -> crate::Result<bool> {
        Ok(true)
    }

    async fn hit_test(
        &self,
        _point: crate::Point,
        _target: Option<&ActionTarget>,
    ) -> HitTestResult {
        self.hit.clone()
    }

    async fn active_app(&self) -> Option<String> {
        self.active_app.clone()
    }

    async fn application_at(&self, _point: crate::Point) -> Option<String> {
        self.app_at.clone()
    }

    async fn window_app(&self, _title_pattern: &str) -> Option<String> {
        self.window_app.clone()
    }

    async fn display_geometry(&self) -> crate::Result<crate::DisplayGeometry> {
        Ok(crate::DisplayGeometry::new(vec![
            crate::DisplayInfo::new(0, 0, 100, 100).primary()
        ]))
    }

    fn observation_binding(&self) -> Option<ObservationBinding> {
        self.binding.clone()
    }

    fn mutation_epoch(&self) -> u64 {
        self.epoch
    }

    async fn preflight(&self, request: &PreflightRequest) -> crate::Result<PreflightVerdict> {
        self.preflight_calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().await.push(request.clone());
        Ok(self.verdict.clone())
    }

    fn native_preflight_supported(&self) -> bool {
        self.native_supported
    }

    fn input_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    async fn cleanup_input(
        &self,
        _binding: Option<&ObservationBinding>,
    ) -> crate::Result<CleanupState> {
        self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
        if self.cleanup_restores_ready {
            self.ready.store(true, Ordering::SeqCst);
        }
        Ok(if self.ready.load(Ordering::SeqCst) {
            CleanupState::Completed
        } else {
            CleanupState::Unknown
        })
    }
}

fn session_for(adapter: &Arc<PreflightAdapter>, allow_apps: Vec<&str>) -> ComputerSession {
    ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        verify: false,
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        allow_apps: crate::app_scope::AppAllowlist::new(
            allow_apps.into_iter().map(str::to_string).collect(),
        ),
        ..SessionConfig::default()
    })
}

fn coordinate_click() -> DesktopAction {
    DesktopAction::Click {
        target: ClickTarget::Coordinate(crate::Point::new(10, 20)),
        button: MouseButton::Left,
    }
}

#[tokio::test]
async fn a_preflight_refusal_blocks_dispatch_and_carries_structured_reasons() {
    let occluder = Occluder::new("AXSheet", Some("Save changes?".to_string()));
    let verdict = PreflightVerdict::Refused(
        PreflightRefusal::new(
            crate::platform_linux::preflight::STALE_OBSERVATION,
            "re-observe the screen and resolve the target again before acting",
        )
        .with_occluder(occluder.clone())
        .with_current_app(Some("Finder".to_string())),
    );
    let binding = ObservationBinding::new("x11_native")
        .with_display("x11:display:primary", Rect::new(0, 0, 100, 100), 1.0)
        .with_generation(9);
    let adapter = Arc::new(
        PreflightAdapter::new()
            .with_verdict(verdict)
            .with_binding_and_epoch(binding.clone(), 7),
    );
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a preflight refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(
        adapter.executes().await.is_empty(),
        "native execute must not run after a preflight refusal"
    );
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    assert_eq!(evidence.occluder.as_ref(), Some(&occluder));
    assert!(
        evidence
            .recovery
            .as_deref()
            .is_some_and(|r| r.contains("re-observe")),
        "{:?}",
        evidence.recovery
    );
    assert!(evidence.escalation.is_none());

    let data = outcome.result.data.expect("structured refusal data");
    assert_eq!(data["refusal_code"], crate::platform_linux::preflight::STALE_OBSERVATION);
    assert_eq!(data["current_app"], "Finder");
    assert_eq!(data["occluder"]["role"], "AXSheet");

    let requests = adapter.requests().await;
    assert!(!requests.is_empty(), "preflight was consulted");
    let request = &requests[0];
    assert_eq!(request.expected_epoch, 7);
    assert_eq!(request.binding.as_ref(), Some(&binding));
    assert_eq!(
        request
            .target
            .as_ref()
            .and_then(|target| target.element.as_ref())
            .map(|element| element.id.as_str()),
        Some("e1")
    );
}

#[tokio::test]
async fn an_adapter_without_native_preflight_keeps_its_own_command_path() {
    let adapter = Arc::new(
        PreflightAdapter::new()
            .without_native_preflight()
            .with_verdict(PreflightVerdict::Refused(PreflightRefusal::new(
                crate::platform_linux::preflight::PROVIDER_UNAVAILABLE,
                "remote helper has no local observation provider",
            ))),
    );
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("the remote-style path still dispatches");

    assert_eq!(
        adapter.preflight_calls(),
        0,
        "the local preflight gate is skipped for remote adapters"
    );
    assert_eq!(adapter.executes().await.len(), 1, "execute ran once");
    assert!(outcome.result.success);
}

#[tokio::test]
async fn a_protected_control_is_refused_before_any_rung_is_dispatched() {
    let adapter = Arc::new(PreflightAdapter::new().protected());
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a protected refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty());
    assert_eq!(adapter.preflight_calls(), 0, "session refuses before preflight");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    let data = outcome.result.data.expect("refusal data");
    assert_eq!(data["refusal_code"], crate::platform_linux::preflight::PROTECTED_CONTROL);
    assert!(
        outcome.result.message.contains("protected control"),
        "{}",
        outcome.result.message
    );
}

#[tokio::test]
async fn pending_held_input_blocks_dispatch_when_cleanup_cannot_ready_the_backend() {
    let adapter = Arc::new(PreflightAdapter::new().not_ready(false));
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a cleanup refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty());
    assert_eq!(adapter.cleanup_calls(), 1, "cleanup was attempted");
    assert_eq!(adapter.preflight_calls(), 0, "preflight does not run while input is blocked");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
    let data = outcome.result.data.expect("refusal data");
    assert_eq!(data["refusal_code"], crate::platform_linux::preflight::STALE_OBSERVATION);
    assert!(outcome.result.message.contains("held input"), "{}", outcome.result.message);
}

#[tokio::test]
async fn cleanup_that_confirms_input_ready_lets_the_action_proceed() {
    let adapter = Arc::new(PreflightAdapter::new().not_ready(true));
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("cleanup unblocks the step");

    assert_eq!(adapter.cleanup_calls(), 1, "pending input was cleaned once");
    assert!(adapter.preflight_calls() >= 1, "preflight runs after cleanup");
    assert_eq!(adapter.executes().await.len(), 1, "the click was dispatched");
    assert!(outcome.result.success);
}

#[tokio::test]
async fn allowlist_refuses_an_unresolved_receiver_fail_closed() {
    let adapter = Arc::new(PreflightAdapter::new().with_receiver(None, None));
    let session = session_for(&adapter, vec!["Safari"]);

    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("allowlist refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty());
    assert_eq!(
        outcome.result.data.expect("refusal data")["refusal_code"],
        crate::app_scope::ALLOWLIST_UNRESOLVED
    );
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
}

#[tokio::test]
async fn allowlist_refuses_a_receiver_that_is_not_listed() {
    let adapter = Arc::new(PreflightAdapter::new().with_receiver(Some("Finder"), Some("Finder")));
    let session = session_for(&adapter, vec!["Safari"]);

    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("allowlist refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty());
    let data = outcome.result.data.expect("refusal data");
    assert_eq!(data["refusal_code"], crate::app_scope::ALLOWLIST_DENIED);
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
}

#[tokio::test]
async fn allowlist_admits_a_coordinate_click_when_the_receiver_is_listed() {
    let adapter = Arc::new(PreflightAdapter::new().with_receiver(Some("Safari"), Some("Safari")));
    let session = session_for(&adapter, vec!["Safari"]);

    let outcome = session
        .execute(coordinate_click())
        .await
        .expect("listed receiver is allowed");

    assert!(outcome.result.success);
    assert_eq!(adapter.executes().await.len(), 1);
}

#[tokio::test]
async fn allowlist_checks_window_actions_against_the_windows_owning_app() {
    let adapter = Arc::new(PreflightAdapter::new().with_window_app(Some("Finder")));
    let session = session_for(&adapter, vec!["Safari"]);

    let outcome = session
        .execute(DesktopAction::ActivateWindow {
            title_pattern: "Safari".to_string(),
        })
        .await
        .expect("allowlist refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty(), "the window action was not sent");
    let data = outcome.result.data.expect("refusal data");
    assert_eq!(data["refusal_code"], crate::app_scope::ALLOWLIST_DENIED);
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
}

#[tokio::test]
async fn allowlist_refuses_window_actions_without_an_owning_app_fail_closed() {
    let adapter = Arc::new(PreflightAdapter::new().with_window_app(None));
    let session = session_for(&adapter, vec!["Safari"]);

    let outcome = session
        .execute(DesktopAction::CloseWindow {
            title_pattern: "Safari".to_string(),
        })
        .await
        .expect("allowlist refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty());
    let data = outcome.result.data.expect("refusal data");
    assert_eq!(data["refusal_code"], crate::app_scope::ALLOWLIST_UNRESOLVED);
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.retry, RetryDisposition::Safe);
}

#[tokio::test]
async fn a_named_occluder_from_hit_test_refuses_the_pixel_rung() {
    let occluder = Occluder::new("AXSheet", Some("Save changes?".to_string()));
    let adapter =
        Arc::new(PreflightAdapter::new().with_hit(HitTestResult::InterceptedBy(occluder.clone())));
    let session = session_for(&adapter, Vec::new());

    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("an occlusion refusal is an outcome");

    assert!(!outcome.result.success);
    assert!(adapter.executes().await.is_empty(), "the pixel click never dispatched");
    let evidence = outcome.evidence.expect("occlusion evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, DeliveryDisposition::NotDelivered);
    assert_eq!(evidence.occluder, Some(occluder));
    assert!(outcome.result.message.contains("Save changes?"), "{}", outcome.result.message);
}
