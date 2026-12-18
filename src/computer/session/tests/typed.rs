//! Typing: the tree’s own verdict, and the read-back of the frame when the
//! tree publishes no value.

use super::fixtures::*;
use super::*;

// ── Partial / refused ─────────────────────────────────────────────────

#[test]
fn typing_that_fully_lands_is_confirmed_by_the_field() {
    let before = vec![field("AXTextField", "")];
    let after = vec![field("AXTextField", "hello")];
    let hint = typed_value_hint(&before, &after, "hello").expect("the field answers");
    assert_eq!(hint.effect, ActionEffect::Confirmed);
    assert_eq!(hint.verification, StepVerification::Verified);
    assert!(hint.recovery.is_none());
}

#[test]
fn typing_that_half_lands_is_partial_not_a_noop() {
    // The screen changed, so a pixel diff would call this verified — but
    // the field holds three of the five characters.
    let before = vec![field("AXTextField", "")];
    let after = vec![field("AXTextField", "hel")];
    let hint = typed_value_hint(&before, &after, "hello").expect("the field answers");
    assert_eq!(hint.effect, ActionEffect::Partial);
    assert_eq!(hint.verification, StepVerification::Failed);
    let recovery = hint.recovery.expect("partial delivery comes with a hint");
    assert!(recovery.contains("select all"), "{recovery}");
    assert!(!recovery.contains("hel"), "the hint must not quote the text");
}

/// An append is not a confirmation, and the field's old value is what says
/// so.
///
/// A field holding `John` that receives `Jane` without being selected now
/// holds `JohnJane`, which *contains* `Jane` — so the containment test this
/// used to be called it a success. It is exactly the mistake the prompt
/// warns the model about ("Typing alone appends"), reported as if it had
/// worked. The tree publishes both sides of the step, so this is decidable
/// and does not need a heuristic.
#[test]
fn text_added_to_a_field_that_already_held_some_is_not_a_confirmation() {
    // Appended at the end.
    let before = vec![field("AXTextField", "John")];
    let after = vec![field("AXTextField", "JohnJane")];
    let hint = typed_value_hint(&before, &after, "Jane").expect("the field answers");
    assert_eq!(hint.effect, ActionEffect::Partial);
    assert_eq!(hint.verification, StepVerification::Failed);
    let recovery = hint.recovery.expect("an append comes with a hint");
    assert!(recovery.contains("select all"), "{recovery}");
    assert!(!recovery.contains("John"), "the hint must not quote the field: {recovery}");

    // Prepended, which is the same keystrokes with the caret at home.
    let before = vec![field("AXTextField", "world")];
    let after = vec![field("AXTextField", "helloworld")];
    let hint = typed_value_hint(&before, &after, "hello").expect("the field answers");
    assert_eq!(hint.effect, ActionEffect::Partial);

    // And typed into the middle of an existing selection.
    let before = vec![field("AXTextField", "helloworld")];
    let after = vec![field("AXTextField", "hello there world")];
    let hint = typed_value_hint(&before, &after, " there ").expect("the field answers");
    assert_eq!(hint.effect, ActionEffect::Partial);
}

/// A replacement is still a confirmation, including when the old value is a
/// substring of the new one.
///
/// The short-circuit on `was_appended` has to be deletion-tested, not just
/// "contains": `concatenate` contains `cat` and was never an append, and
/// reporting it as one would make every incremental edit a failure.
#[test]
fn a_replacement_that_happens_to_contain_the_old_value_is_confirmed() {
    for (before, typed, after) in [
        // Selecting `cat` and typing `concatenate` — the old text is gone
        // as a separate run, and the field is exactly what was typed.
        ("cat", "concatenate", "concatenate"),
        // The old value recurs but the new one replaced it.
        ("ab", "abab", "abab"),
        // Nothing was there before, so there is nothing that could have
        // been kept.
        ("", "hello", "hello"),
    ] {
        let before_tree = vec![field("AXTextField", before)];
        let after_tree = vec![field("AXTextField", after)];
        let hint = typed_value_hint(&before_tree, &after_tree, typed)
            .unwrap_or_else(|| panic!("{before:?} → {after:?} should answer"));
        assert_eq!(
            hint.effect,
            ActionEffect::Confirmed,
            "{before:?} + typed {typed:?} = {after:?} is a replacement, not an append"
        );
    }
}

/// The append rule is a deletion test, not a prefix test.
///
/// `was_appended` has to be right about a field whose old value recurs in
/// the new one in more than one place, or a substring check would call
/// every one of these an append.
#[test]
fn the_append_rule_removes_one_occurrence_rather_than_matching_a_prefix() {
    // `ab` appears twice; removing either occurrence leaves `ab`, not the
    // old `b`, so this is not an append.
    assert!(!was_appended("b", "abab", "ab"), "removing one `ab` leaves `ab`, not `b`");
    // Only one occurrence, and removing it still does not leave the old
    // value.
    assert!(!was_appended("b", "abaxb", "ab"));
    // …and a real append is still one.
    assert!(was_appended("ab", "abab", "ab"));
    // Empty on either side is not an append: typing into an empty field is
    // the ordinary case, and an empty typed text adds nothing.
    assert!(!was_appended("", "hello", "hello"));
    assert!(!was_appended("hello", "hello", ""));
}

