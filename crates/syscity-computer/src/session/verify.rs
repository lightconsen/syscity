//! Verification: settling the screen, checking the step, and diffing the
//! frame the action was aimed at.

use super::*;

impl ComputerSession {
    /// Take the pre-action filesystem snapshots.
    /// Take filesystem snapshots of the configured paths before a step.
    ///
    /// Returns how many snapshots were taken and the id of the last one (the
    /// most recent rollback checkpoint). This never snapshots desktop/UI state.
    pub(super) async fn snapshot_before(&self) -> (usize, Option<String>) {
        if self.config.snapshot_paths.is_empty() {
            return (0, None);
        }
        let Some(ref mgr) = self.rollback_manager else {
            return (0, None);
        };
        let mut taken = 0;
        let mut mgr = mgr.lock().await;
        for path_str in &self.config.snapshot_paths {
            let path = std::path::Path::new(path_str);
            let result = if tokio::fs::metadata(path)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                mgr.snapshot_directory(path).await
            } else {
                mgr.snapshot_file(path).await
            };
            match result {
                Ok(_) => taken += 1,
                Err(e) => tracing::warn!("failed to snapshot '{}': {}", path_str, e),
            }
        }
        let id = if taken > 0 {
            mgr.last_snapshot_id()
        } else {
            None
        };
        (taken, id)
    }

    /// Wait for the screen to stop changing, returning the settled state.
    ///
    /// The first capture is the one verification needs anyway, so a settled
    /// screen costs one screenshot instead of a fixed sleep plus one.
    ///
    /// With a [`PerceptionHub`](crate::perception::PerceptionHub)
    /// attached the wait is event-driven: the hub's frame stream is awaited
    /// instead of sleeping and polling, and the settle rules (`stable_threshold`,
    /// `min_window_ms`, the baseline-vs-previous reference switch) are
    /// identical — see `PerceptionHub::wait_quiet`. Without a hub, or when the
    /// hub produced no frame before its deadline, the original polling loop
    /// runs unchanged.
    pub(super) async fn settle_and_capture(
        &self,
        before: Option<&Screenshot>,
        budget: &StepBudget,
    ) -> (Option<ScreenState>, bool) {
        let cfg = self.settle_config();
        let floor = Duration::from_millis(cfg.min_window_ms);

        let mut shot = None;
        let mut event_driven = false;
        if let Some(hub) = self.perception_hub() {
            let after_seq = hub.begin_action(before);
            // A ceiling even without a step budget: an attached hub whose
            // capture task died (no frames at all) must fall back to polling
            // rather than wait forever. The ceiling mirrors the worst case of
            // the polling loop's sleep schedule (and never undercuts the floor).
            let ceiling = Duration::from_millis(
                cfg.initial_delay_ms.saturating_add(
                    cfg.poll_interval_ms
                        .saturating_mul(cfg.max_rounds.max(1) as u64),
                ),
            )
            .max(floor);
            let mut deadline = tokio::time::Instant::now() + ceiling;
            if let Some(left) = budget.remaining() {
                deadline = deadline.min(tokio::time::Instant::now() + left);
            }
            shot = hub
                .wait_quiet(after_seq, cfg.stable_threshold, floor, Some(deadline))
                .await;
            event_driven = shot.is_some();
            if shot.is_none() {
                tracing::info!("perception hub produced no frame; falling back to polling");
            }
        }
        let shot = match shot {
            Some(shot) => shot,
            None => match self.poll_settle(before, budget).await {
                Some(shot) => shot,
                None => return (None, event_driven),
            },
        };

        // The tree read is the other half of the post-action capture, and it
        // is the half that walks a full accessibility tree. If it cannot
        // finish in what is left, the screenshot alone still tells the
        // verifier something; an empty tree tells it exactly as much as a
        // timed-out one would.
        let tree = crate::budget::within(
            budget,
            "the post-action tree read",
            self.adapter.read_ui_tree(None),
        )
        .await
        .map(|result| result.unwrap_or_default())
        .unwrap_or_else(|e| {
            tracing::info!("post-action tree read skipped: {}", e);
            Vec::new()
        });
        (Some(ScreenState::from_parts(tree, shot)), event_driven)
    }

    /// The effective settle settings: an attached hub's threshold and floor
    /// govern the settle it drives, so the two sets of knobs cannot disagree.
    fn settle_config(&self) -> SettleConfig {
        let mut cfg = self.config.settle;
        if let Some(hub) = self.perception_hub() {
            let hub_cfg = hub.config();
            cfg.stable_threshold = hub_cfg.stable_threshold;
            cfg.min_window_ms = hub_cfg.min_window_ms;
        }
        cfg
    }

    /// The original sleep-and-poll settle loop, kept as the fallback for a
    /// session with no perception hub (and for a hub that never published).
    pub(super) async fn poll_settle(
        &self,
        before: Option<&Screenshot>,
        budget: &StepBudget,
    ) -> Option<Screenshot> {
        let cfg = self.settle_config();
        let mut previous = before.cloned();
        let mut settled_shot = None;
        let started = std::time::Instant::now();
        let floor = Duration::from_millis(cfg.min_window_ms);
        // With no baseline there is nothing to be "not changed from", so the
        // floor would only cost time without answering anything.
        let mut observed_change = before.is_none();

        for round in 0..cfg.max_rounds.max(1) {
            let delay = if round == 0 {
                cfg.initial_delay_ms
            } else {
                cfg.poll_interval_ms
            };
            // Settling is where a step spends most of its time, and it is
            // also the most expandable part: stopping it at the deadline is
            // honest (the last capture is still a capture) where a timeout
            // cut from outside is not.
            let delay = Duration::from_millis(delay);
            if budget.is_exhausted() {
                tracing::info!("settle stopped: the step budget is spent");
                break;
            }
            tokio::time::sleep(budget.cap(delay)).await;
            if budget.is_exhausted() {
                tracing::info!("settle stopped after its wait: the step budget is spent");
                break;
            }

            // The capture is part of what the step pays for: a screenshot
            // that outlasts the budget is a setTimeout from outside, which is
            // exactly what the budget exists to avoid.
            //
            // `screenshot_fresh` rather than `screenshot`: a settle poll that
            // the adapter answers from its own short-lived cache returns the
            // frame it already gave us, and two identical frames are this
            // loop's definition of "settled". That is how a click whose
            // repaint was 200 ms away got reported as "0.0% changed".
            let shot = match crate::budget::within(
                budget,
                "a settle screenshot",
                self.adapter.screenshot_fresh(None),
            )
            .await
            {
                Ok(Ok(shot)) => shot,
                Ok(Err(e)) => {
                    tracing::warn!("post-action screenshot failed: {}", e);
                    return None;
                }
                Err(e) => {
                    tracing::info!("settle stopped: {}", e);
                    break;
                }
            };

            // Which frame "settled" is measured against. Until the action has
            // shown *some* effect, the comparison that matters is against the
            // baseline: the repaint may not have begun, and two frames of the
            // old screen agreeing with each other says nothing about the new
            // one. Once a change is seen, consecutive frames are the right
            // pair — that is what "stopped moving" means.
            let reference = if observed_change {
                previous.as_ref()
            } else {
                before.or(previous.as_ref())
            };
            let change = reference
                .filter(|r| !r.base64.is_empty() && !shot.base64.is_empty())
                .map(|r| pixel_diff(r, &shot).change_percentage);
            let stable = change.is_some_and(|pct| pct < cfg.stable_threshold);
            if change.is_some_and(|pct| pct >= cfg.stable_threshold) {
                observed_change = true;
            }

            settled_shot = Some(shot.clone());
            previous = Some(shot);
            if stable {
                // Settled — but "the screen stopped changing" and "the screen
                // has not started changing" look identical from two captures.
                // Until something has changed, keep looking: a repaint that
                // lands one poll late used to be reported to the model as
                // "0.0% changed", which reads as "the click did nothing".
                if observed_change || started.elapsed() >= floor {
                    break;
                }
            }
        }

        settled_shot
    }

    /// Three-state verification for one step.
    ///
    /// `Unverifiable` is not a pass and not a failure: it is the answer when
    /// no check could run.
    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn verify_step(
        &self,
        action: &DesktopAction,
        result: &ActionResult,
        tree_before: Option<&[UiElement]>,
        screenshot_before: Option<&Screenshot>,
        screenshot_after: Option<&Screenshot>,
        state_after: Option<&ScreenState>,
    ) -> crate::Result<(StepVerification, Option<ScreenDiff>, Option<EffectHint>)> {
        let budget = self.step_budget();
        self.verify_step_with_budget(
            action,
            result,
            tree_before,
            screenshot_before,
            screenshot_after,
            state_after,
            &budget,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn verify_step_with_budget(
        &self,
        action: &DesktopAction,
        result: &ActionResult,
        tree_before: Option<&[UiElement]>,
        screenshot_before: Option<&Screenshot>,
        screenshot_after: Option<&Screenshot>,
        state_after: Option<&ScreenState>,
        budget: &StepBudget,
    ) -> crate::Result<(StepVerification, Option<ScreenDiff>, Option<EffectHint>)> {
        // A dispatch that returned an error result is not verified no matter
        // what the action's kind usually means: callers used to ignore this
        // argument and report a Wait/failed launch as Verified.
        #[cfg(not(feature = "vision"))]
        let _ = budget;
        let dispatch_ok = result.success;
        match action {
            DesktopAction::Screenshot { .. } => Ok((
                if dispatch_ok {
                    StepVerification::Verified
                } else {
                    StepVerification::Failed
                },
                None,
                None,
            )),
            // A wait takes time; a successful call says the sleep returned for
            // whatever duration it was given, not that the requested duration
            // elapsed (a budget-capped wait is shortened before dispatch). It
            // is therefore never a verification of the requested action.
            DesktopAction::Wait { .. } => Ok((
                if dispatch_ok {
                    StepVerification::Unverifiable
                } else {
                    StepVerification::Failed
                },
                None,
                None,
            )),
            // The probe succeeded if the pointer moved, and that is the most
            // the step can claim. Whether the control reacted is written on
            // the *next* frame, which this step does not have — and it cannot
            // be diffed here even if it did, because the capture draws the
            // pointer and the pointer just moved onto the target. "Verified"
            // would say "the control responds" on the strength of the cursor
            // having arrived.
            DesktopAction::Hover { .. } => Ok((StepVerification::Unverifiable, None, None)),
            DesktopAction::PointerMove { .. } => Ok((
                if dispatch_ok {
                    StepVerification::Verified
                } else {
                    StepVerification::Failed
                },
                None,
                None,
            )),
            DesktopAction::LaunchApp { name, wait_for_ready, .. } => {
                if !dispatch_ok {
                    Ok((StepVerification::Failed, None, None))
                } else if *wait_for_ready {
                    self.verifier
                        .verify(
                            &VerificationCriteria::ProcessRunning { name: name.clone() },
                            result,
                            None,
                        )
                        .await
                        .map(|v| (StepVerification::from_checked(v), None, None))
                } else {
                    Ok((StepVerification::Unverifiable, None, None))
                }
            }
            DesktopAction::ActivateWindow { title_pattern } => {
                if !dispatch_ok {
                    Ok((StepVerification::Failed, None, None))
                } else {
                    self.verifier
                        .verify(
                            &VerificationCriteria::WindowTitleContains {
                                pattern: title_pattern.clone(),
                            },
                            result,
                            None,
                        )
                        .await
                        .map(|v| (StepVerification::from_checked(v), None, None))
                }
            }
            // Typing has a precise expected effect — the field's value — and
            // pixel diffing cannot see the difference between all of the text
            // and half of it. Use the tree when it carries values; fall back
            // to pixels when it does not.
            DesktopAction::Type { text, .. } => {
                let tree_answered = match (tree_before, state_after) {
                    (Some(before), Some(state)) => typed_value_hint(before, &state.ui_tree, text),
                    _ => None,
                };
                if let Some(hint) = tree_answered {
                    return Ok((hint.verification, None, Some(hint)));
                }
                // The tree had no value to compare. Read the field off the
                // frame instead, if the caller allows it — the answer is still
                // only "did the text land", never the text.
                #[cfg(feature = "vision")]
                if let Some(state) = state_after {
                    // `screenshot_before` is what the tree-less branch crops
                    // from: with no tree there is no box, and the change
                    // between the two frames is the only thing that names one.
                    if let Some(hint) = self
                        .read_back_typed_with_budget(
                            text,
                            action,
                            tree_before,
                            screenshot_before,
                            state,
                            budget,
                        )
                        .await
                    {
                        return Ok((hint.verification, None, Some(hint)));
                    }
                }
                self.verify_by_diff(
                    action,
                    tree_before,
                    screenshot_before,
                    screenshot_after,
                    state_after,
                )
                .await
                .map(|(verification, diff)| (verification, diff, None))
            }
            _ if is_screen_mutating_action(action) => self
                .verify_by_diff(
                    action,
                    tree_before,
                    screenshot_before,
                    screenshot_after,
                    state_after,
                )
                .await
                .map(|(verification, diff)| (verification, diff, None)),
            _ => Ok((StepVerification::Unverifiable, None, None)),
        }
    }

    /// Compare pre/post screen state.
    ///
    /// `geometry_counts` is true only for the actions whose whole point is a
    /// bounds change. For everything else a `moved:`-only diff is the desktop
    /// reflowing, not the action landing — and reporting it as verified is
    /// how a click that did nothing kept telling the model it had worked.
    ///
    /// When the action aimed at a place and the diff can say where its pixels
    /// changed, the aim is recorded on the diff and a change that happened
    /// only elsewhere is not counted as verification: the screen moved, but
    /// nothing here says because of this action. Without that test a clock
    /// repainting in the corner counted as proof the click landed.
    pub(super) async fn verify_by_diff(
        &self,
        action: &DesktopAction,
        tree_before: Option<&[UiElement]>,
        screenshot_before: Option<&Screenshot>,
        screenshot_after: Option<&Screenshot>,
        state_after: Option<&ScreenState>,
    ) -> crate::Result<(StepVerification, Option<ScreenDiff>)> {
        let (Some(shot_before), Some(shot_after)) = (screenshot_before, screenshot_after) else {
            return Ok((StepVerification::Unverifiable, None));
        };
        if shot_before.base64.is_empty() || shot_after.base64.is_empty() {
            return Ok((StepVerification::Unverifiable, None));
        }

        let tree_after = match state_after {
            Some(state) => state.ui_tree.clone(),
            None => self.adapter.read_ui_tree(None).await.unwrap_or_default(),
        };
        let before =
            ScreenState::from_parts(tree_before.unwrap_or(&[]).to_vec(), shot_before.clone());
        let after = ScreenState::from_parts(tree_after, shot_after.clone());
        let mut diff = before.diff(&after);
        if let Some(aim) = self.aim_in_image(action, shot_after).await {
            diff = diff.with_aim(aim);
        }
        let changed = diff.evidences_action(action_changes_geometry(action));
        let landed_elsewhere = diff.changed_elsewhere();
        if landed_elsewhere {
            tracing::info!(
                "verification: the screen changed, but not where the action aimed ({})",
                diff.summary()
            );
        } else if !changed {
            tracing::info!(
                "verification: no change attributable to the action ({})",
                diff.summary()
            );
        }
        // A change away from the target is not a failure — it is the absence
        // of evidence either way. A link in a long page navigates without the
        // link's own pixels changing, so "nothing moved where I clicked" is
        // routinely true of a click that worked. What it does mean is that
        // this diff cannot stand as proof *this* action landed, which is
        // exactly `Unverifiable`: no counter moves, nothing rolls back, and
        // the model is told the screen moved somewhere else.
        let verdict = if landed_elsewhere {
            StepVerification::Unverifiable
        } else if changed {
            StepVerification::Verified
        } else if diff.pixel.decode_failed {
            // Neither frame could be decoded, so "no change" was never
            // observed — the check did not run.
            StepVerification::Unverifiable
        } else {
            StepVerification::Failed
        };
        Ok((verdict, Some(diff)))
    }

    /// The box an action was aimed at, in the pixels of the compared capture.
    ///
    /// `None` whenever the answer would be a guess: an action with no target
    /// (a key press, a launch), a target that no longer resolves, an element
    /// whose geometry was not published, or a capture whose pixel-to-point
    /// mapping the session never learned. Each of those is "not established",
    /// and the diff falls back to the traffic-light answer rather than
    /// claiming the change happened somewhere it did not.
    ///
    /// A bare coordinate aims at the pointer, and what a click causes is
    /// usually drawn at or beside it — a context menu opens just below the
    /// cursor — so the box is padded by a couple of diff blocks. An element's
    /// box is padded too: a button's own pixels often do not change when it
    /// opens a menu *next to* it, and the box is a claim about where the
    /// action could plausibly show, not a pixel mask.
    ///
    /// A drag aims at the **span between its ends**. A slider's thumb lands
    /// somewhere between where it was grabbed and where it was released, and a
    /// drag that moved a row of a list repaints that row; both are inside the
    /// rectangle the two endpoints span. That is the difference between "the
    /// screen changed somewhere" and "the drag did what it was aimed at doing",
    /// which is the question the verdict is trying to answer.
    pub(super) async fn aim_in_image(
        &self,
        action: &DesktopAction,
        screenshot: &Screenshot,
    ) -> Option<Rect> {
        // A scroll's content moves under the pointer — the whole pane, not one
        // box — so there is nothing to attribute a change to.
        let endpoints: Vec<&ClickTarget> = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Type { target: Some(target), .. } => vec![target],
            DesktopAction::Drag { from, to, .. } => vec![from, to],
            _ => return None,
        };
        // The changed regions are in image pixels, so the aim must be too.
        // Without the mapping, absolution is impossible: on a Retina display
        // screen points are half the pixel count.
        let space = self.coordinate_space().await?;
        if space.image_width != screenshot.width || space.image_height != screenshot.height {
            return None;
        }
        let mut span: Option<Rect> = None;
        for target in endpoints {
            let Some(rect) = self.aim_box_for(target).await else {
                // One end is a guess, so the span is a guess. Saying nothing is
                // the honest answer; half a span would exclude the end that
                // did resolve.
                return None;
            };
            span = Some(match span {
                None => rect,
                Some(acc) => {
                    let x0 = acc.x.min(rect.x);
                    let y0 = acc.y.min(rect.y);
                    let x1 = acc
                        .x
                        .saturating_add(acc.width as i32)
                        .max(rect.x.saturating_add(rect.width as i32));
                    let y1 = acc
                        .y
                        .saturating_add(acc.height as i32)
                        .max(rect.y.saturating_add(rect.height as i32));
                    Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
                }
            });
        }
        Some(space.screen_rect_to_image(&span?))
    }

    /// Where one end of an action lands, padded to what its effect could touch.
    ///
    /// Split out of [`aim_in_image`](Self::aim_in_image) because a drag has two
    /// ends and they are resolved the same way; a closure that both awaited
    /// and borrowed the adapter's target resolution would not compile, and
    /// writing the resolution twice is how the two ends drift apart.
    pub(super) async fn aim_box_for(&self, target: &ClickTarget) -> Option<Rect> {
        /// Half-width, in screen points, of the box a bare coordinate aims at.
        const POINT_AIM_PADDING: i32 = 32;
        /// How far outside an element's published box its effect may show.
        const ELEMENT_AIM_PADDING: i32 = 48;
        let padded = |rect: Rect, padding: i32| {
            Rect::new(
                rect.x.saturating_sub(padding),
                rect.y.saturating_sub(padding),
                rect.width
                    .saturating_add((padding * 2) as u32)
                    .max(rect.width),
                rect.height
                    .saturating_add((padding * 2) as u32)
                    .max(rect.height),
            )
        };
        let point_box =
            |point: crate::Point| padded(Rect::new(point.x, point.y, 0, 0), POINT_AIM_PADDING);
        match target {
            ClickTarget::Coordinate(point) => Some(point_box(*point)),
            other => {
                let resolved = self.adapter.resolve_target(other).await.ok()?;
                let bounds = resolved
                    .element
                    .as_ref()
                    .and_then(|element| element.bounds)
                    .filter(|bounds| bounds.width > 0 && bounds.height > 0);
                match (bounds, resolved.point) {
                    (Some(bounds), _) => Some(padded(bounds, ELEMENT_AIM_PADDING)),
                    (None, Some(point)) => Some(point_box(point)),
                    (None, None) => None,
                }
            }
        }
    }
}
