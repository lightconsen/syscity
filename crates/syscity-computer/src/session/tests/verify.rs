//! Three-state verification, failure accounting, and the evidence a driver
//! verdict becomes.

use super::fixtures::*;
use super::*;

#[tokio::test]
async fn a_check_that_cannot_run_establishes_nothing() {
    // The bug this replaces: the old diff check answered `true` when it had
    // no screenshots to compare, so "could not tell" and "it worked" were
    // the same answer.
    let session = headless_session();
    let (outcome, diff) = session
        .verify_by_diff(&DesktopAction::Screenshot { region: None }, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(outcome, StepVerification::Unverifiable);
    assert!(diff.is_none());
    assert!(!outcome.verified(), "unverifiable is not verified");

    // An empty screenshot is the same situation: nothing to compare.
    let empty = Screenshot::new(String::new(), 0, 0);
    let (outcome, _) = session
        .verify_by_diff(
            &DesktopAction::Screenshot { region: None },
            None,
            Some(&empty),
            Some(&empty),
            None,
        )
        .await
        .unwrap();
    assert_eq!(outcome, StepVerification::Unverifiable);
}

#[tokio::test]
async fn an_action_with_no_check_is_unverifiable_not_successful() {
    // `_ => Ok(true)` was a claim of success that nothing had established.
    let session = headless_session();
    let (outcome, _, _) = session
        .verify_step(
            &DesktopAction::GetSystemStatus,
            &ActionResult::success(""),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(outcome, StepVerification::Unverifiable);
}

#[tokio::test]
async fn an_unverifiable_step_moves_no_counter() {
    let session = headless_session();
    session
        .account(
            &DesktopAction::GetSystemStatus,
            &ActionResult::success("ok"),
            StepVerification::Unverifiable,
            ActionEffect::Unverifiable,
        )
        .await;
    assert_eq!(session.consecutive_failures().await, 0);
    assert_eq!(session.last_verification().await, Some(StepVerification::Unverifiable));
}

#[tokio::test]
async fn failures_accumulate_and_verified_resets() {
    let session = headless_session();
    for _ in 0..2 {
        session
            .account(
                &DesktopAction::Type {
                    text: "x".into(),
                    target: None,
                    replace: false,
                    interval_ms: None,
                },
                &ActionResult::error("boo"),
                StepVerification::Failed,
                ActionEffect::SuspectedNoop,
            )
            .await;
    }
    assert_eq!(session.consecutive_failures().await, 2);

    session
        .account(
            &DesktopAction::Type {
                text: "x".into(),
                target: None,
                replace: false,
                interval_ms: None,
            },
            &ActionResult::success("ok"),
            StepVerification::Verified,
            ActionEffect::Confirmed,
        )
        .await;
    assert_eq!(session.consecutive_failures().await, 0);
}

#[test]
fn a_failed_ax_action_escalates_to_pixels() {
    let driver = crate::ActionEvidence::new(Rung::AxAction, ActionEffect::Confirmed);
    let evidence = score_evidence(StepVerification::Failed, Some(&driver));
    assert_eq!(evidence.effect, ActionEffect::SuspectedNoop);
    assert_eq!(evidence.escalation, Some(Escalation::Px));
}

#[test]
fn an_unchecked_ax_action_is_not_promoted_to_confirmed() {
    // The AX action reported no error, but nothing observed its effect:
    // "unverifiable" must stay unverifiable rather than become Confirmed.
    let driver = crate::ActionEvidence::new(Rung::AxAction, ActionEffect::Confirmed);
    let evidence = score_evidence(StepVerification::Unverifiable, Some(&driver));
    assert_eq!(evidence.effect, ActionEffect::Unverifiable);
    assert_eq!(evidence.delivery, crate::DeliveryDisposition::DeliveredUnverified);
    assert_eq!(evidence.escalation, None);
}

#[test]
fn an_unchecked_pixel_click_offers_foreground() {
    let evidence = score_evidence(StepVerification::Unverifiable, None);
    assert_eq!(evidence.effect, ActionEffect::Unverifiable);
    assert_eq!(evidence.escalation, Some(Escalation::Foreground));
}

#[test]
fn a_verified_action_needs_no_escalation() {
    let evidence = score_evidence(
        StepVerification::Verified,
        Some(&crate::ActionEvidence::new(Rung::Pixel, ActionEffect::Unverifiable)),
    );
    assert_eq!(evidence.effect, ActionEffect::Confirmed);
    assert!(evidence.escalation.is_none());
}

#[tokio::test]
async fn notes_replace_by_key_and_survive_reads() {
    let session = headless_session();
    session.note("invoice_id", "INV-1").await;
    session.note("invoice_id", "INV-2").await;
    session.note("total", "42.00").await;
    let notes = session.notes().await;
    assert_eq!(notes.len(), 2);
    assert!(notes
        .iter()
        .any(|n| n.key == "invoice_id" && n.value == "INV-2"));
    assert!(render_notes(&notes).contains("total = 42.00"));
}

#[tokio::test]
async fn reset_clears_counters_and_notes() {
    let session = headless_session();
    session.note("k", "v").await;
    session
        .account(
            &DesktopAction::Type {
                text: "x".into(),
                target: None,
                replace: false,
                interval_ms: None,
            },
            &ActionResult::error("boo"),
            StepVerification::Failed,
            ActionEffect::SuspectedNoop,
        )
        .await;
    session.reset().await;
    assert_eq!(session.consecutive_failures().await, 0);
    assert!(session.notes().await.is_empty());
}

#[test]
fn a_partial_driver_verdict_is_not_turned_into_a_noop() {
    let driver = crate::ActionEvidence::new(Rung::Pixel, ActionEffect::Partial);
    let evidence = score_evidence(StepVerification::Failed, Some(&driver));
    assert_eq!(evidence.effect, ActionEffect::Partial);
    assert!(evidence.escalation.is_none(), "partial must not escalate");
    assert!(!evidence.effect.should_escalate());
    assert!(evidence.effect.needs_inspection());
}

#[test]
fn a_refused_driver_verdict_never_offers_another_rung() {
    let driver = crate::ActionEvidence::new(Rung::AxAction, ActionEffect::Refused);
    let evidence = score_evidence(StepVerification::Unverifiable, Some(&driver));
    assert_eq!(evidence.effect, ActionEffect::Refused);
    assert!(evidence.escalation.is_none());
}

#[tokio::test]
async fn an_action_that_cannot_resolve_is_refused_with_a_hint() {
    let session = ComputerSession::new(Arc::new(StaleAdapter));
    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::ElementId("s00000001:0.1".to_string()),
            button: MouseButton::Left,
        })
        .await
        .expect("a refusal is an outcome, not a crash");
    let evidence = outcome.evidence.expect("evidence");
    assert_eq!(evidence.effect, ActionEffect::Refused);
    let recovery = evidence.recovery.expect("refusals carry a recovery hint");
    assert!(recovery.contains("re-read the UI tree"), "{recovery}");
    // A refusal delivered nothing, so it is neither verified nor failed:
    // counting it as a failure is how three refusals in a row rolled back
    // work that was fine.
    assert_eq!(outcome.verification, StepVerification::Unverifiable);
    assert!(!outcome.rolled_back);
    assert!(!outcome.result.success);
    assert!(outcome.result.message.contains("refused"));
    assert!(outcome.result.message.contains(recovery.as_str()));
}