#[test]
fn masked_and_ambiguous_fields_fall_back_to_pixels() {
    // A secure field reports bullets, not the text.
    let masked_before = vec![field("AXSecureTextField", "")];
    let masked_after = vec![field("AXSecureTextField", "•••••")];
    assert!(typed_value_hint(&masked_before, &masked_after, "hello").is_none());

    // Two fields moved: the text cannot be attributed to one of them.
    let ambiguous_before = vec![field("AXTextField", ""), field("AXTextField", "")];
    let ambiguous_after = vec![field("AXTextField", "he"), field("AXTextField", "llo")];
    assert!(typed_value_hint(&ambiguous_before, &ambiguous_after, "hello").is_none());

    // Nothing changed at all.
    let same = vec![field("AXTextField", "abc")];
    assert!(typed_value_hint(&same, &same, "hello").is_none());
}

// ── Reading a typed value back off the screen ─────────────────────────
//
// `typed_value_hint` answers when the tree publishes the field's value.
// These cover the other case: the tree has the field but not its value, so
// the frame the step captured is read instead — and only the verdict
// travels on.

#[cfg(feature = "vision")]
fn read_back(text: &str, confidence: f32) -> crate::computer::vision::ocr_file::OcrText {
    crate::computer::vision::ocr_file::OcrText {
        text: text.to_string(),
        mean_confidence: confidence,
        blocks: 1,
    }
}

/// The ordinary case: the field reads back as what was typed.
#[cfg(feature = "vision")]
#[test]
fn a_field_that_reads_back_as_the_text_is_confirmed() {
    let hint = judge_read_back("hello", &read_back("hello", 0.95), None).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Confirmed);
    assert_eq!(hint.verification, StepVerification::Verified);
    assert!(hint.recovery.is_none());
}

/// The extra decodes are only paid for when the typing landed.
///
/// This is the gate, not the verdict. It asks "did the text land", because
/// that is the precondition for the append question to mean anything: a
/// step that failed outright does not need an earlier frame, and one whose
/// reading is unusable has no verdict to refine. Everything that reads back
/// cleanly asks the band pair, including a reading that is *exactly* the
/// typed text — that shape is what an append looks like from inside the
/// changed box, which is why an earlier gate that excluded it meant the
/// extra read never happened at all.
#[cfg(feature = "vision")]
#[test]
fn the_band_pair_is_read_once_the_typing_is_known_to_have_landed() {
    // The text landed — with or without anything alongside it in the box.
    assert!(needs_prior(&read_back("JohnJane", 0.95), "Jane"));
    assert!(needs_prior(&read_back("Jane", 0.95), "Jane"));
    assert!(needs_prior(&read_back("hello world", 0.95), "helloworld"));

    // The text did not land: already `Partial`, and no earlier frame can
    // change that.
    assert!(!needs_prior(&read_back("somethingelse", 0.95), "Jane"));
    assert!(!needs_prior(&read_back("", 0.0), "Jane"));

    // Below the confidence floor the verdict is `None` either way, so the
    // pair would be spent on an answer that is never produced.
    assert!(!needs_prior(&read_back("JohnJane", 0.4), "Jane"));

    // Nothing typed: there is no question.
    assert!(!needs_prior(&read_back("JohnJane", 0.95), ""));
}

/// The band test separates an append from a replacement on readings alone.
///
/// The recognizer is not obliged to spell the same glyphs the same way in
/// two crops, so the test never compares a reading with the typed string.
/// It asks the weaker decisive thing: the earlier band's reading survives
/// inside the later one, the later one is longer, and the extra characters
/// are not fully explained by the typed text.
#[cfg(feature = "vision")]
#[test]
fn a_band_that_kept_its_old_text_reads_as_an_append() {
    // `HELO` held, `WORLD` added: the old reading survives and the band
    // gained characters.
    assert!(band_kept_its_old_text("HELO", "HELOWORLD", "WORLD"));
    // A replacement: the old reading is gone.
    assert!(!band_kept_its_old_text("HELO", "WORLD", "WORLD"));
    // Cleared and retyped shorter — nothing survived.
    assert!(!band_kept_its_old_text("HELLO", "HI", "HI"));
    // The earlier band was not a field: "nothing survived" is trivially
    // true of an empty reading, so it proves nothing.
    assert!(!band_kept_its_old_text("", "WORLD", "WORLD"));
    // Old text survives, but the band gained nothing — the same reading.
    assert!(!band_kept_its_old_text("HELO", "HELO", ""));
}

