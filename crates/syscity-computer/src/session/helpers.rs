//! Pure helpers: role normalisation, the tree-value verdict, the read-back
//! box arithmetic, and the per-app predicates. No session, no adapter.

use super::*;

/// The accessibility action a rung would perform for this target.
///
/// The whole action is passed because `SetValue` carries text: the gate only
/// asks *which* action a rung would send, never *what* it writes.
pub(super) fn ax_action_for(target: &ClickTarget, action: &DesktopAction) -> crate::AxAction {
    match (target, action) {
        (_, DesktopAction::Semantic { action, .. }) => action.clone(),
        (_, DesktopAction::Type { target: Some(_), .. }) => {
            crate::AxAction::SetValue { value: String::new() }
        }
        _ => crate::AxAction::Press,
    }
}

/// A verdict derived from the UI tree rather than from pixels.
///
/// The pixel diff can only answer "something changed". Some actions have an
/// exact expected effect — typing `hello` should leave the field holding
/// `hello`, not `hel` — and the tree can say whether it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectHint {
    pub effect: ActionEffect,
    pub verification: StepVerification,
    pub recovery: Option<String>,
}

/// Compare editable field values before and after typing.
///
/// Returns `None` when the tree cannot answer — no editable field changed,
/// more than one did, or a field is masked (a secure field reports bullets,
/// not the text) — and the caller falls back to the pixel diff.
///
/// A field that changed and now contains the typed text is *not* automatically
/// a success: appending to a field that already held something also produces
/// that. [`was_appended`] separates the two from the field's own before and
/// after values, which is what this reads them for.
pub(crate) fn typed_value_hint(
    before: &[UiElement],
    after: &[UiElement],
    typed: &str,
) -> Option<EffectHint> {
    if typed.is_empty() {
        return None;
    }
    let before_fields = editable_values(before);
    let after_fields = editable_values(after);
    if before_fields.is_empty() || before_fields.len() != after_fields.len() {
        return None;
    }
    // Both values, not just the one after: `contains` cannot tell a
    // replacement from an append, and the field's old contents are what make
    // the difference decidable. See [`was_appended`].
    let mut changed: Option<(&str, &str)> = None;
    for ((role, before_value), (after_role, after_value)) in before_fields.iter().zip(&after_fields)
    {
        if role != after_role || is_masked(role, before_value) || is_masked(role, after_value) {
            return None;
        }
        if before_value != after_value {
            if changed.is_some() {
                // More than one field moved: we cannot attribute the text.
                return None;
            }
            changed = Some((before_value.as_str(), after_value.as_str()));
        }
    }
    let (was, actual) = changed?;
    if actual.contains(typed) {
        // The typed text is in the field — but so may be the text that was
        // there before it. Appending is the mistake the prompt itself warns
        // about, and a field holding `JohnJane` contains `Jane`.
        if was_appended(was, actual, typed) {
            return Some(EffectHint {
                effect: ActionEffect::Partial,
                verification: StepVerification::Failed,
                recovery: Some(
                    "the field still holds what was in it before, and the new text was added to \
                     that rather than replacing it — select all and retype the whole value; \
                     typing into a field that already has content appends to it"
                        .to_string(),
                ),
            });
        }
        return Some(EffectHint {
            effect: ActionEffect::Confirmed,
            verification: StepVerification::Verified,
            recovery: None,
        });
    }
    Some(EffectHint {
        effect: ActionEffect::Partial,
        verification: StepVerification::Failed,
        recovery: Some(
            "only part of the text landed in the field — click the field, select all, and retype; \
             do not retype on top of it without clearing first"
                .to_string(),
        ),
    })
}

