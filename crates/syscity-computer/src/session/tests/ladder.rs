//! The ladder: activation keys, the keyboard rung, and the page rung.

use super::fixtures::*;
use super::*;

// ── Keyboard rung and the typing ladder ──────────────────────────────

#[test]
fn activation_keys_follow_the_control_role() {
    for role in [
        "button",
        "AXButton",
        "check box",
        "AXCheckBox",
        "radio button",
        "switch",
        "toggle",
        "tab",
        "tab item",
        "pop up button",
        "segmented control",
    ] {
        assert_eq!(activation_key(role), "space", "{role} answers to Space");
    }
    for role in ["link", "menu item", "row", "text field", "unknown"] {
        assert_eq!(activation_key(role), "enter", "{role} answers to Return");
    }
}

#[tokio::test]
async fn the_keyboard_rung_presses_the_key_the_control_answers_to() {
    for (role, key) in [("check box", "space"), ("link", "enter")] {
        let adapter = Arc::new(LadderAdapter::new(role, true));
        let session = ladder_session(&adapter);
        session
            .dispatch(
                &DesktopAction::Click {
                    target: ClickTarget::ElementId("e1".to_string()),
                    button: MouseButton::Left,
                },
                Rung::Keyboard,
                &StepBudget::unlimited(),
            )
            .await
            .expect("keyboard rung");
        let expected = format!("key:{key}");
        assert_eq!(adapter.recorded().await.last().map(String::as_str), Some(expected.as_str()));
    }
}

#[tokio::test]
async fn typing_pushes_the_value_through_accessibility_when_it_can() {
    let adapter = Arc::new(LadderAdapter::new("text field", true));
    let session = ladder_session(&adapter);
    let outcome = session
        .execute(DesktopAction::Type {
            text: "42".to_string(),
            target: Some(ClickTarget::ElementId("e1".to_string())),
            replace: false,
            interval_ms: None,
        })
        .await
        .expect("typed");
    assert_eq!(
        adapter.recorded().await,
        vec!["set_value:42".to_string()],
        "no click and no keystroke when the value can be set directly"
    );
    assert_eq!(outcome.evidence.expect("evidence").rung, Rung::AxAction);
}

