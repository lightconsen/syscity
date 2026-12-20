//! Delivery mode, the disabled pre-check, and the step budget.

use super::fixtures::*;
use super::*;

#[tokio::test]
async fn background_delivery_goes_through_the_background_path() {
    let adapter = BackgroundAdapter::new(true);
    let session = background_session(&adapter);
    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("delivered");

    assert_eq!(
        adapter.recorded().await,
        vec![format!("background:Test:{:?}", click_element("e1"))],
        "no foreground click and no keystroke"
    );
    assert_eq!(outcome.result.message, "done in the background");
}

#[tokio::test]
async fn background_delivery_refuses_instead_of_taking_the_foreground() {
    // The failure this guards against: asking for background delivery and
    // getting a foreground click anyway, because the ladder "escalated".
    let adapter = BackgroundAdapter::new(false);
    let session = background_session(&adapter);
    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a refusal is an outcome, not a crash");

    assert!(adapter.recorded().await.is_empty(), "nothing was delivered");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert!(evidence.escalation.is_none(), "a refusal must not escalate");
    let recovery = evidence.recovery.expect("refusal carries a hint");
    assert!(recovery.contains("foreground"), "{recovery}");
    assert!(!outcome.result.success);
}

#[tokio::test]
async fn foreground_delivery_is_unchanged_when_it_is_asked_for() {
    let adapter = BackgroundAdapter::new(true);
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        ..SessionConfig::default()
    });
    session
        .execute(click_element("e1"))
        .await
        .expect("delivered");
    let log = adapter.recorded().await;
    assert!(log.iter().any(|entry| entry.starts_with("foreground:")), "{log:?}");
    assert!(!log.iter().any(|entry| entry.starts_with("background:")), "{log:?}");
}

// ── The disabled pre-check (§2) ──────────────────────────────────────

/// A control that said it is disabled is refused before any rung runs.
#[tokio::test]
async fn a_disabled_control_is_refused_not_clicked() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).disabled());
    let session = ladder_session(&adapter);
    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("a refusal is an outcome");

    assert!(adapter.recorded().await.is_empty(), "nothing was dispatched");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::NotDelivered);
    assert!(evidence.escalation.is_none());
    let message = outcome.result.message;
    assert!(message.contains("disabled"), "{message}");
}

/// A refusal is not a verification failure: three in a row must not
/// trigger the auto-rollback that counts failures.
#[tokio::test]
async fn repeated_refusals_do_not_count_as_failures() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).disabled());
    let session = ladder_session(&adapter);
    for _ in 0..4 {
        let outcome = session.execute(click_element("e1")).await.expect("refusal");
        assert_eq!(outcome.verification, StepVerification::Unverifiable);
        assert!(!outcome.rolled_back, "a refusal must not roll back work");
    }
}

/// An unpublished state is not a reason to refuse: refusing would skip a
/// control that is perfectly clickable.
#[tokio::test]
async fn an_unpublished_state_does_not_block_the_action() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).state_unknown());
    let session = ladder_session(&adapter);
    session
        .execute(click_element("e1"))
        .await
        .expect("the action proceeds");
    let log = adapter.recorded().await;
    assert!(!log.is_empty(), "the ladder ran: {log:?}");
}

/// A coordinate target has no element state to consult.
#[tokio::test]
async fn a_coordinate_click_is_not_pre_checked() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).disabled());
    let session = ladder_session(&adapter);
    session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
            button: crate::MouseButton::Left,
        })
        .await
        .expect("coordinates are delivered as given");
    let log = adapter.recorded().await;
    assert!(!log.is_empty(), "{log:?}");
}

// ── The step budget (§5.3) ───────────────────────────────────────────