/// A reading is held to the tree's standard when the tree supplies the
/// field's old value.
///
/// The reading alone cannot say whether the typed text replaced what the
/// field held or was added to it — `JohnJane` reads back as containing
/// `Jane` either way. `prior` is what makes the question decidable, and
/// this is the same rule [`typed_value_hint`] applies, so the two paths
/// cannot disagree about the same pixels and the same tree.
#[cfg(feature = "vision")]
#[test]
fn a_reading_of_an_append_is_judged_the_way_the_tree_judges_one() {
    // The field held `John`; the reading shows both, so this typing was
    // added to the field rather than replacing its contents.
    let hint =
        judge_read_back("Jane", &read_back("JohnJane", 0.95), Some("John")).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Partial);
    assert_eq!(hint.verification, StepVerification::Failed);
    assert!(hint.recovery.is_some(), "an append has to say how to fix it");

    // The same reading with a replacement: the field held `John`, and now
    // holds `Jane`.
    let hint = judge_read_back("Jane", &read_back("Jane", 0.95), Some("John")).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Confirmed);

    // And an empty field: typing into one is the ordinary case.
    let hint = judge_read_back("Jane", &read_back("Jane", 0.95), Some("")).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Confirmed);

    // Without a prior — the tree-less screen this path exists for — the
    // weaker answer stands. This is a documented limit, not a silent one:
    // nothing available can say what else the field holds.
    let hint = judge_read_back("Jane", &read_back("JohnJane", 0.95), None).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Confirmed);
}

/// The two paths agree on the same facts.
///
/// The property that matters is not that either one is right in isolation
/// but that a tree and a reading of the same screen produce the same
/// verdict. Anything else means the run is judged by which sensor happened
/// to answer — and the tree answers first, so the reading's disagreement
/// would only ever surface on the screens where the tree does not.
#[cfg(feature = "vision")]
#[test]
fn the_tree_and_a_reading_of_the_same_state_reach_the_same_verdict() {
    // (old value, typed, new value) — the reading is the new value, which
    // is what a perfect recognizer would return, so any disagreement is
    // the rule's and not the recognizer's.
    for (before, typed, after) in [
        ("", "hello", "hello"),
        ("John", "Jane", "Jane"),
        ("John", "Jane", "JohnJane"),
        ("cat", "concatenate", "concatenate"),
        ("world", "hello", "helloworld"),
        // A field its own formatter rewrote: both paths see text that is
        // not the typed run, and both say `Partial`. Listed because
        // agreeing on a false negative is still agreeing — the pair must
        // not disagree in either direction.
        ("1000", "1000", "1,000.00"),
    ] {
        let by_tree = typed_value_hint(
            &[field("AXTextField", before)],
            &[field("AXTextField", after)],
            typed,
        )
        .unwrap_or_else(|| panic!("the tree should answer for {before:?} → {after:?}"));
        let by_reading = judge_read_back(typed, &read_back(after, 0.95), Some(before))
            .unwrap_or_else(|| panic!("the reading should answer for {after:?}"));
        assert_eq!(
            by_tree.effect, by_reading.effect,
            "the two paths disagree on {before:?} + {typed:?} = {after:?}"
        );
        assert_eq!(by_tree.verification, by_reading.verification);
    }
}

/// The leak-proofing is structural, not a promise.
///
/// A field that reads back as something else produces a verdict with no
/// way to carry what was read: `EffectHint` has an effect, a verification
/// and a recovery sentence, and that is all. The test asserts the reading
/// is absent from the only text the hint does carry, and that the hint is a
/// fixed sender-chosen sentence — so a future field added to `EffectHint`
/// has to break this test to leak.
#[cfg(feature = "vision")]
#[test]
fn what_the_field_read_back_is_never_carried_in_the_verdict() {
    let secret = "correct horse battery staple";
    let hint = judge_read_back("wrong", &read_back(secret, 0.98), None).expect("an answer");
    assert_eq!(hint.effect, ActionEffect::Partial);
    assert_eq!(hint.verification, StepVerification::Failed);

    let carried = format!("{hint:?}");
    assert!(!carried.contains(secret), "the reading leaked into the verdict: {carried}");
    assert!(!carried.contains("horse"), "the reading leaked into the verdict: {carried}");
    assert_eq!(
        hint.recovery.as_deref(),
        Some(
            "the field does not read back as the text that was typed — click it, select all, \
             and retype; the reading is optical and is not proof the text is missing, so \
             check the field before typing again"
        ),
    );
}

/// A reading is not allowed to be evidence of an empty field.
///
/// A font the recognizer cannot parse reads as nothing, and so does a field
/// whose text scrolled out of view. Neither is "the typing failed", so both
/// leave the answer to the pixel diff.
#[cfg(feature = "vision")]
#[test]
fn an_empty_or_uncertain_reading_is_not_a_verdict() {
    assert!(judge_read_back("hello", &read_back("", 0.0), None).is_none());
    assert!(judge_read_back("hello", &read_back("   \n ", 0.9), None).is_none());
    // Confident enough to say *something* was there, not confident enough
    // to say it was not the typed text.
    assert!(judge_read_back("hello", &read_back("he11o", 0.4), None).is_none());
    // The typed text is empty: there is nothing to look for.
    assert!(judge_read_back("", &read_back("hello", 0.99), None).is_none());
}