#[tokio::test]
async fn typing_falls_back_to_focusing_the_field_then_typing() {
    let adapter = Arc::new(LadderAdapter::new("text field", false));
    let session = ladder_session(&adapter);
    let outcome = session
        .execute(DesktopAction::Type {
            text: "42".to_string(),
            target: Some(ClickTarget::ElementId("e1".to_string())),
            replace: false,
            interval_ms: None,
        })
        .await
        .expect("typed");
    let log = adapter.recorded().await;
    assert!(
        log.iter().any(|entry| entry.starts_with("click:")),
        "the field is clicked before typing: {log:?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("type:42"));
    assert_eq!(outcome.evidence.expect("evidence").rung, Rung::Pixel);
}

#[tokio::test]
async fn typing_without_a_target_types_into_the_current_focus() {
    let adapter = Arc::new(LadderAdapter::new("text field", true));
    let session = ladder_session(&adapter);
    session
        .execute(DesktopAction::Type {
            text: "42".to_string(),
            target: None,
            replace: false,
            interval_ms: None,
        })
        .await
        .expect("typed");
    assert_eq!(
        adapter.recorded().await,
        vec!["type:42".to_string()],
        "no target means no click and no set_value"
    );
}

#[tokio::test]
async fn typing_options_reach_the_adapter_on_blind_and_pixel_rungs() {
    let adapter = Arc::new(LadderAdapter::new("text field", false));
    let session = ladder_session(&adapter);
    session
        .execute(DesktopAction::Type {
            text: "hi".to_string(),
            target: None,
            replace: true,
            interval_ms: Some(25),
        })
        .await
        .expect("blind type with options");
    assert_eq!(
        adapter.recorded().await,
        vec!["type:hi:replace=true:interval=Some(25)".to_string()]
    );

    session
        .execute(DesktopAction::Type {
            text: "pow".to_string(),
            target: Some(ClickTarget::ElementId("e1".to_string())),
            replace: true,
            interval_ms: Some(10),
        })
        .await
        .expect("field type with options");
    let log = adapter.recorded().await;
    assert!(log.iter().any(|entry| entry.starts_with("click:")), "{log:?}");
    assert_eq!(log.last().map(String::as_str), Some("type:pow:replace=true:interval=Some(10)"));
}

#[tokio::test]
async fn invalid_timing_options_are_refused_before_dispatch() {
    let adapter = Arc::new(LadderAdapter::new("text field", true));
    let session = ladder_session(&adapter);
    let error = session
        .execute(DesktopAction::Type {
            text: "x".to_string(),
            target: None,
            replace: false,
            interval_ms: Some(crate::types::MAX_TYPE_INTERVAL_MS + 1),
        })
        .await
        .expect_err("out-of-range interval is refused");
    assert!(error.to_string().contains("interval_ms"), "{error}");
    assert!(adapter.recorded().await.is_empty(), "nothing reached the adapter");
}

#[tokio::test]
async fn a_semantic_action_walks_only_the_accessibility_rung() {
    let adapter = Arc::new(LadderAdapter::new("toggle", true));
    let session = ladder_session(&adapter);
    let outcome = session
        .execute(DesktopAction::Semantic {
            target: ClickTarget::ElementId("e1".to_string()),
            action: crate::AxAction::Toggle,
        })
        .await
        .expect("semantic action");
    assert!(outcome.result.success);
    assert_eq!(
        adapter.recorded().await,
        vec!["semantic:toggle".to_string()],
        "no pixel click or keyboard fallback for an explicit semantic action"
    );
    assert_eq!(outcome.evidence.expect("evidence").rung, Rung::AxAction);
}

// ── Page rung ────────────────────────────────────────────────────────

/// A page that answers whatever it is asked, recording the question.
struct FakePage {
    log: tokio::sync::Mutex<Vec<String>>,
}

impl FakePage {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            log: tokio::sync::Mutex::new(Vec::new()),
        })
    }

    async fn recorded(&self) -> Vec<String> {
        self.log.lock().await.clone()
    }
}

#[async_trait::async_trait]
impl PageActor for FakePage {
    async fn act(
        &self,
        owner: &str,
        target: &PageTarget,
        action: PageAction,
    ) -> crate::Result<ActionResult> {
        self.log
            .lock()
            .await
            .push(format!("{owner}:{}:{:?}:{action:?}", target.role, target.label));
        Ok(ActionResult::success("done")
            .with_evidence(ActionEvidence::new(Rung::Page, ActionEffect::Confirmed)))
    }
}

#[tokio::test]
async fn the_page_rung_is_the_last_resort_for_a_named_element() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter).with_page(FakePage::new(), "conv-1");
    assert_eq!(
        session.ladder_for(&click_element("e1")).await,
        vec![Rung::AxAction, Rung::Pixel, Rung::Keyboard, Rung::Page]
    );
}

#[tokio::test]
async fn a_session_without_a_page_stops_at_the_keyboard_rung() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter);
    let ladder = session.ladder_for(&click_element("e1")).await;
    assert!(!ladder.contains(&Rung::Page), "{ladder:?}");

    // Dispatching it anyway must refuse, not fall through to a blind
    // click: "no page" is not "the pixel rung again".
    let error = session
        .dispatch(&click_element("e1"), Rung::Page, &StepBudget::unlimited())
        .await
        .expect_err("no page is attached");
    assert!(matches!(error, ComputerError::UnsupportedPlatform(_)));
}

#[tokio::test]
async fn a_coordinate_has_no_name_to_ask_the_page_about() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter).with_page(FakePage::new(), "conv-1");
    let ladder = session
        .ladder_for(&DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
            button: MouseButton::Left,
        })
        .await;
    assert_eq!(ladder, vec![Rung::Pixel]);
}