/// A dispatch that times out when the step budget runs out is uncertain:
/// it may have reached the desktop, so it must not be retried as a refusal.
#[tokio::test]
async fn a_spent_budget_during_dispatch_is_an_uncertain_outcome() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).slow_dispatch(50));
    let session = ladder_session(&adapter);
    let outcome = session
        .execute_with_budget(click_element("e1"), Some(StepBudget::new(Duration::from_millis(20))))
        .await
        .expect("a spent budget is an outcome, not a crash");

    assert!(!outcome.result.success, "nothing was confirmed");
    assert_eq!(outcome.verification, StepVerification::Unverifiable);
    let evidence = outcome
        .evidence
        .expect("evidence travels with an uncertain outcome");
    assert_eq!(evidence.effect, ActionEffect::Unverifiable);
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::DeliveryUncertain);
    assert_eq!(evidence.retry, crate::RetryDisposition::Unsafe);
    assert!(
        evidence
            .recovery
            .as_deref()
            .is_some_and(|r| r.contains("re-observe") && r.contains("do not retry")),
        "the recovery names re-observation and no automatic retry: {:?}",
        evidence.recovery
    );
    assert!(outcome.result.message.starts_with("uncertain:"), "{}", outcome.result.message);
    assert_eq!(outcome.result.data.as_ref().unwrap()["uncertain"], true);
    assert_eq!(outcome.result.data.as_ref().unwrap()["preflight"]["result"], "proceed");
    assert!(
        adapter.recorded().await.is_empty(),
        "the timed-out call was cancelled before it could be recorded"
    );
    let budget = outcome.budget.expect("the step reports its budget");
    assert_eq!(budget["total_ms"], 20);
    assert_eq!(budget["remaining_ms"], 0);
}

/// A budget generous enough for the work changes nothing: the action is
/// delivered and verified exactly as it is without one.
#[tokio::test]
async fn a_generous_budget_leaves_the_step_unchanged() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true));
    let session = ladder_session(&adapter);
    let outcome = session
        .execute_with_budget(click_element("e1"), Some(StepBudget::new(Duration::from_secs(5))))
        .await
        .expect("delivered");

    assert!(outcome.result.success, "{}", outcome.result.message);
    assert!(!adapter.recorded().await.is_empty(), "the action ran");
    let budget = outcome.budget.expect("budget reported");
    assert_eq!(budget["total_ms"], 5000);
    assert!(budget["elapsed_ms"].as_u64().expect("elapsed") < 5000, "{budget}");
}

/// The configured ceiling works the same way, so a caller that sets it
/// once on the session does not have to pass it per call.
#[tokio::test]
async fn a_session_configured_budget_applies_to_the_step() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true).slow(50));
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_rounds: 1,
            stable_threshold: 0.5,
            min_window_ms: 0,
        },
        step_budget: Some(Duration::from_millis(20)),
        ..SessionConfig::default()
    });
    let outcome = session
        .execute(click_element("e1"))
        .await
        .expect("an outcome");
    assert!(!outcome.result.success);
    assert!(adapter.recorded().await.is_empty());
    assert_eq!(
        outcome.budget.expect("budget")["total_ms"],
        20,
        "the configured ceiling is the one reported"
    );
}

/// `wait` is the one action whose content is time: asking for longer than
/// the step has left sleeps what fits instead of overrunning the caller.
#[tokio::test]
async fn a_wait_longer_than_the_budget_is_capped() {
    let adapter = Arc::new(LadderAdapter::new("AXButton", true));
    let session = ladder_session(&adapter);
    let started = std::time::Instant::now();
    let outcome = session
        .execute_with_budget(
            DesktopAction::Wait { milliseconds: 5_000 },
            Some(StepBudget::new(Duration::from_millis(200))),
        )
        .await
        .expect("a capped wait is still a wait");
    assert!(outcome.result.success);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the wait was capped, not slept in full: {:?}",
        started.elapsed()
    );
    // The adapter is told a number it can actually sleep, not 5 s.
    let log = adapter.recorded().await;
    let waited: u64 = log
        .iter()
        .find_map(|entry| entry.strip_prefix("wait:"))
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("a capped wait reached the adapter: {log:?}"));
    assert!(waited <= 200, "sleeps what fits: {waited}");
    let budget = outcome.budget.expect("budget");
    assert!(budget["remaining_ms"].as_u64().expect("remaining") <= 5, "{budget}");
}
