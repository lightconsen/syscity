//! Reading a typed value back off the screen: the tree first, then OCR of
//! the changed box when the tree publishes no field.

use super::*;

impl ComputerSession {
    /// Read a typed value back off the screen, as a person would.
    ///
    /// This is the answer when [`typed_value_hint`] has none: the field is
    /// there, the text went somewhere, and the tree does not publish what the
    /// field now holds. The frame the step just took does. Crop the field,
    /// read it, compare — and report only whether the typed text is in it.
    ///
    /// There are two ways to find the box, because the tree's way does not
    /// reach the screens this exists for:
    ///
    /// - **The tree names exactly one editable field.** Its bounds are the box.
    ///   This is also the only path that can ask "is this field private?"
    ///   before any pixels are taken, so a tree-marked password is never
    ///   cropped.
    /// - **The tree names none** — a tree-less app, or one that publishes
    ///   controls the walker cannot classify as editable. Then the change
    ///   between the two frames is the box: see [`typed_box_from_change`] for
    ///   how it is bounded, and for the changes it refuses rather than reads.
    ///
    /// The second path cannot ask the sensitivity question, and it does not
    /// pretend to: what it reads is what is *drawn* in the changed rectangle,
    /// and a field that masks what it holds draws bullets. That is the same
    /// argument [`ReadBack`] makes for the tree path — the picture has no text
    /// in it to leak — with one difference worth stating: a tree-less secure
    /// field whose renderer shows what it holds would be read. There is no
    /// marker to check, so the guarantee is the renderer's, not this code's.
    ///
    /// `None` is every way of not answering:
    ///
    /// - read-back is off, or this build has no `vision` feature;
    /// - the field cannot be identified — two or more editable elements in the
    ///   tree, or no tree and no single text-shaped change — so there is no
    ///   box to lean in on;
    /// - the tree marked the field sensitive, or it masks what it holds. See
    ///   [`ReadBack`] for why this is checked *before* any pixels are taken;
    /// - the models are not installed. A `stat` of the three files decides
    ///   that before an image is decoded, so a machine that never fetched the
    ///   vision models pays for a file check and nothing else.
    /// - the read is not trustworthy: OCR returned nothing, or the recognition
    ///   confidence is below what [`OcrText::is_reliable`] calls solid.
    ///
    /// A wrong reading is not a failed action *by itself*; what makes it one
    /// is the confidence gate in [`judge_read_back`]. Only a confident reading
    /// that lacks the typed text produces `Failed`, and even then the recovery
    /// is "look and retype", not a second keystroke.
    ///
    /// [`OcrText::is_reliable`]: crate::computer::vision::ocr_file::OcrText::is_reliable
    #[cfg(feature = "vision")]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn read_back_typed(
        &self,
        typed: &str,
        action: &DesktopAction,
        tree_before: Option<&[UiElement]>,
        screenshot_before: Option<&Screenshot>,
        state: &ScreenState,
    ) -> Option<EffectHint> {
        let budget = self.step_budget();
        self.read_back_typed_with_budget(
            typed,
            action,
            tree_before,
            screenshot_before,
            state,
            &budget,
        )
        .await
    }

    #[cfg(feature = "vision")]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_back_typed_with_budget(
        &self,
        typed: &str,
        action: &DesktopAction,
        tree_before: Option<&[UiElement]>,
        screenshot_before: Option<&Screenshot>,
        state: &ScreenState,
        budget: &StepBudget,
    ) -> Option<EffectHint> {
        if typed.is_empty() {
            return None;
        }
        let model_dir = match &self.config.read_back {
            ReadBack::Off => return None,
            ReadBack::InstalledModels => String::new(),
            ReadBack::ModelDir(dir) => dir.clone(),
        };
        let shot = &state.screenshot;
        // Two ways to find the box, and the tree's is preferred because it can
        // also say what the field *is*. See [`typed_box_from_change`] for the
        // other one.
        //
        // An empty tree and no tree are the same case here — a screen that
        // publishes no editable field — so both fall through to the frame.
        // Two or more fields are not: there is no box that can be attributed
        // to this typing, which is the rule [`editable_fields`] exists for.
        let fields = tree_before.map(editable_fields).unwrap_or_default();
        let crop = match fields.as_slice() {
            [field] => {
                // Asked before any pixels are taken: a field the tree calls
                // private is not looked at, whether or not its renderer masks
                // what it holds.
                if !crate::computer::sensitive_ui::scan_sensitive(std::slice::from_ref(field))
                    .is_empty()
                    || masks(field)
                {
                    return None;
                }
                let bounds = field.bounds?;
                if bounds.width == 0 || bounds.height == 0 {
                    return None;
                }
                let space = self.coordinate_space().await?;
                // A mapping built for another frame would crop the wrong part
                // of this one; the frame in hand has to be the frame the space
                // describes.
                if space.image_width != shot.width || space.image_height != shot.height {
                    return None;
                }
                space.screen_rect_to_image(&bounds)
            }
            // No field the tree can name — the screen this feature is really
            // for. The tree was never going to answer here, and neither would
            // a scan: what changed between the two frames is the only thing
            // that says where the typing went.
            [] => {
                let before = screenshot_before?;
                let change = pixel_diff(before, shot);
                // Where the action aimed, in the same pixel space. A `type`
                // with no target aimed at the focus, and nothing here knows
                // where that is — so the counting rule is what answers, and
                // `aim_in_image` already returns `None` for it.
                let aim = self.aim_in_image(action, shot).await;
                typed_box_from_change(before, shot, &change, aim)?
            }
            // Two or more: there is no box that can be attributed to this
            // typing. Guessing one would read the wrong field and compare the
            // other's text against it.
            _ => return None,
        };

        // A `stat` of the three model files, before anything expensive: "the
        // models were never fetched" is the common case on a machine that
        // never asked for vision, and it must not cost a decode.
        let preset = crate::computer::vision::model_download::configured_preset();
        if crate::computer::vision::model_download::ocr_model_paths_for(&model_dir, preset)
            .is_none()
        {
            tracing::debug!(
                "no OCR models ({}) installed; the typed value could not be read back",
                preset.key()
            );
            return None;
        }

        let read = crate::computer::budget::within(
            budget,
            "reading the field back",
            tokio::time::timeout(
                READ_BACK_TIMEOUT,
                crate::computer::vision::ocr_file::ocr_screenshot(shot, Some(crop), &model_dir),
            ),
        )
        .await
        .ok()? // out of step budget
        .ok()? // read-back timed out
        .ok()?; // OCR could not run at all

        // What the field held before the step, when the tree publishes it —
        // which is a different fact from "the tree could answer", because
        // [`typed_value_hint`] also refuses when more than one field moved or
        // the counts differ. It is handed to the OCR verdict so the reading is
        // held to the same standard the tree is: a field that kept its old
        // text *and* took the new one is an append, and a reading alone cannot
        // tell that from a replacement.
        let prior = fields.first().and_then(|field| field.value.as_deref());
        if prior.is_some() {
            return judge_read_back(typed, &read, prior);
        }

        // The tree published no value — the screen this path exists for — so
        // nothing yet says whether the field kept text from before. Paid for
        // only when the answer could change the verdict: a reading that does
        // not contain the typed text is already `Partial`, and one that matches
        // it exactly cannot have anything left over. Everything else is "the
        // text landed, and the box may hold more than the text", which is
        // precisely the question an append asks.
        //
        // The verdict below is what today's code would return. Everything
        // after this point may only make it *narrower* — a neighbour read into
        // a wide box must never be able to confirm a typing that did not land,
        // which is why the append test gets its own pair of reads instead of
        // replacing the one the verdict is built on.
        let base = judge_read_back(typed, &read, None);
        if !needs_prior(&read, typed) {
            return base;
        }
        let Some(before) = screenshot_before else {
            return base;
        };
        // The crop was computed in the *after* frame's pixel space, and a
        // frame of different dimensions is a place, not the place: a display
        // that reconfigured mid-step, or a crop against a full-screen frame.
        if before.width != shot.width || before.height != shot.height {
            return base;
        }
        // The changed box holds the *new* text and nothing else — the old text
        // is exactly what did not change, so it lies outside. Reading that box
        // in the before frame would answer "" for every append, which is not a
        // narrow miss but the wrong question. The field is a horizontal band,
        // not the change: widen to the full row, where both frames hold the old
        // text *and* the new, and identical neighbours cancel between them.
        let band = field_band(crop, shot);
        let Some((read_band_before, read_band_after)) = self
            .read_band_pair(before, shot, band, &model_dir, budget)
            .await
        else {
            return base;
        };
        if band_kept_its_old_text(
            &squeeze(&read_band_before.text),
            &squeeze(&read_band_after.text),
            &squeeze(typed),
        ) {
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
        base
    }

    /// Read the same band out of the frame before the step and the one after.
    ///
    /// Both or neither: a pair is what makes static neighbours cancel, and one
    /// half of a comparison is not evidence. Every failure — no budget left, a
    /// timeout, OCR unable to run, a reading too poor to use — returns `None`,
    /// which leaves the caller's existing verdict standing rather than
    /// downgrading a `Confirmed` because a second opinion could not be had.
    #[cfg(feature = "vision")]
    pub(super) async fn read_band_pair(
        &self,
        before: &Screenshot,
        after: &Screenshot,
        band: Rect,
        model_dir: &str,
        budget: &StepBudget,
    ) -> Option<(
        crate::computer::vision::ocr_file::OcrText,
        crate::computer::vision::ocr_file::OcrText,
    )> {
        let read = |frame: &Screenshot| {
            let frame = frame.clone();
            let model_dir = model_dir.to_string();
            async move {
                crate::computer::budget::within(
                    budget,
                    "reading the field around the typing",
                    tokio::time::timeout(
                        READ_BACK_TIMEOUT,
                        crate::computer::vision::ocr_file::ocr_screenshot(
                            &frame,
                            Some(band),
                            &model_dir,
                        ),
                    ),
                )
                .await
            }
        };
        // Sequential, not concurrent: the engine is one shared session behind
        // a mutex, so two in flight would only queue and hold the lock longer.
        let (Ok(Ok(Ok(old))), Ok(Ok(Ok(new)))) = (read(before).await, read(after).await) else {
            return None;
        };
        let usable = |text: &crate::computer::vision::ocr_file::OcrText| {
            text.is_reliable() && !text.text.trim().is_empty()
        };
        // An empty *after* band is the one case that is not "unusable": a field
        // cleared and retyped elsewhere in the row would read as absent, and
        // the append test needs a reading it can trust. Both are required.
        if usable(&old) && usable(&new) {
            Some((old, new))
        } else {
            None
        }
    }
}