/// Whitespace is not a character the reader can see.
#[cfg(feature = "vision")]
#[test]
fn a_line_break_from_the_reader_is_not_a_typo() {
    // OCR returns one block per line, so a long value arrives with a
    // newline the field does not contain.
    let hint = judge_read_back("hello world", &read_back("hello\nworld", 0.9), None);
    assert_eq!(hint.expect("an answer").effect, ActionEffect::Confirmed);
    // And a typed space the reader dropped.
    let hint = judge_read_back("hello world", &read_back("helloworld", 0.9), None);
    assert_eq!(hint.expect("an answer").effect, ActionEffect::Confirmed);
}

/// A field the tree calls private is never cropped.
///
/// Two separate reasons, tested separately because either one alone would
/// be enough — the role says password, and the mask says bullets. Either
/// makes the field unreadable to this feature.
#[cfg(feature = "vision")]
#[test]
fn a_field_that_masks_what_it_holds_has_no_box_to_read() {
    assert!(masks(&field("AXSecureTextField", "")));
    assert!(masks(&field("password_field", "")));
    assert!(masks(&field("AXTextField", "•••••")));
    assert!(!masks(&field("AXTextField", "hello")));
    // A field that does not publish a value is not thereby a secret one;
    // it is the field this feature exists for.
    let mut empty = field("AXTextField", "");
    empty.value = None;
    assert!(!masks(&empty));
}

/// The tree's own sensitivity scan is asked before any pixels are taken.
#[cfg(feature = "vision")]
#[test]
fn a_field_the_tree_marks_sensitive_is_not_read() {
    let mut private = field("AXTextField", "");
    private.label = Some("Password".to_string());
    assert!(
        !crate::computer::sensitive_ui::scan_sensitive(std::slice::from_ref(&private)).is_empty(),
        "the fixture has to be found by the scan this feature uses"
    );
    // A role that names no secret and carries no secret-looking label is
    // readable; the point is that the answer comes from the scan, not from
    // a role list maintained twice.
    let plain = field("AXTextField", "");
    assert!(crate::computer::sensitive_ui::scan_sensitive(std::slice::from_ref(&plain)).is_empty());
}

/// Finding the field depends on it being the *only* editable one.
///
/// With two fields there is no box that can be attributed to the typing,
/// which is the same rule `typed_value_hint` applies for the same reason.
#[cfg(feature = "vision")]
#[test]
fn only_one_field_can_be_read_back() {
    let one = vec![field("AXTextField", "")];
    assert_eq!(editable_fields(&one).len(), 1);

    let two = vec![field("AXTextField", ""), field("AXTextField", "")];
    assert_eq!(editable_fields(&two).len(), 2);

    let none = vec![field("AXButton", "")];
    assert!(editable_fields(&none).is_empty());

    // Nested fields count: a tree is a tree.
    let mut window = field("AXWindow", "");
    window.children.push(field("AXTextField", ""));
    assert_eq!(editable_fields(&[window]).len(), 1);
}

/// Read-back is off when the configuration says the tree is the only input.
#[test]
fn vision_off_turns_the_read_back_off_with_it() {
    use crate::config::VisionConfig;

    let off = VisionConfig {
        mode: "off".to_string(),
        ..Default::default()
    };
    assert_eq!(ReadBack::from_vision_config(&off), ReadBack::Off);

    let auto = VisionConfig {
        mode: "auto".to_string(),
        ..Default::default()
    };
    assert_eq!(ReadBack::from_vision_config(&auto), ReadBack::InstalledModels);

    let dir = VisionConfig {
        mode: "auto".to_string(),
        model_dir: "/models/vision".to_string(),
        ..Default::default()
    };
    assert_eq!(
        ReadBack::from_vision_config(&dir),
        ReadBack::ModelDir("/models/vision".to_string())
    );

    // A typo in the mode must not silently disable reading; it must not
    // silently enable it either — `auto` is what an unknown string means
    // everywhere else in the vision config.
    let typo = VisionConfig {
        mode: "lcoal".to_string(),
        model_dir: "/models/vision".to_string(),
        ..Default::default()
    };
    assert_eq!(
        ReadBack::from_vision_config(&typo),
        ReadBack::ModelDir("/models/vision".to_string())
    );
}