/// Whether the typed text was *inserted* into the field rather than replacing
/// what it held.
///
/// The tree publishes the field's value on both sides of the step, so this is
/// decidable rather than guessed: if deleting one occurrence of `typed` from
/// what the field holds now leaves exactly what it held before, the keystrokes
/// went *between* existing characters and the old text is still there. That
/// covers all three shapes — typed at the end (`John` + `Jane` → `JohnJane`),
/// typed at the front, and typed in the middle between two selections.
///
/// Typing into an empty field is not this: `""` + `hello` is the ordinary
/// case, and it is what "typing into a field" means.
///
/// The one shape it cannot separate is a field with a fixed affix — a `$`
/// before an amount reads `$12` after typing `12` from empty — which reports
/// as an append. That is a false `Partial`, in the safe direction: it asks the
/// model to look at the field, where the old behaviour reported a false
/// `Confirmed` and asked it to look at nothing.
pub(super) fn was_appended(was: &str, actual: &str, typed: &str) -> bool {
    if was.is_empty() || typed.is_empty() {
        return false;
    }
    // `contains` already held, so at least one occurrence exists.
    actual.match_indices(typed).any(|(start, _)| {
        let mut rest = String::with_capacity(actual.len() - typed.len());
        rest.push_str(&actual[..start]);
        rest.push_str(&actual[start + typed.len()..]);
        rest == was
    })
}

/// Normalized role: lowercase, alphanumerics only, so `AXTextField`,
/// `text field` and `textfield` compare equal.
pub(super) fn normalized_role(role: &str) -> String {
    role.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Name an element the way a page can be asked about it.
///
/// The tree is the better source — it carries the role the page itself
/// exposed — but a label-only target already says enough to look it up.
pub(super) fn page_target(target: &ClickTarget, resolved: Option<&ActionTarget>) -> PageTarget {
    if let Some(element) = resolved.and_then(|r| r.element.as_ref()) {
        return PageTarget::new(element.role.clone(), element.label.clone());
    }
    match target {
        ClickTarget::ElementRoleLabel { role, label } => {
            PageTarget::new(role.clone(), Some(label.clone()))
        }
        ClickTarget::ElementLabel(label) => PageTarget::new("", Some(label.clone())),
        _ => PageTarget::new("", None),
    }
}

/// The key that activates an element once it holds focus.
///
/// Toggle-like controls — buttons, check boxes, radio buttons, switches, tab
/// items — answer to Space. Things activated from a menu or a list — links,
/// menu items, rows — answer to Return. The distinction matters because the
/// wrong key is not a no-op: Return on a focused text field submits the form.
pub(super) fn activation_key(role: &str) -> &'static str {
    let role = normalized_role(role);
    let space = role.contains("button")
        || role.contains("checkbox")
        || role.contains("radiobutton")
        || role.contains("switch")
        || role.contains("toggle")
        || role.contains("tabitem")
        || role.contains("segmentedcontrol")
        || role.ends_with("tab");
    if space {
        "space"
    } else {
        "enter"
    }
}

pub(super) fn is_editable(role: &str) -> bool {
    let role = normalized_role(role);
    role.contains("textfield")
        || role.contains("textarea")
        || role.contains("combobox")
        || role.contains("searchfield")
        || role == "edit"
}

pub(super) fn is_masked(role: &str, value: &str) -> bool {
    normalized_role(role).contains("secure")
        || normalized_role(role).contains("password")
        || value.starts_with('•')
        || value.starts_with('\u{2022}')
}