/// A probe is not a click that lost its nerve.
///
/// The default treatment for a named element starts at `AxAction`, whose
/// "click" is `AXPress` — so a hover given that ladder would press the
/// control it was only looking at, and the measurement would have caused
/// the event it was trying to predict. Hover and its move-away get the
/// pixel rung and nothing else, named element or not.
#[tokio::test]
async fn a_hover_only_ever_runs_the_pixel_rung() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter).with_page(FakePage::new(), "conv-1");

    for action in [
        DesktopAction::Hover {
            target: ClickTarget::ElementId("e1".to_string()),
        },
        DesktopAction::Hover {
            target: ClickTarget::Coordinate(crate::Point::new(5, 5)),
        },
        DesktopAction::PointerMove { to: crate::Point::new(5, 5) },
    ] {
        let ladder = session.ladder_for(&action).await;
        assert_eq!(ladder, vec![Rung::Pixel], "{action:?} → {ladder:?}");
    }
}

/// A hover's tooltip is cleaned up by the session, not by the model.
///
/// The prompt used to carry this as a rule ("after a hover, move the
/// pointer away"). A rule is something the model can forget, and a model
/// that forgets cannot tell: the tooltip it opened looks like part of the
/// screen. The session knows the pointer is still on the probe, so it
/// moves it off before the next real step and the next capture is of the
/// screen rather than of the probe's own wake.
#[tokio::test]
async fn the_step_after_a_hover_parks_the_pointer_first() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter);

    session
        .execute(DesktopAction::Hover {
            target: ClickTarget::ElementId("e1".to_string()),
        })
        .await
        .expect("the probe");
    // The hover itself moves the pointer onto the control and nothing
    // else: parking here would clear the tooltip the probe exists to
    // produce, one frame too early.
    assert_eq!(adapter.recorded().await, Vec::<String>::new());

    let outcome = session
        .execute(DesktopAction::Wait { milliseconds: 1 })
        .await
        .expect("the step after the probe");
    let log = adapter.recorded().await;
    assert!(
        log.iter().any(|e| e.starts_with("pointer_move:")),
        "the pointer was not parked: {log:?}"
    );
    // The park is reported, so a caller can see the pointer moved on
    // purpose rather than inferring it from the picture.
    let parked = outcome
        .result
        .data
        .as_ref()
        .and_then(|d| d.get("pointer_parked"))
        .expect("the park is in the result's data");
    assert!(parked.get("x").is_some() && parked.get("y").is_some());

    // Once, not before every later step: the pointer is clean now.
    let before = adapter.recorded().await;
    session
        .execute(DesktopAction::Wait { milliseconds: 1 })
        .await
        .expect("a second step");
    let after = adapter.recorded().await;
    assert_eq!(
        after
            .iter()
            .filter(|e| e.starts_with("pointer_move:"))
            .count(),
        before
            .iter()
            .filter(|e| e.starts_with("pointer_move:"))
            .count(),
        "the pointer was parked again: {after:?}"
    );
}

/// A pointer gesture is its own move-away.
///
/// Two cases, and both must not park: an explicit `pointer_move` is the
/// clean-up (parking first would move the pointer twice), and a second
/// `hover` re-aims it (parking first would capture a frame mid-gesture and
/// add a round trip to a step that is itself a probe).
#[tokio::test]
async fn a_pointer_gesture_is_not_preceded_by_a_park() {
    // Asserted against the exact log rather than by counting: a park is a
    // `pointer_move` too, so a count would confuse the gesture with the
    // clean-up when the gesture happens to be a `pointer_move`.
    for (next, expected) in [
        (
            DesktopAction::PointerMove {
                to: crate::Point::new(900, 600),
            },
            vec!["pointer_move:900,600".to_string()],
        ),
        (
            DesktopAction::Hover {
                target: ClickTarget::Coordinate(crate::Point::new(300, 200)),
            },
            Vec::<String>::new(),
        ),
    ] {
        let adapter = Arc::new(LadderAdapter::new("button", true));
        let session = ladder_session(&adapter);
        session
            .execute(DesktopAction::Hover {
                target: ClickTarget::ElementId("e1".to_string()),
            })
            .await
            .expect("the first probe");

        session.execute(next.clone()).await.expect("the gesture");
        assert_eq!(adapter.recorded().await, expected, "{next:?} was preceded by a park");
    }
}