/// The step falls back to the pixel diff when read-back cannot answer.
///
/// Every arm of [`ReadBack`] is exercised against an adapter with a frame
/// and no models, and each has to end in `None` — "the screen could not
/// answer" — rather than a refusal, a download or a hang. The verification
/// that consumes it then falls through to the pixel diff exactly as it did
/// before this feature existed.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_typed_step_falls_back_to_pixels_however_read_back_is_configured() {
    let before = vec![field("AXTextField", "")];
    for read_back in [
        ReadBack::Off,
        // The default: no models under the configuration's directory.
        ReadBack::ModelDir("/nonexistent/syscity-read-back-test".to_string()),
    ] {
        let session = ComputerSession::new(Arc::new(HeadlessComputerAdapter::new())).with_config(
            SessionConfig {
                read_back: read_back.clone(),
                ..Default::default()
            },
        );
        let state =
            ScreenState::from_parts(before.clone(), Screenshot::new(String::new(), 100, 100));
        assert!(
            session
                .read_back_typed("hello", &type_step(), Some(&before), None, &state)
                .await
                .is_none(),
            "{read_back:?} answered with no frame mapping to crop from"
        );
        // The tree-less branch has two of its own ways to refuse, and both
        // have to reach the same `None`: no frame before to compare
        // against, and a frame with nothing in it to see.
        assert!(
            session
                .read_back_typed("hello", &type_step(), None, None, &state)
                .await
                .is_none(),
            "{read_back:?} answered with no baseline frame"
        );
    }

    // And the verification entry point agrees: an `Unverifiable` diff, not
    // a failure and not a hang.
    let session = ComputerSession::new(Arc::new(HeadlessComputerAdapter::new()));
    let (outcome, _, _) = session
        .verify_step(
            &DesktopAction::Type {
                text: "hello".to_string(),
                target: None,
            },
            &ActionResult::success("typed"),
            Some(&before),
            None,
            None,
            None,
        )
        .await
        .expect("a step still answers");
    assert_eq!(outcome, StepVerification::Unverifiable);
}

// ── The tree-less half of the read-back ───────────────────────────────
//
// On a screen that publishes no editable field there is no `editable_fields`
// answer, so the box to crop has to come from somewhere else: the change
// between the frame before the typing and the frame after it. These pin
// which changes are allowed to name a field and which are not.

#[cfg(feature = "vision")]
fn change_in(regions: Vec<Rect>, truncated: bool) -> crate::computer::vision::PixelDiffResult {
    crate::computer::vision::PixelDiffResult {
        // The percentage is the diff's other answer and this function does
        // not read it; the regions are the whole input.
        change_percentage: 1.0,
        changed_regions: regions,
        regions_truncated: truncated,
        decode_failed: false,
    }
}

/// The ordinary case: one box changed, so that box is the field.
///
/// The box is widened by a margin before it is returned, because a caret
/// blinks *inside* the field and its own box is a few pixels wide — big
/// enough to name the place, too small to read text out of.
#[cfg(feature = "vision")]
#[test]
fn a_single_changed_box_names_the_field() {
    let before = Screenshot::new(String::new(), 800, 600);
    let after = Screenshot::new(String::new(), 800, 600);
    let crop = typed_box_from_change(
        &before,
        &after,
        &change_in(vec![Rect::new(300, 200, 10, 18)], false),
        None,
    )
    .expect("one changed box is an answer");
    // Widened by the margin on every side, and the box it covers contains
    // the change rather than the change's exact pixels.
    assert!(crop.contains(300, 200), "{crop:?} must cover the change");
    assert!(crop.contains(309, 217), "{crop:?} must cover the change");
    assert!(crop.width > 10, "{crop:?} is the caret, not the field");
    assert!(crop.height > 18, "{crop:?} is the caret, not the field");
    // Never outside the frame: a crop the decoder clamps anyway would make
    // the test above pass for the wrong reason.
    assert!(crop.x >= 0 && crop.y >= 0);
    assert!(crop.x as u32 + crop.width <= 800);
    assert!(crop.y as u32 + crop.height <= 600);
}

/// Two boxes changing at once cannot be attributed to this typing.
///
/// Same rule the tree path applies to two editable fields: picking one of
/// two is a guess with the verifier's name on it, and it would compare the
/// other field's text against what was typed.
#[cfg(feature = "vision")]
#[test]
fn two_changed_boxes_are_not_attributed_to_one_typing() {
    let shot = Screenshot::new(String::new(), 800, 600);
    assert!(typed_box_from_change(
        &shot,
        &shot,
        &change_in(vec![Rect::new(10, 10, 10, 18), Rect::new(400, 300, 12, 18)], false),
        None,
    )
    .is_none());
}

/// A change the size of the screen is the screen, not a field.
///
/// Without the size ceiling, a page load or a window coming forward would
/// become "the field", OCR would read the whole screen, and any typed text
/// appearing anywhere in it would "confirm" the typing.
#[cfg(feature = "vision")]
#[test]
fn a_change_covering_most_of_the_screen_is_not_a_field() {
    let shot = Screenshot::new(String::new(), 800, 600);
    assert!(typed_box_from_change(
        &shot,
        &shot,
        &change_in(vec![Rect::new(0, 0, 800, 600)], false),
        None
    )
    .is_none());
    // And a box that is large but still field-shaped gets through: the
    // ceiling is a sanity bound, not a second editor.
    assert!(typed_box_from_change(
        &shot,
        &shot,
        &change_in(vec![Rect::new(100, 100, 400, 100)], false),
        None
    )
    .is_some());
}