/// `(normalized role, value)` for every editable field, depth-first.
pub(super) fn editable_values(tree: &[UiElement]) -> Vec<(String, String)> {
    fn walk(element: &UiElement, out: &mut Vec<(String, String)>) {
        if is_editable(&element.role) {
            out.push((normalized_role(&element.role), element.value.clone().unwrap_or_default()));
        }
        for child in &element.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for root in tree {
        walk(root, &mut out);
    }
    out
}

/// Every editable element in the tree, depth-first.
///
/// The read-back needs the element, not its value — the bounds are the box to
/// crop and the id is what makes it addressable. `&'a UiElement` borrows the
/// tree the step started from. Gated with its only caller: a build without the
/// vision feature cannot crop anything to read.
#[cfg(feature = "vision")]
pub(super) fn editable_fields(tree: &[UiElement]) -> Vec<&UiElement> {
    fn walk<'a>(element: &'a UiElement, out: &mut Vec<&'a UiElement>) {
        if is_editable(&element.role) {
            out.push(element);
        }
        for child in &element.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    for root in tree {
        walk(root, &mut out);
    }
    out
}

/// Whether a field renders what it holds as bullets.
///
/// The same test [`is_masked`] makes of a value, asked of an element whose
/// value may be absent — which is exactly the field this read-back exists for.
/// A secure or password role is enough on its own: the platform does not have
/// to have published the masked text for the field to be one. Gated with its
/// only caller, like [`editable_fields`].
#[cfg(feature = "vision")]
pub(super) fn masks(field: &UiElement) -> bool {
    let role = normalized_role(&field.role);
    role.contains("secure")
        || role.contains("password")
        || field
            .value
            .as_deref()
            .is_some_and(|value| is_masked(&field.role, value))
}

/// Which rectangle of the screen the typing went into, when the tree cannot
/// say.
///
/// This is the tree-less half of the read-back, and it exists because the
/// tree's half is unavailable exactly where the answer matters most. A screen
/// that publishes no tree — a canvas app, an Electron input that exposes
/// nothing, a remote desktop — is also a screen whose scan supplies no
/// editable field: the detector names a `text_field` in the *outline*, but
/// that element never enters `tree_before`, and OCR's elements carry
/// `role: "text"`, which [`is_editable`] does not match. So on such a screen
/// there is no `editable_fields` answer and no box to crop, and "type, then
/// look to confirm" — the thing a person does without thinking — had no
/// implementation.
///
/// What is left is what a person has: the frame before, the frame after, and
/// the knowledge that typing changes pixels. The box that changed is the box
/// to lean in on. Three ways of not answering, each for a reason that would
/// make a guess wrong:
///
/// - **Nothing in either frame.** There is no comparison, so no change.
/// - **The change is not text-shaped.** A whole window repainting: a box that
///   covers a large part of the frame is not evidence about one field, and
///   cropping it would ask OCR "what does this screen say" and then compare
///   that with the typed text. A containment test that could pass by accident
///   is worse than no test.
/// - **More than one box changed and nothing says which is the field.** Two
///   fields changing at once means the typing cannot be attributed to either;
///   that is the same rule [`editable_fields`] applies when it refuses two
///   candidates.
///
/// # Why the caller's target matters
///
/// Counting changed boxes alone is not enough on a real desktop: a menu-bar
/// clock repaints every second, a spinner turns, a video plays. On such a
/// screen "exactly one box changed" is almost never true, and the read-back
/// would be dead on the very screens it exists for.
///
/// So when the action named a target, the target decides: a changed box that
/// overlaps it is this typing, and a changed box elsewhere is the clock. The
/// crop is clipped to the target's own box, which also stops a neighbour's
/// text from being read in and matched against what was typed.
///
/// `aim` is in the pixel space of `after`, like the regions. `None` means the
/// action named no target — a bare `type` into whatever holds focus — and the
/// counting rule is what is left. That case is the honest ceiling of this
/// function: it cannot tell a field from a clock, so it only answers when the
/// screen offers exactly one candidate.
///
/// All boxes are in the pixel space of `after` — the same space
/// [`ScreenState::diff`] reports its regions in.
///
/// A caret is the case that makes this narrow: it blinks inside the field, so
/// the changed box is the caret's body, not the field's. Widening it by a
/// fixed margin is deliberate — the reading needs a box big enough to hold
/// text, and a caret's box is not.
#[cfg(feature = "vision")]
pub(super) fn typed_box_from_change(
    before: &Screenshot,
    after: &Screenshot,
    change: &crate::screen_state::PixelDiffResult,
    aim: Option<Rect>,
) -> Option<Rect> {
    /// How far past a changed box the reading looks, in image pixels.
    ///
    /// A caret blinks *inside* the field, so its box is a few pixels wide and
    /// says nothing about where the text is. The field it sits in is the thing
    /// that changed; the margin is what turns one into the other.
    const TEXT_MARGIN: i32 = 24;
    /// The largest share of the frame a "field" may cover.
    ///
    /// Beyond this the change is the screen, not a field — a page load, a
    /// theme switch, a window that just came forward. Cropping it and calling
    /// the result a field's value would confirm any typing anywhere.
    const MAX_FRAME_SHARE: f32 = 0.5;

    if before.width == 0 || before.height == 0 || after.width == 0 || after.height == 0 {
        return None;
    }
    // The regions are only comparable when both frames are in one space. A
    // capture taken while the display reconfigured — or a crop against a
    // full-screen frame — would compare unrelated pixels, and the box it
    // produced would be a place, not the place.
    if before.width != after.width || before.height != after.height {
        return None;
    }
    // A region list that was cut short cannot say how many boxes changed, and
    // both rules below turn on counting them.
    if change.regions_truncated {
        return None;
    }
    let frame = after.width as f32 * after.height as f32;
    let region = match aim {
        Some(aim) => {
            // The boxes that touch the target. A box somewhere else on the
            // screen is not this typing, however much it changed.
            let mut touching = change
                .changed_regions
                .iter()
                .filter(|region| region.overlaps(&aim));
            let first = *touching.next()?;
            if touching.next().is_some() {
                // Two changes inside the target's own box: the field and
                // something drawn over it, or a menu that opened under the
                // pointer. Nothing here says which is the text.
                return None;
            }
            if first.width as f32 * first.height as f32 > frame * MAX_FRAME_SHARE {
                return None;
            }
            first
        }
        None => {
            let [region] = change.changed_regions.as_slice() else {
                return None;
            };
            let box_area = region.width as f32 * region.height as f32;
            if box_area > frame * MAX_FRAME_SHARE {
                return None;
            }
            *region
        }
    };

    // The margin widens the change to something readable, and the frame is the
    // enclosing bound. When the action named a target, the target is the other
    // bound: a crop that reached past it would read a neighbour's text and
    // compare that with what was typed, which is a confirmation the typing did
    // not earn.
    let mut x = region.x.saturating_sub(TEXT_MARGIN).max(0);
    let mut y = region.y.saturating_sub(TEXT_MARGIN).max(0);
    let mut right =
        (region.x as i64 + region.width as i64 + TEXT_MARGIN as i64).min(after.width as i64) as i32;
    let mut bottom = (region.y as i64 + region.height as i64 + TEXT_MARGIN as i64)
        .min(after.height as i64) as i32;
    if let Some(aim) = aim {
        let aim_right = aim.x.saturating_add(aim.width as i32);
        let aim_bottom = aim.y.saturating_add(aim.height as i32);
        x = x.max(aim.x);
        y = y.max(aim.y);
        right = right.min(aim_right);
        bottom = bottom.min(aim_bottom);
    }
    let width = (right - x).max(0) as u32;
    let height = (bottom - y).max(0) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(Rect::new(x, y, width, height))
}

/// Whether a band that gained text still reads as holding what it held.
///
/// The question an append asks, asked of two *readings* rather than of a typed
/// string and a value: the recognizer is free to spell the same glyphs
/// differently in two crops, so the test cannot be "the typed text is still
/// there". It is the weaker, still decisive one — the old reading survives
/// inside the new one, and the new one is longer — which is what an append
/// produces and what a replacement destroys.
///
/// Two things keep it from firing on a replacement:
///
/// - the earlier band must have held *something*: an empty band was not a
///   field, and "nothing survived" is trivially true of it;
/// - the new band must hold more than the typed text accounts for. If a field
///   is replaced with text that happens to contain the old text as a run
///   (`cat` → `concatenate`), the new band reads as the typed text plus a
///   little, and the old reading (`cat`) does survive — the honest verdict
///   there is a coin flip between "typed over it" and "typed onto it", and the
///   safe direction is the one that asks the model to look. The typed text is
///   passed in so this can be measured against the band, not assumed.
#[cfg(feature = "vision")]
pub(super) fn band_kept_its_old_text(old_band: &str, new_band: &str, typed: &str) -> bool {
    if old_band.is_empty() {
        return false;
    }
    if new_band.len() <= old_band.len() {
        return false;
    }
    if !new_band.contains(old_band) {
        return false;
    }
    // The old reading surviving is necessary but not sufficient: if the whole
    // band reads as the typed text, the old text was replaced by text that
    // merely contains it. The extra characters have to exist somewhere the
    // typing does not account for.
    new_band.len() > typed.len()
}

/// The full-width row a field sits in, given the changed box inside it.
///
/// The box that changed is the *new* text. An append's old text is precisely
/// what did not change, so it lies beside that box rather than in it, and a
/// reading confined to the box would answer "" for every append — the wrong
/// question answered confidently. Widening to the whole row is what puts both
/// texts in one crop; the cost is that the row holds neighbours too, which is
/// what pairing it with the same row in the earlier frame pays for: identical
/// pixels read the same on both sides and cancel in the append test.
///
/// Clamped to the frame, because a crop past the edge is not a wider field.
#[cfg(feature = "vision")]
pub(super) fn field_band(crop: Rect, frame: &Screenshot) -> Rect {
    let top = crop.y.max(0) as u32;
    let height = crop.height.min(frame.height.saturating_sub(top));
    Rect::new(0, crop.y, frame.width, height)
}

/// A reading with its whitespace removed.
///
/// Two readings of one field differ in whitespace when the detector splits a
/// line differently, and that is not a character in the field. The same rule
/// [`judge_read_back`] applies, in the one place both readings are compared to
/// each other rather than to a typed string.
#[cfg(feature = "vision")]
pub(super) fn squeeze(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether the band pair should be read at all.
///
/// This is the gate on the extra decodes the tree-less path may pay for. It
/// asks the one question that every append and nothing else answers *yes* to:
/// did the typing land? A reading that does not contain the typed text is
/// already `Partial` and no earlier frame can change that; a reading below the
/// confidence floor is `None` either way; and an empty typed string has no
/// question to ask.
///
/// It deliberately does **not** require the reading to have characters the
/// typing does not account for. That was the first version of this gate and it
/// was wrong for exactly the case it was written for: the box that changed is
/// the *new* text, so on an append it reads as the typed text and nothing more
/// — the old text did not change and so lies outside the box. "The box holds
/// only what I typed" is therefore evidence *for* an append, not against one,
/// and gating on its absence meant the extra read never happened.
///
/// The cost of the wider gate is a band pair on every tree-less typing step
/// that reads back cleanly. That is two decodes on a path that already paid
/// for one, and it buys the only answer the screen can give.
#[cfg(feature = "vision")]
pub(super) fn needs_prior(read: &crate::ocr::OcrText, typed: &str) -> bool {
    if read.text.trim().is_empty() || !read.is_reliable() {
        return false;
    }
    let wanted = squeeze(typed);
    if wanted.is_empty() {
        return false;
    }
    squeeze(&read.text).contains(&wanted)
}

/// Turn what OCR read into a verdict, dropping the reading itself.
///
/// Free rather than a method: the comparison needs no session, no adapter
/// and no display, so it is testable with two strings — and keeping it out
/// of the impl is what lets the test prove the recognized text never
/// reaches the `EffectHint` it produces.
///
/// Nothing found is not evidence of an empty field — a font the recognizer
/// cannot parse reads as nothing too — and low confidence is not evidence
/// of a typo. Both are `None`, "the screen could not answer".
///
/// Whitespace is stripped from both sides before comparing: a field
/// renders `hello world` the same way at the right point size, and an OCR
/// line break is an artifact of the detector, not a character in the
/// field.
///
/// `prior` is what the field held before the step, when the tree knows it —
/// a reading cannot say on its own whether the typed text replaced the field's
/// contents or was added to them, and this is the same containment question
/// [`typed_value_hint`] answers from the tree. When it is `None` (the tree-less
/// screen this path exists for) the answer is the older, weaker one: a reading
/// that contains the typed text confirms, because nothing available can say
/// what else the field holds.
#[cfg(feature = "vision")]
pub(crate) fn judge_read_back(
    typed: &str,
    read: &crate::ocr::OcrText,
    prior: Option<&str>,
) -> Option<EffectHint> {
    if read.text.trim().is_empty() || !read.is_reliable() {
        return None;
    }
    let shown = squeeze(&read.text);
    let wanted = squeeze(typed);
    if wanted.is_empty() {
        return None;
    }
    if shown.contains(&wanted) {
        if let Some(prior) = prior {
            // The tree said what was there before, so an append is decidable
            // here the same way it is on the tree path — and for the same
            // reason: a field holding both the old text and the new one
            // contains the new one.
            if was_appended(&squeeze(prior), &shown, &wanted) {
                return Some(EffectHint {
                    effect: ActionEffect::Partial,
                    verification: StepVerification::Failed,
                    recovery: Some(
                        "the field still holds what was in it before, and the new text was added \
                         to that rather than replacing it — select all and retype the whole \
                         value; typing into a field that already has content appends to it"
                            .to_string(),
                    ),
                });
            }
        }
        return Some(EffectHint {
            effect: ActionEffect::Confirmed,
            verification: StepVerification::Verified,
            recovery: None,
        });
    }
    Some(EffectHint {
        effect: ActionEffect::Partial,
        verification: StepVerification::Failed,
        recovery: Some(
            "the field does not read back as the text that was typed — click it, select all, \
             and retype; the reading is optical and is not proof the text is missing, so \
             check the field before typing again"
                .to_string(),
        ),
    })
}

/// Whether an action is aimed at an application at all.
///
/// The distinction the per-app boundary turns on. A screenshot, a tree read, a
/// clipboard read and a system query observe the machine; they are not what an
/// allowlist exists to stop, and refusing them would make a locked-down session
/// unable to see what it is allowed to work on. Everything the ladder can
/// deliver — a click, a keystroke, a launch, a window move, a process kill — is,
/// including the actions that name their target only by coordinate. That is
/// deliberate: an action whose app cannot be established is not thereby inside
/// the list.
pub(super) fn aims_at_an_app(action: &DesktopAction) -> bool {
    !matches!(
        action,
        DesktopAction::Screenshot { .. }
            | DesktopAction::ReadUiTree { .. }
            | DesktopAction::ListWindows
            | DesktopAction::Wait { .. }
            | DesktopAction::ClipboardGet
            | DesktopAction::GetSystemStatus
            | DesktopAction::ListProcesses { .. }
    )
}

/// What an action says about which app it is aimed at.
///
/// Three states rather than two, because the two kinds of "no app" call for
/// opposite answers: silence (a coordinate, a bare key press) is answered by
/// asking who would receive the event, while a claim that cannot be
/// corroborated (an element whose app the snapshot does not carry) has to be
/// refused — something was asserted, and nothing bore it out.
pub(super) enum Claim {
    /// The action names this app, or an element the adapter says belongs to it.
    App(String),
    /// The action names a target that cannot be placed in an app.
    Unresolved,
}

/// The refusal for a named target whose app could not be established.
pub(super) fn format_unresolved_app(entries: Vec<String>) -> String {
    format!(
        "this action targets an element, window, or process whose application could not be \
         established, and [computer] allow_apps is set ({}) — it cannot be shown to stay inside \
         the list. Re-read the UI tree so the app is recorded with the element, then target a \
         fresh element id in an allowed app (or ask the operator to add this app to the list); \
         the action was not sent",
        entries.join(", ")
    )
}

/// Whether the action's *defined* target claims to be an app, as opposed to
/// a coordinate or a focused window.
///
/// Different from [`aims_at_an_app`], which asks whether the action reaches an
/// app at all. This asks whether the action itself carries a target that the
/// boundary must judge — and any claim that cannot be corroborated is refused
/// rather than treated as "names nothing" (which would ask who receives the
/// event instead of refusing). That includes window actions, whose title
/// pattern is not an application name, and process actions identified only by
/// pid: neither can be placed inside an allowlist by asking who receives an
/// input event, so both are `Unresolved` claims, not unattributed input.
pub(super) fn names_an_app(action: &DesktopAction) -> bool {
    matches!(
        action,
        DesktopAction::LaunchApp { .. }
            | DesktopAction::ActivateWindow { .. }
            | DesktopAction::CloseWindow { .. }
            | DesktopAction::GetWindowGeometry { .. }
            | DesktopAction::MoveWindow { .. }
            | DesktopAction::ResizeWindow { .. }
            | DesktopAction::MinimizeWindow { .. }
            | DesktopAction::MaximizeWindow { .. }
            | DesktopAction::KillProcess { .. }
            | DesktopAction::RestartProcess { .. }
            | DesktopAction::SetProcessPriority { .. }
    )
}

/// Every click target an action carries, in delivery order.
pub(super) fn click_targets(action: &DesktopAction) -> Vec<&ClickTarget> {
    match action {
        DesktopAction::Click { target, .. }
        | DesktopAction::DoubleClick { target, .. }
        | DesktopAction::Hover { target }
        | DesktopAction::Scroll { target, .. }
        | DesktopAction::Semantic { target, .. } => vec![target],
        DesktopAction::Type { target: Some(target), .. } => vec![target],
        DesktopAction::Drag { from, to, .. } => vec![from, to],
        _ => Vec::new(),
    }
}

/// What the caller must change when an action was refused before it ran.
///
/// Only errors the *caller* can fix are listed: a timeout or a tool failure
/// may succeed on retry and must not be turned into a refusal.
pub(super) fn refusal_recovery(error: &ComputerError) -> Option<&'static str> {
    match error {
        ComputerError::StaleElement(_) => Some(
            "re-read the UI tree (screen_state) and target a fresh element id — the snapshot this \
             id came from is gone",
        ),
        ComputerError::ElementNotFound(_) => Some(
            "no element matched — re-read the UI tree and target a current element id, label, or \
             screen coordinates",
        ),
        // Different advice from "not found": the element may exist, the read
        // just did not reach it. Re-aiming would waste the turn.
        ComputerError::TreeIncomplete(_) => Some(
            "the element was not in the part of the tree that was read — re-read the UI tree with \
             a larger max_depth, then target a fresh element id",
        ),
        ComputerError::AmbiguousTarget(_) => Some(
            "more than one element matched — use the element id of the one you mean, or add its \
             role to the target",
        ),
        ComputerError::AccessibilityDenied => Some(
            "grant Accessibility permission to the gateway (System Settings → Privacy & Security \
             → Accessibility), then retry",
        ),
        ComputerError::UnsupportedPlatform(_) => Some(
            "this adapter cannot perform the action — target screen coordinates instead of an \
             element, or use another interface",
        ),
        ComputerError::NoDisplay => {
            Some("no display is available; desktop actions cannot run until one is")
        }
        ComputerError::BlankScreen(_) => Some(
            "the screen is blank — nobody is logged in to the remote desktop, or the session is \
             locked. A desktop has to be open for actions to land anywhere",
        ),
        ComputerError::BackgroundInputUnavailable(_) => Some(
            "this action cannot be delivered without the foreground — target an element the \
             accessibility tree can act on, use the page rung, or ask for foreground input",
        ),
        ComputerError::NotInitialized => {
            Some("the computer adapter is not initialized; configure desktop access first")
        }
        // The step ran out of the time the caller gave it. Retrying the same
        // step with the same ceiling will hit the same wall; the fix is either
        // more budget or a smaller step (a narrower tree read, an element id
        // instead of a screen-wide settle).
        ComputerError::BudgetExhausted(_) => Some(
            "the step spent its time budget before this action could be delivered — raise the \
             step budget, or narrow the step (target an element id, read the tree shallower)",
        ),
        _ => None,
    }
}