/// A mouse gesture that is not a pointer move still clears the probe rest.
///
/// A click does not lift the pointer off the control it clicked, so a
/// click does *not* clear it — but that is the conservative direction.
/// What must never happen is the pointer being reported clean while it is
/// still on a tooltip.
#[tokio::test]
async fn a_click_does_not_pretend_the_pointer_moved_away() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let session = ladder_session(&adapter);
    session
        .execute(DesktopAction::Hover {
            target: ClickTarget::ElementId("e1".to_string()),
        })
        .await
        .expect("the probe");
    session
        .execute(DesktopAction::Click {
            target: ClickTarget::Coordinate(crate::Point::new(50, 50)),
            button: MouseButton::Left,
        })
        .await
        .expect("the click");
    // The click step parked first, so the pointer is clean afterwards and
    // the hover's probe has been dismissed exactly once.
    let moves = adapter
        .recorded()
        .await
        .iter()
        .filter(|e| e.starts_with("pointer_move:"))
        .count();
    assert_eq!(moves, 1, "the click should park the pointer once");
}

/// A drag aims at the span between its ends, not at a point.
///
/// This is what lets "the screen changed" be read as "the drag did what it
/// was aimed at". A slider's thumb ends up somewhere between the grab and
/// the release, and the whole track between the two endpoints repaints, so
/// a box around either single point would exclude the change that proves
/// it worked.
///
/// The box is asserted as a *span*, not a pixel count: both endpoints plus
/// their padding, and strictly wider than either end alone.
#[tokio::test]
async fn a_drag_aims_at_the_span_between_its_ends() {
    let session = headless_session();
    let shot = Screenshot::new(String::new(), 1440, 900);
    // The headless adapter reports no displays, so the mapping is stated
    // here rather than probed. Without it `aim_in_image` refuses rather
    // than guess, which is what the sibling test below pins.
    session
        .record_coordinate_space(CoordinateSpace::new(
            shot.width,
            shot.height,
            &crate::DisplayGeometry::new(vec![crate::DisplayInfo::new(
                0,
                0,
                shot.width,
                shot.height,
            )
            .primary()]),
        ))
        .await;
    let drag = session
        .aim_in_image(
            &DesktopAction::Drag {
                from: ClickTarget::Coordinate(crate::Point::new(100, 100)),
                to: ClickTarget::Coordinate(crate::Point::new(400, 100)),
                duration_ms: None,
                steps: None,
            },
            &shot,
        )
        .await
        .expect("a span between two known points");
    assert_eq!(drag.y, 100 - 32, "the span keeps the row the drag stayed on");
    assert_eq!(drag.height, 64, "the span is one padded row tall");
    assert!(
        drag.width > 400 - 100,
        "the span must reach from the grab to the release: {drag:?}"
    );

    // A click at one of those same points gets a point box, and the span
    // is strictly wider — the drag box is not just "the first end".
    let click = session
        .aim_in_image(
            &DesktopAction::Click {
                target: ClickTarget::Coordinate(crate::Point::new(100, 100)),
                button: MouseButton::Left,
            },
            &shot,
        )
        .await
        .expect("a point box");
    assert_eq!(click.width, 64);
    assert!(drag.width > click.width, "{drag:?} vs {click:?}");
}