/// A truncated region list cannot say how many boxes changed.
///
/// The cap keeps the eight largest regions, so a second changed field may
/// simply be missing from the list. Counting what is there would turn a
/// cut list into "exactly one box changed" — the one reading the rule
/// above must not make.
#[cfg(feature = "vision")]
#[test]
fn a_truncated_region_list_is_not_read_as_one_box() {
    let shot = Screenshot::new(String::new(), 800, 600);
    assert!(typed_box_from_change(
        &shot,
        &shot,
        &change_in(vec![Rect::new(300, 200, 10, 18)], true),
        None
    )
    .is_none());
}

/// Nothing changed, so there is nothing to lean in on.
#[cfg(feature = "vision")]
#[test]
fn no_change_names_no_field() {
    let shot = Screenshot::new(String::new(), 800, 600);
    assert!(typed_box_from_change(&shot, &shot, &change_in(Vec::new(), false), None).is_none());
    // An unmeasured frame is not an unchanged one.
    let empty = Screenshot::new(String::new(), 0, 0);
    assert!(typed_box_from_change(
        &empty,
        &empty,
        &change_in(vec![Rect::new(1, 1, 10, 10)], false),
        None
    )
    .is_none());
}

/// The tree-less path is reached only when the tree names no field.
///
/// The tree path is asked first and wins: it is the only one that can
/// check the field's sensitivity before any pixels are taken, so a screen
/// that publishes a password field must never fall through to the frame.
/// Here the tree has the field and no models are installed, so the answer
/// is `None` from the tree path — and the frame, which *did* change, must
/// not be read instead.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_tree_that_names_the_field_is_not_bypassed_by_the_frame() {
    use base64::Engine as _;
    fn shot(white: Option<Rect>) -> Screenshot {
        let mut img = image::RgbImage::new(200, 120);
        if let Some(r) = white {
            for y in r.y as u32..(r.y as u32 + r.height).min(120) {
                for x in r.x as u32..(r.x as u32 + r.width).min(200) {
                    img.put_pixel(x, y, image::Rgb([255, 255, 255]));
                }
            }
        }
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        Screenshot::new(
            base64::engine::general_purpose::STANDARD.encode(buf.into_inner()),
            200,
            120,
        )
    }
    let before = vec![field("AXTextField", "")];
    let session =
        ComputerSession::new(Arc::new(HeadlessComputerAdapter::new())).with_config(SessionConfig {
            read_back: ReadBack::ModelDir("/nonexistent/syscity-read-back-test".to_string()),
            ..Default::default()
        });
    let changed = ScreenState::from_parts(Vec::new(), shot(Some(Rect::new(20, 20, 40, 16))));
    assert!(
        session
            .read_back_typed("hello", &type_step(), Some(&before), Some(&shot(None)), &changed)
            .await
            .is_none(),
        "the tree path answered, so the frame must not be consulted"
    );
}