#[test]
fn only_actionable_errors_become_refusals() {
    assert!(refusal_recovery(&ComputerError::StaleElement("x".into())).is_some());
    assert!(refusal_recovery(&ComputerError::AccessibilityDenied)
        .unwrap()
        .contains("Accessibility permission"));
    // A timeout may succeed on retry; calling it a refusal would tell the
    // caller to stop trying when it should try again.
    assert!(refusal_recovery(&ComputerError::Timeout).is_none());
    assert!(refusal_recovery(&ComputerError::ToolFailed("x".into())).is_none());
}

#[cfg(feature = "vision")]
#[tokio::test]
async fn undecodable_frames_are_unverifiable_not_verified_or_failed() {
    let session = ComputerSession::new(Arc::new(crate::headless::HeadlessComputerAdapter::new()));
    let before = Screenshot::new("not a png".to_string(), 100, 100);
    let after = Screenshot::new("also not a png".to_string(), 100, 100);
    let (verdict, diff) = session
        .verify_by_diff(
            &DesktopAction::Click {
                target: ClickTarget::Coordinate(crate::Point::new(10, 10)),
                button: MouseButton::Left,
            },
            None,
            Some(&before),
            Some(&after),
            None,
        )
        .await
        .expect("a verdict");
    assert_eq!(verdict, StepVerification::Unverifiable);
    assert!(diff.expect("a diff").pixel.decode_failed);
}