/// Without a pixel-to-point mapping there is no aim, not a guessed one.
///
/// The same refusal covers a drag: a span computed in the wrong space is
/// worse than no span, because it would excuse a miss.
#[tokio::test]
async fn an_aim_without_a_mapping_is_refused() {
    let session = headless_session();
    let shot = Screenshot::new(String::new(), 1440, 900);
    assert!(session
        .aim_in_image(
            &DesktopAction::Drag {
                from: ClickTarget::Coordinate(crate::Point::new(100, 100)),
                to: ClickTarget::Coordinate(crate::Point::new(400, 100)),
                duration_ms: None,
                steps: None,
            },
            &shot,
        )
        .await
        .is_none());
}

/// A scroll has no aim box, and must not be given a pretend one.
///
/// Its content moves under the pointer across the whole pane. A box around
/// the pointer would report a scroll that landed in the wrong pane as a
/// miss, when the truth is that a scroll has no one place it can show.
#[tokio::test]
async fn a_scroll_has_no_aim_box() {
    let session = headless_session();
    let shot = Screenshot::new(String::new(), 1440, 900);
    assert!(session
        .aim_in_image(
            &DesktopAction::Scroll {
                target: ClickTarget::Coordinate(crate::Point::new(100, 100)),
                direction: crate::ScrollDirection::Down,
                amount: 3,
            },
            &shot,
        )
        .await
        .is_none());
}

/// Hover establishes that the pointer arrived, and nothing more.
///
/// The frame a hover was verified against is the frame the cursor was
/// drawn into — the pointer *is* the change, so a pixel diff would report
/// "the control reacted" for every target, live or not. The honest verdict
/// is `Unverifiable`; the next step's picture is the evidence.
#[tokio::test]
async fn a_hover_is_unchecked_because_the_cursor_is_in_the_frame() {
    let session = headless_session();
    let (outcome, diff, hint) = session
        .verify_step(
            &DesktopAction::Hover {
                target: ClickTarget::ElementId("e1".to_string()),
            },
            &ActionResult::success("the pointer is now over the target"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(outcome, StepVerification::Unverifiable);
    assert!(!outcome.verified());
    assert!(diff.is_none());
    assert!(hint.is_none());

    // The move-away has no such ambiguity: it either runs or errors.
    let (outcome, _, _) = session
        .verify_step(
            &DesktopAction::PointerMove {
                to: crate::Point::new(900, 600),
            },
            &ActionResult::success("moved"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(outcome, StepVerification::Verified);
}

/// The pointer is shared by the whole machine, so a probe is input.
#[test]
fn a_hover_takes_the_input_lock() {
    use crate::types::DesktopAction as Action;
    assert!(Action::Hover {
        target: ClickTarget::Coordinate(crate::Point::new(1, 1)),
    }
    .needs_input_lock());
    assert!(Action::PointerMove { to: crate::Point::new(1, 1) }.needs_input_lock());
}

#[tokio::test]
async fn the_page_rung_hands_the_page_a_name_not_a_coordinate() {
    let adapter = Arc::new(LadderAdapter::new("button", true));
    let page = FakePage::new();
    let session = ladder_session(&adapter).with_page(page.clone(), "conv-1");

    session
        .dispatch(&click_element("e1"), Rung::Page, &StepBudget::unlimited())
        .await
        .expect("page click");
    session
        .dispatch(
            &DesktopAction::Type {
                text: "hello".to_string(),
                target: Some(ClickTarget::ElementId("e1".to_string())),
                replace: false,
                interval_ms: None,
            },
            Rung::Page,
            &StepBudget::unlimited(),
        )
        .await
        .expect("page type");

    assert_eq!(
        page.recorded().await,
        vec![
            "conv-1:button:Some(\"Field\"):Click".to_string(),
            "conv-1:button:Some(\"Field\"):Type(\"hello\")".to_string(),
        ],
        "the page is addressed by role and name from the UI tree"
    );
}
