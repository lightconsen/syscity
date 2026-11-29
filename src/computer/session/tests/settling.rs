//! Settling: a repaint that lands late, and a change away from the target.

use super::fixtures::*;
use super::*;

/// A repaint that lands after the first couple of polls must still be
/// seen. The bug this pins: the settle loop compared consecutive frames
/// only, so two captures taken before the paint agreed with each other,
/// the loop declared the screen settled, and the step reported "0.0%
/// changed in pixels" — to the model, "your click did nothing".
///
/// Measured on WebKitGTK in the bench image: a context menu that a
/// right-click opens lands 205 ms after the click on a good run and
/// 1.4 s on a slow one, against a window of 150 ms + 3 x 120 ms.
#[tokio::test]
async fn a_repaint_that_lands_after_the_first_polls_is_still_seen() {
    let adapter = Arc::new(LatePaintingAdapter::new(Duration::from_millis(400)));
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 50,
            poll_interval_ms: 50,
            max_rounds: 30,
            stable_threshold: 0.5,
            min_window_ms: 1_200,
        },
        ..SessionConfig::default()
    });

    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::computer::Point::new(10, 10)),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    assert!(
        adapter.captures() > 3,
        "kept polling past the pre-paint agreements, saw {} captures",
        adapter.captures()
    );
    let diff = outcome.diff.expect("a diff");
    assert!(
        diff.has_meaningful_changes(),
        "the late repaint is the change: {}",
        diff.summary()
    );
    assert_eq!(
        outcome.verification,
        StepVerification::Verified,
        "a repaint is a working action: {}",
        diff.summary()
    );
}

/// The counterpart: an action that really does nothing must still be
/// reported as nothing. The floor is a window, not a promise.
#[tokio::test]
async fn a_screen_that_never_repaints_is_still_reported_as_unchanged() {
    // A paint time longer than any window this test allows.
    let adapter = Arc::new(LatePaintingAdapter::new(Duration::from_secs(30)));
    let session = ComputerSession::new(adapter.clone()).with_config(SessionConfig {
        settle: SettleConfig {
            initial_delay_ms: 10,
            poll_interval_ms: 10,
            max_rounds: 40,
            stable_threshold: 0.5,
            min_window_ms: 120,
        },
        ..SessionConfig::default()
    });

    let started = std::time::Instant::now();
    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::computer::Point::new(10, 10)),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the window ends the search instead of polling forever: {:?}",
        started.elapsed()
    );
    let diff = outcome.diff.expect("a diff");
    assert!(!diff.has_meaningful_changes(), "{}", diff.summary());
    assert_eq!(outcome.verification, StepVerification::Failed);
}

/// The user-facing bug this pins: "the click aimed correctly" and "the
/// click took effect" used to be one answer, because verification only
/// asked whether the screen changed at all. A corner repaint counted as
/// proof that a click at (10,10) worked.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_change_far_from_the_click_does_not_verify_it() {
    let adapter = Arc::new(CornerPaintingAdapter::new(Rect::new(150, 150, 32, 32)));
    let session = corner_session(&adapter);
    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::computer::Point::new(10, 10)),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    let diff = outcome.diff.expect("a diff");
    assert!(diff.has_meaningful_changes(), "the screen did change: {}", diff.summary());
    assert!(diff.evidences_action(false), "and the diff knows it");
    assert_eq!(
        diff.aim.as_ref().map(|aim| aim.at_target),
        Some(false),
        "but not where the click aimed"
    );
    assert_eq!(
        outcome.verification,
        StepVerification::Unverifiable,
        "a change elsewhere is not this click working, and it is not proof it \
         failed either: {}",
        diff.summary()
    );
    assert_eq!(
        session.consecutive_failures().await,
        0,
        "an unattributed change must not accumulate as a failure"
    );
    assert!(
        diff.summary_for_action(false).contains("elsewhere"),
        "the model is told where the change was: {}",
        diff.summary_for_action(false)
    );
}

/// The control: the same adapter, the repaint under the click. The aim
/// test must not turn a working click into a failure.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_change_under_the_click_verifies_it() {
    let adapter = Arc::new(CornerPaintingAdapter::new(Rect::new(0, 0, 32, 32)));
    let session = corner_session(&adapter);
    let outcome = session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::computer::Point::new(10, 10)),
            button: MouseButton::Left,
        })
        .await
        .expect("an outcome");

    let diff = outcome.diff.expect("a diff");
    assert_eq!(diff.aim.as_ref().map(|aim| aim.at_target), Some(true));
    assert_eq!(outcome.verification, StepVerification::Verified, "{}", diff.summary());
}