/// The whole tree-less chain, against the models on this machine.
///
/// The unit tests above pin the box arithmetic and the refusals; this one
/// proves the chain they feed — no tree, two frames, a changed box, a
/// crop, OCR, a verdict — actually produces a verdict, and that the
/// verdict still carries no text. Without it, every piece could be right
/// and the wiring between them wrong, which is the exact class of defect
/// this feature exists to close.
///
/// The frame is drawn at runtime from 5×7 glyph bitmaps, the same shape
/// `ocr_file`'s own test uses: no font is available in a test and none
/// should be. The glyphs are "HELO" — the recognizer's spelling of them is
/// the model's business, so the assertion is about *agreement*, not a
/// spelling: the same picture typed as either spelling must confirm, and a
/// picture typed as something else must not.
///
/// The skip is loud on stderr, like the rest of this suite's
/// model-dependent tests: a machine without the optional models must see
/// that this never ran.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_tree_less_typing_is_read_back_from_the_changed_box() {
    use base64::Engine as _;
    use image::{Rgb, RgbImage};

    /// 5×7 bitmaps, one per row, most significant bit leftmost.
    const GLYPHS: &[[u8; 7]] = &[
        // H
        [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        // E
        [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        // L
        [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        // O
        [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
    ];
    const SCALE: u32 = 12;

    /// A frame with the glyphs drawn into one band, or a blank one.
    fn frame(with_text: bool) -> Screenshot {
        let mut img = RgbImage::from_pixel(400, 200, Rgb([255, 255, 255]));
        if with_text {
            let (left, top) = (40, 60);
            for (index, glyph) in GLYPHS.iter().enumerate() {
                let origin = left + index as u32 * (5 * SCALE + SCALE);
                for (row, bits) in glyph.iter().enumerate() {
                    for column in 0..5u32 {
                        if bits & (1 << (4 - column)) == 0 {
                            continue;
                        }
                        for dy in 0..SCALE {
                            for dx in 0..SCALE {
                                img.put_pixel(
                                    origin + column * SCALE + dx,
                                    top + row as u32 * SCALE + dy,
                                    Rgb([0, 0, 0]),
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("encode the fixture");
        Screenshot::new(
            base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
            400,
            200,
        )
    }

    if crate::computer::vision::model_download::ocr_model_paths("").is_none() {
        eprintln!(
            "SKIPPED a_tree_less_typing_is_read_back_from_the_changed_box: no OCR models \
             under {}",
            crate::computer::vision::model_download::vision_model_dir("").display()
        );
        return;
    }

    let session = ComputerSession::new(Arc::new(HeadlessComputerAdapter::new()));
    let blank = frame(false);
    let typed = frame(true);
    // No tree at all: this is the screen the branch exists for.
    let state = ScreenState::from_parts(Vec::new(), typed.clone());

    // First: what the differing region says, read the same way the
    // feature reads it. Two OCR runs over the *same* pixels are not
    // guaranteed to be identical readings — glyph fixtures are small and
    // the recognizer's margin is thin — so the assertion is on the path
    // and not on the recognizer's spelling of it. `HELU` once, `HELD` the
    // next: both are "it read the place that changed".
    let change = crate::computer::vision::pixel_diff(&blank, &typed);
    let crop = typed_box_from_change(&blank, &typed, &change, None).expect("one box changed");
    let read = crate::computer::vision::ocr_file::ocr_screenshot(&typed, Some(crop), "")
        .await
        .expect("the models are installed");
    assert!(
        !read.text.trim().is_empty() && read.is_reliable(),
        "the changed box holds nothing the reader can read: {read:?}"
    );
    let shown: String = read.text.chars().filter(|c| !c.is_whitespace()).collect();

    // The text the box shows is confirmed — and the box came from the
    // change between the two frames, not from a tree.
    let hint = session
        .read_back_typed(&shown, &type_step(), None, Some(&blank), &state)
        .await
        .expect("the changed box was read and agreed");
    assert_eq!(hint.effect, ActionEffect::Confirmed);
    assert_eq!(hint.verification, StepVerification::Verified);
    // The leak rule holds on this path too: the hint has no field that
    // could carry the reading.
    assert!(!format!("{hint:?}").contains(&shown), "the reading leaked");

    // A real typo is the case this feature exists for: text that is not
    // what the screen shows must not confirm. `zzzznotonscreen` shares no
    // run with any reading of these glyphs, so no recognizer's spelling
    // could turn it into a match.
    let wrong = "zzzznotonscreen";
    let hint = session
        .read_back_typed(wrong, &type_step(), None, Some(&blank), &state)
        .await
        .expect("the changed box was read");
    assert_eq!(hint.effect, ActionEffect::Partial);
    assert_eq!(hint.verification, StepVerification::Failed);
    assert!(!format!("{hint:?}").contains(&shown), "the reading leaked");

    // And with nothing changed between the frames there is no box, so no
    // reading is attempted — the step falls back to the diff as before.
    assert!(
        session
            .read_back_typed(
                &shown,
                &type_step(),
                None,
                Some(&blank),
                &ScreenState::from_parts(Vec::new(), blank.clone())
            )
            .await
            .is_none(),
        "an unchanged screen names no field"
    );
}

/// The tree-less path asks the frame before the step what the field held.
///
/// This is the residue the tree path does not cover: on a screen that
/// publishes no field value there is no `prior` to hand
/// [`judge_read_back`], so an append reads as a confirmation — `HELO`
/// followed by `WORLD` reads back as containing `WORLD`. The box in the
/// *before* frame answers it, and this proves the wiring end to end: real
/// glyphs, a real recognizer, and a verdict that flips only because of the
/// second read.
///
/// It is deliberately a journey and not a rule test — the rule is pinned by
/// `a_reading_of_an_append_is_judged_the_way_the_tree_judges_one`. What can
/// only be checked with models on disk is that the second crop is taken
/// from the right frame and reaches the verdict at all.
#[cfg(feature = "vision")]
#[tokio::test]
async fn a_tree_less_append_is_caught_by_reading_the_frame_before_the_step() {
    use base64::Engine as _;
    use image::{Rgb, RgbImage};

    /// 5×7 bitmaps: H, E, L, O, W, R, D.
    const H: [u8; 7] = [
        0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
    ];
    const E: [u8; 7] = [
        0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
    ];
    const L: [u8; 7] = [
        0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
    ];
    const O: [u8; 7] = [
        0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
    ];
    const W: [u8; 7] = [
        0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
    ];
    const R: [u8; 7] = [
        0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
    ];
    const D: [u8; 7] = [
        0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
    ];
    const SCALE: u32 = 10;

    /// A frame with the given glyphs drawn into one band.
    fn frame(glyphs: &[[u8; 7]]) -> Screenshot {
        let mut img = RgbImage::from_pixel(520, 200, Rgb([255, 255, 255]));
        let (left, top) = (20, 60);
        for (index, glyph) in glyphs.iter().enumerate() {
            let origin = left + index as u32 * (5 * SCALE + SCALE);
            for (row, bits) in glyph.iter().enumerate() {
                for column in 0..5u32 {
                    if bits & (1 << (4 - column)) == 0 {
                        continue;
                    }
                    for dy in 0..SCALE {
                        for dx in 0..SCALE {
                            img.put_pixel(
                                origin + column * SCALE + dx,
                                top + row as u32 * SCALE + dy,
                                Rgb([0, 0, 0]),
                            );
                        }
                    }
                }
            }
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("encode the fixture");
        Screenshot::new(
            base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
            520,
            200,
        )
    }

    if crate::computer::vision::model_download::ocr_model_paths("").is_none() {
        eprintln!(
            "SKIPPED a_tree_less_append_is_caught_by_reading_the_frame_before_the_step: no \
             OCR models under {}",
            crate::computer::vision::model_download::vision_model_dir("").display()
        );
        return;
    }

    let session = ComputerSession::new(Arc::new(HeadlessComputerAdapter::new()));
    // `HELO` held, `WORLD` typed after it without selecting — the append
    // the prompt warns about.
    let before = frame(&[H, E, L, O]);
    let after = frame(&[H, E, L, O, W, R, D]);
    let state = ScreenState::from_parts(Vec::new(), after.clone());

    // What the recognizer made of the change box — the new text — so the
    // assertion is on the verdict and not on the model's spelling of these
    // glyphs.
    let change = crate::computer::vision::pixel_diff(&before, &after);
    let crop = typed_box_from_change(&before, &after, &change, None).expect("one box changed");
    let read_after = crate::computer::vision::ocr_file::ocr_screenshot(&after, Some(crop), "")
        .await
        .expect("the models are installed");
    assert!(
        read_after.is_reliable(),
        "the fixture's new text is not readable: {read_after:?}"
    );
    let typed = squeeze(&read_after.text);
    assert!(!typed.is_empty(), "the changed box holds no text");

    // The band is where both texts live: the change box holds only what
    // was typed, because the old text is exactly what did not change.
    let band = field_band(crop, &after);
    let band_before = crate::computer::vision::ocr_file::ocr_screenshot(&before, Some(band), "")
        .await
        .expect("the models are installed");
    let band_after = crate::computer::vision::ocr_file::ocr_screenshot(&after, Some(band), "")
        .await
        .expect("the models are installed");
    let (shown_before, shown_after) = (squeeze(&band_before.text), squeeze(&band_after.text));
    // The fixture only tests what it claims if the band really did gain
    // text while keeping the old: that is the append shape.
    assert!(
        shown_after.len() > shown_before.len()
            && !shown_before.is_empty()
            && shown_after.contains(&shown_before),
        "the band does not read as the earlier frame plus text \
         (before {shown_before:?}, after {shown_after:?}) — the fixture is not an append"
    );

    // The whole point: the changed box alone reads the new text and would
    // say "confirmed", and the tree-less path has no `prior` to correct it.
    // The band pair is what catches it.
    let hint = session
        .read_back_typed(&typed, &type_step(), None, Some(&before), &state)
        .await
        .expect("the box was read and judged");
    assert_eq!(hint.effect, ActionEffect::Partial, "an append confirmed itself: {hint:?}");
    assert_eq!(hint.verification, StepVerification::Failed);
    assert!(hint.recovery.is_some(), "an append has to say how to fix it");
    // The leak rule holds on the second read too.
    assert!(!format!("{hint:?}").contains(&shown_before), "the reading leaked");
    assert!(!format!("{hint:?}").contains(&shown_after), "the reading leaked");
}

/// A clock repaints every second; the field still has to be readable.
///
/// This is the case that makes counting changed boxes insufficient on a
/// real desktop. With a target, the box that overlaps it is this typing
/// and the one that does not is the clock — and the crop is clipped to the
/// target, so the clock's digits are not read into the comparison.
#[cfg(feature = "vision")]
#[test]
fn a_change_away_from_the_target_is_not_this_typing() {
    let shot = Screenshot::new(String::new(), 800, 600);
    let change = change_in(vec![Rect::new(20, 8, 30, 14), Rect::new(300, 200, 120, 24)], false);
    // Aimed at the field: the field's box is the answer.
    let aimed = typed_box_from_change(&shot, &shot, &change, Some(Rect::new(280, 190, 160, 44)))
        .expect("the box at the target is this typing");
    assert!(aimed.contains(300, 200), "{aimed:?} must cover the field");
    assert!(!aimed.contains(25, 10), "{aimed:?} must not cover the clock");
    // Clipped to the target, not merely centred on it: the reading must
    // not reach a neighbour's text either, which the margin alone would
    // have allowed.
    assert!(aimed.x >= 280 && aimed.y >= 190, "{aimed:?} starts outside the target's box");
    assert!(
        aimed.x as u32 + aimed.width <= 440 && aimed.y as u32 + aimed.height <= 234,
        "{aimed:?} reaches outside the target's box"
    );
    // Aimed nowhere near either change: nothing can be attributed.
    assert!(
        typed_box_from_change(&shot, &shot, &change, Some(Rect::new(600, 400, 100, 40))).is_none()
    );
    // No target at all: two boxes, so no answer — the counting rule is
    // what the target exists to replace.
    assert!(typed_box_from_change(&shot, &shot, &change, None).is_none());
}
