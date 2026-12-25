//! Which rungs an action walks, and how one rung is dispatched.

use super::*;

impl ComputerSession {
    /// Which rungs to try, in order, for this action.
    ///
    /// A click on an addressable element walks `ax_action → pixel → keyboard`.
    /// Typing into a named field walks `set_value → focus, type → type`: the
    /// accessibility value is exact and needs no focus, clicking the field is
    /// what a person does, and typing into whatever holds focus is all that
    /// remains when the field cannot be addressed. When the target is web
    /// content and a page is attached, `page` is the last resort: the same
    /// element, found in the document instead of on the screen.
    ///
    /// A coordinate has only one rung that can carry it — the point is the
    /// whole instruction, and no accessibility path reaches a point. It gets
    /// the pixel rung and nothing else; adding a keyboard rung for a click
    /// would press a key at whatever holds focus, which is not the click the
    /// model asked for. Retrying a coordinate is the model's decision on the
    /// next step, made with a fresh look at the screen, and that is the right
    /// place for it: the session cannot know a better point.
    pub(super) async fn ladder_for(&self, action: &DesktopAction) -> Vec<Rung> {
        // A hover is a pointer position and nothing else. The accessibility
        // rung presses an element, the keyboard rung focuses and activates
        // it — both would turn "does this react to the pointer" into "click
        // it", which is the one thing a probe must not do.
        if matches!(action, DesktopAction::Hover { .. } | DesktopAction::PointerMove { .. }) {
            return vec![Rung::Pixel];
        }
        if let DesktopAction::Semantic { target, .. } = action {
            if matches!(target, ClickTarget::Coordinate(_)) {
                return Vec::new();
            }
            // Explicit semantic actions have no pixel/keyboard fallback: a
            // caller that asked for Toggle/Expand must not get a nearby click.
            return vec![Rung::AxAction];
        }
        let target = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Drag { from: target, .. } => target,
            _ => return vec![Rung::Pixel],
        };

        if matches!(target, ClickTarget::Coordinate(_)) {
            return vec![Rung::Pixel];
        }

        let resolved = self.adapter.resolve_target(target).await.ok();
        let mut ladder = Vec::new();
        // The accessibility rung is offered only when the element says it
        // supports the action, or when the platform did not publish an action
        // list (then the old behaviour stands: try it, and let the rung's own
        // result decide). An element that declared its actions and did not
        // include this one is not worth an external round trip.
        if resolved
            .as_ref()
            .and_then(|r| r.element.as_ref())
            .map(|e| {
                !e.supports_ax_action(&ax_action_for(target, action))
                    .is_false()
            })
            .unwrap_or(false)
        {
            ladder.push(Rung::AxAction);
        }
        ladder.push(Rung::Pixel);
        // A double click has no keyboard equivalent; a click and a type do.
        if matches!(action, DesktopAction::Click { .. } | DesktopAction::Type { .. }) {
            ladder.push(Rung::Keyboard);

            // The page rung is only for pages, and only for a target the page
            // can be asked about by name. A double click stays out: one DOM
            // click is not a double click.
            if self.page.is_some() && page_target(target, resolved.as_ref()).is_addressable() {
                ladder.push(Rung::Page);
            }
        }
        ladder
    }

    /// Why the pixel rung should not be dispatched, when the platform's own
    /// hit test says something else is at the point.
    ///
    /// Only a named occluder refuses. Every other answer — the platform has
    /// no hit test, the point is outside every window, the target itself
    /// receives the event — lets the action through: "nobody could check" is
    /// not evidence that the way is blocked.
    pub(super) async fn occluded_target(&self, action: &DesktopAction) -> Option<OcclusionRefusal> {
        let target = match action {
            DesktopAction::Click { target, .. } | DesktopAction::DoubleClick { target, .. } => {
                target
            }
            DesktopAction::Type { target: Some(target), .. } => target,
            _ => return None,
        };
        // A bare coordinate has no intended element to compare against: the
        // caller named a point and meant that point, so there is nothing the
        // hit test could contradict.
        let resolved = match target {
            ClickTarget::Coordinate(_) => return None,
            other => self.adapter.resolve_target(other).await.ok(),
        };
        let resolved = resolved?;
        let Ok(point) = resolved.coordinates() else {
            return None;
        };
        let hit = self.adapter.hit_test(point, Some(&resolved)).await;
        let occluder = hit.occluder()?.clone();
        let recovery = format!(
            "{} is in the way at ({}, {}); dismiss or move it, re-read the UI tree and target \
             the element again — the click was not sent",
            occluder.summary(),
            point.x,
            point.y
        );
        let mut evidence = crate::ActionEvidence::new(Rung::Pixel, ActionEffect::Refused)
            .with_delivery(crate::DeliveryDisposition::NotDelivered)
            .with_recovery(recovery.clone())
            .with_occluder(occluder.clone());
        evidence.escalation = None;
        Some(OcclusionRefusal {
            result: ActionResult::error(format!("refused: {recovery}")),
            evidence,
        })
    }

    /// Park the pointer after a hover, before the next real step.
    ///
    /// A `hover` is a measurement, and the pointer *stays* on the control —
    /// that is what a person does while looking. The cost is that whatever the
    /// probe opened stays open: a tooltip, a highlighted row, a fly-out menu,
    /// all drawn into every capture taken until something moves the pointer.
    /// The frame the next decision is made from is one of those captures, so a
    /// model that hovers and then asks "what is on screen" is answered partly
    /// by its own probe.
    ///
    /// The prompt used to carry this as a rule ("after a hover, move the
    /// pointer away"). A rule is something the model can forget, and a model
    /// that forgets has no way to notice: the tooltip it opened looks like a
    /// normal part of the screen. Since the session is the thing that knows
    /// the pointer is still on the probe, it is also the thing that should
    /// clean up — so the prompt sentence was replaced with a note that the
    /// clean-up already happens.
    ///
    /// Nothing happens when this step is itself a pointer gesture — a
    /// `pointer_move` *is* the move-away, and a second `hover` re-aims the
    /// pointer anyway, so parking before either would be a wasted round trip
    /// and, for the re-aimed hover, a frame captured mid-gesture. Everything
    /// else (a click, typing, a key press, a wait) is preceded by the park.
    ///
    /// Best-effort by design: an adapter that cannot move the pointer, a
    /// display it could not describe, or a budget already spent all leave the
    /// step to run as before. A probe whose tooltip is still open is a worse
    /// frame; a step that refuses to run because the clean-up failed is a
    /// broken run. The failure is logged, not returned.
    pub(super) async fn park_after_hover(
        &self,
        action: &DesktopAction,
        budget: &StepBudget,
    ) -> Option<crate::Point> {
        if matches!(action, DesktopAction::Hover { .. } | DesktopAction::PointerMove { .. }) {
            return None;
        }
        let rest = self.state.lock().await.pointer_on_probe?;
        if budget.is_exhausted() {
            tracing::warn!("not parking the pointer after a hover: the step has no time left");
            return None;
        }
        // Cleared before the move is attempted, not after it succeeds: a park
        // that fails must not be retried before every later step, and the
        // pointer has not become any less dirty for the failure.
        self.state.lock().await.pointer_on_probe = None;
        let point = match crate::budget::within(
            budget,
            "computing the park point after a hover",
            self.park_point(rest),
        )
        .await
        {
            Ok(Some(point)) => point,
            Ok(None) => {
                tracing::warn!(
                    "not parking the pointer after a hover: no display geometry to aim at"
                );
                return None;
            }
            Err(e) => {
                tracing::warn!("not parking the pointer after a hover: {e}");
                return None;
            }
        };
        // The per-app boundary still applies: a park is a move event like any
        // other, and it lands in whatever app is drawn at that point. A corner
        // of the screen is usually the desktop, but "usually" is not the check.
        match crate::budget::within(
            budget,
            "checking which app receives the park",
            self.park_border_refusal(point),
        )
        .await
        {
            Ok(Some(reason)) => {
                tracing::info!("not parking the pointer after a hover: {reason}");
                return None;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("not parking the pointer after a hover: {e}");
                return None;
            }
        }
        let park = DesktopAction::PointerMove { to: point };
        match crate::budget::within(budget, "the pointer park after a hover", async {
            self.dispatch(&park, Rung::Pixel, budget).await
        })
        .await
        {
            Ok(Ok(result)) if result.success => {
                tracing::debug!("pointer parked at ({}, {}) after a hover", point.x, point.y);
                // The dismiss is a screen change of its own, and it lands
                // *after* this step's baseline would have been taken: a
                // tooltip that fades out while the action's own baseline
                // screenshot is being captured shows up in the diff as
                // "changed, but not where the action aimed", which reads as
                // `Unverifiable` rather than `Failed`. A short pause lets the
                // dismiss finish so the baseline describes the screen the
                // action is about to change.
                //
                // Deliberately not a full `settle_and_capture`: that pays for
                // a capture and a poll loop to answer "has the screen
                // stopped", and the answer here is known — it is the
                // dismissal of a tooltip, which has a bounded animation. The
                // budget still caps it.
                tokio::time::sleep(budget.cap(Duration::from_millis(PARK_SETTLE_MS))).await;
                Some(point)
            }
            Ok(Ok(result)) => {
                tracing::warn!("pointer park after a hover failed: {}", result.message);
                None
            }
            Ok(Err(e)) | Err(e) => {
                tracing::warn!("pointer park after a hover failed: {e}");
                None
            }
        }
    }

    /// A point the pointer can rest at without being on `rest`.
    ///
    /// The adapter cannot report where the pointer is, so there is no "somewhere
    /// else" to compute — the target has to be chosen from what *is* known: the
    /// display layout. The bottom-left corner of the union, inset by a margin,
    /// is far from any control a hover picked, and the margin keeps it inside
    /// the display so the move is a real position rather than a clamp.
    ///
    /// When the control's bounds are known, a corner *inside* them is rejected
    /// and the opposite corner tried. That is what makes this a move-away
    /// rather than a guess.
    pub(super) async fn park_point(&self, rest: ProbeRest) -> Option<crate::Point> {
        let geometry = match self.adapter.display_geometry().await {
            Ok(geometry) => geometry,
            Err(e) => {
                tracing::debug!("display geometry unavailable for the park: {e}");
                return None;
            }
        };
        let union = geometry.union()?;
        if union.width == 0 || union.height == 0 {
            return None;
        }
        const MARGIN: i32 = 4;
        let corners = [
            (union.x + MARGIN, union.y + union.height as i32 - MARGIN),
            (union.x + union.width as i32 - MARGIN, union.y + MARGIN),
            (union.x + MARGIN, union.y + MARGIN),
            (union.x + union.width as i32 - MARGIN, union.y + union.height as i32 - MARGIN),
        ];
        let inside = |p: crate::Point| rest.bounds.is_some_and(|bounds| bounds.contains(p.x, p.y));
        let point = corners
            .into_iter()
            .map(|(x, y)| crate::Point::new(x, y))
            .find(|p| !inside(*p))?;
        Some(point)
    }

    /// Whether the per-app boundary forbids a park at `point`.
    ///
    /// Mirrors the pre-dispatch rule for a bare pointer move: the app drawn at
    /// the point receives the event. Only a positive mismatch refuses — a
    /// platform that cannot answer is not evidence of a violation, and a park
    /// is the one gesture whose whole purpose is to be harmless.
    pub(super) async fn park_border_refusal(&self, point: crate::Point) -> Option<String> {
        if self.config.allow_apps.is_empty() {
            return None;
        }
        let Some(receiving) = self.adapter.application_at(point).await else {
            return Some(format!(
                "the app at ({}, {}) could not be established while [computer] allow_apps is set \
                 ({}); the pointer was not parked",
                point.x,
                point.y,
                self.config.allow_apps.entries().join(", ")
            ));
        };
        if self.config.allow_apps.allows(&receiving) {
            return None;
        }
        Some(format!(
            "the pointer would park in {receiving:?}, which is not on the [computer] allow_apps \
             list"
        ))
    }

    /// Why this action should not be attempted, when the target said so.
    ///
    /// Only a positive "disabled" answer blocks the action. `Tri::Absent` and
    /// `Tri::Unknown` both let it through: the first means the platform does
    /// not publish the state, the second that the read failed, and neither is
    /// evidence that the control is unusable.
    pub(super) async fn disabled_target(&self, action: &DesktopAction) -> Option<String> {
        let target = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Semantic { target, .. } => target,
            _ => return None,
        };
        if matches!(target, ClickTarget::Coordinate(_)) {
            return None;
        }
        let resolved = self.adapter.resolve_target(target).await.ok()?;
        let element = resolved.element.as_ref()?;
        if !element.enabled.is_false() {
            return None;
        }
        let what = match element.label.as_deref().filter(|l| !l.is_empty()) {
            Some(label) => format!("{} {:?}", element.role, label),
            None => element.role.clone(),
        };
        Some(format!("{what} is disabled"))
    }

    /// Perform the action at one rung, under the session's approval.
    ///
    /// The desktop adapter drives the screen through the tool registry, and
    /// those inner tools now require approval. The session is built by a
    /// caller that already has it (the `computer` tool after its own gate, a
    /// run after `computer.run`'s), so the approval is carried down here rather
    /// than asked for again — and, on the inner call, asked for in a context
    /// with no queue to put the question on, which is why an un-inherited gate
    /// refused every step.
    ///
    /// Scoped to the task, not stored on the shared adapter: this adapter
    /// serves every conversation, and a grant parked on it would be read by
    /// whichever step ran next. Scoped around the *whole* dispatch rather than
    /// only the foreground path, because the background path
    /// (`perform_background`) reaches `applescript` just the same.
    pub(super) async fn dispatch(
        &self,
        action: &DesktopAction,
        rung: Rung,
        budget: &StepBudget,
    ) -> crate::Result<ActionResult> {
        let grant = crate::approval::DesktopGrant::new(
            self.config.approved_by.as_str(),
            self.config.conversation_id.as_str(),
        );
        crate::approval::with_desktop_grant(grant, self.dispatch_granted(action, rung, budget))
            .await
    }

    pub(super) async fn dispatch_granted(
        &self,
        action: &DesktopAction,
        rung: Rung,
        budget: &StepBudget,
    ) -> crate::Result<ActionResult> {
        // A `wait` is the one action whose whole content is time. Asking for
        // more than the step has left would turn a requested wait into a
        // timeout from above; sleeping what fits and saying so is the honest
        // answer.
        let action = match action {
            DesktopAction::Wait { milliseconds } if budget.total().is_some() => {
                let left = budget.remaining().unwrap_or_default().as_millis() as u64;
                DesktopAction::Wait {
                    milliseconds: (*milliseconds).min(left),
                }
            }
            other => other.clone(),
        };
        let action = &action;
        // The pointer and keyboard rungs are the two that can take the screen
        // away from whoever is using it. In background mode they go through
        // the adapter's background path, which refuses when the platform has
        // no way to reach the app without the foreground.
        if self.config.delivery == DeliveryMode::Background
            && matches!(rung, Rung::Pixel | Rung::Keyboard)
        {
            let target = self.resolved_target(action).await;
            return crate::budget::within(budget, "the background dispatch", async {
                self.adapter
                    .perform_background(action, target.as_ref())
                    .await
            })
            .await?;
        }

        // The dispatch itself is the part that can hang (an AppleScript
        // telling System Events to do something that never answers). Give it
        // the budget, not a magic number.
        crate::budget::within(budget, "the action dispatch", self.dispatch_inner(action, rung))
            .await
            .unwrap_or_else(|_| Err(ComputerError::BudgetExhausted("dispatch".to_string())))
    }

    /// Type through the adapter, preserving replace/interval options when
    /// present. The plain path keeps the convenience method so adapters with
    /// no option handling still answer the common case.
    async fn type_with_options(
        &self,
        text: &str,
        replace: bool,
        interval_ms: Option<u64>,
    ) -> crate::Result<ActionResult> {
        if replace || interval_ms.is_some() {
            return self
                .adapter
                .execute(DesktopAction::Type {
                    text: text.to_string(),
                    target: None,
                    replace,
                    interval_ms,
                })
                .await;
        }
        self.adapter.type_text(text).await
    }

    pub(super) async fn dispatch_inner(
        &self,
        action: &DesktopAction,
        rung: Rung,
    ) -> crate::Result<ActionResult> {
        match (rung, action) {
            (Rung::AxAction, DesktopAction::Semantic { target, action }) => {
                let resolved = self.adapter.resolve_target(target).await?;
                self.adapter
                    .perform_ax_action(&resolved, action.clone())
                    .await
            }
            (Rung::AxAction, DesktopAction::Click { target, .. })
            | (Rung::AxAction, DesktopAction::DoubleClick { target, .. }) => {
                let resolved = self.adapter.resolve_target(target).await?;
                self.adapter
                    .perform_ax_action(&resolved, crate::AxAction::Press)
                    .await
            }
            // Setting the value needs neither focus nor keystrokes, and it
            // cannot land in the wrong field.
            (Rung::AxAction, DesktopAction::Type { text, target: Some(target), .. }) => {
                let resolved = self.adapter.resolve_target(target).await?;
                self.adapter
                    .perform_ax_action(&resolved, crate::AxAction::SetValue { value: text.clone() })
                    .await
            }
            // Click into the field, then type. The click is what makes the
            // keystrokes land in this field and nowhere else; if it fails, the
            // keyboard rung is not a safe answer, so stop the ladder here.
            (
                Rung::Pixel,
                DesktopAction::Type {
                    text,
                    target: Some(target),
                    replace,
                    interval_ms,
                },
            ) => {
                let resolved = self.adapter.resolve_target(target).await?;
                let point = resolved.coordinates()?;
                let focus = self
                    .adapter
                    .click_at(crate::Point::new(point.x, point.y), crate::MouseButton::Left)
                    .await?;
                if !focus.success {
                    return Err(ComputerError::ToolFailed(format!(
                        "could not focus the field before typing: {}",
                        focus.message
                    )));
                }
                self.type_with_options(text, *replace, *interval_ms).await
            }
            (Rung::Keyboard, DesktopAction::Type { text, replace, interval_ms, .. }) => {
                self.type_with_options(text, *replace, *interval_ms).await
            }
            // The keyboard rung operates on whatever already has focus — the
            // pixel rung in front of it is what put focus there. Which key
            // activates a control depends on what the control is: a focused
            // check box answers to Space, and Return on a focused text field
            // submits the form instead.
            (Rung::Keyboard, DesktopAction::Click { target, .. }) => {
                let key = self.activation_key(target).await;
                self.adapter
                    .execute(DesktopAction::KeyPress { keys: vec![key.to_string()] })
                    .await
            }
            // The page rung asks the document. It is only reached after the
            // three screen-level rungs left the page unchanged.
            (Rung::Page, DesktopAction::Click { .. } | DesktopAction::Type { .. }) => {
                let Some(binding) = self.page.as_ref() else {
                    return Err(ComputerError::UnsupportedPlatform(
                        "no browser page is attached to this session".to_string(),
                    ));
                };
                let target = self.page_target_for(action).await;
                let page_action = match action {
                    DesktopAction::Type { text, .. } => PageAction::Type(text.clone()),
                    _ => PageAction::Click,
                };
                binding
                    .actor
                    .act(&binding.owner, &target, page_action)
                    .await
            }
            _ => self.adapter.execute(action.clone()).await,
        }
    }

    /// The element an action names, resolved, for a rung that needs to know
    /// what it is aiming at.
    pub(super) async fn resolved_target(&self, action: &DesktopAction) -> Option<ActionTarget> {
        let target = match action {
            DesktopAction::Click { target, .. } | DesktopAction::DoubleClick { target, .. } => {
                target
            }
            DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Semantic { target, .. } => target,
            _ => return None,
        };
        self.adapter.resolve_target(target).await.ok()
    }

    /// The concrete element an action names, for the preflight request.
    ///
    /// Unlike [`resolved_target`](Self::resolved_target), this also resolves
    /// hover, scroll and drag targets: preflight needs their element identity
    /// and protected flag too.
    pub(super) async fn preflight_target(&self, action: &DesktopAction) -> Option<ActionTarget> {
        let targets = click_targets(action);
        for target in targets {
            if matches!(target, ClickTarget::Coordinate(_)) {
                continue;
            }
            if let Ok(resolved) = self.adapter.resolve_target(target).await {
                return Some(resolved);
            }
        }
        None
    }

    /// A protected control the action would mutate, if it names one.
    ///
    /// Provider-marked protected controls are refused at the session layer
    /// regardless of the heuristic sensitive-UI opt-in: the opt-in covers
    /// detector guesses, not a platform declaration.
    pub(super) async fn protected_target(
        &self,
        action: &DesktopAction,
    ) -> Option<crate::ResolvedElement> {
        for target in click_targets(action) {
            if matches!(target, ClickTarget::Coordinate(_)) {
                continue;
            }
            if let Ok(resolved) = self.adapter.resolve_target(target).await {
                if let Some(element) = resolved.element {
                    if element.protected {
                        return Some(element);
                    }
                }
            }
        }
        None
    }

    /// The page's name for an action's element, resolved through the same
    /// tree the other rungs use.
    pub(super) async fn page_target_for(&self, action: &DesktopAction) -> PageTarget {
        let target = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::Type { target: Some(target), .. } => target,
            _ => return PageTarget::new("", None),
        };
        let resolved = if matches!(target, ClickTarget::Coordinate(_)) {
            None
        } else {
            self.adapter.resolve_target(target).await.ok()
        };
        page_target(target, resolved.as_ref())
    }

    /// The key that activates the element a click aims at, once it has focus.
    pub(super) async fn activation_key(&self, target: &ClickTarget) -> &'static str {
        self.adapter
            .resolve_target(target)
            .await
            .ok()
            .and_then(|resolved| resolved.element)
            .map(|element| activation_key(&element.role))
            .unwrap_or("enter")
    }

    /// Whether the element this action aims at is one the detector flagged.
    pub(super) async fn target_is_sensitive(
        &self,
        action: &DesktopAction,
        findings: &[SensitiveUiFinding],
        tree: Option<&[UiElement]>,
    ) -> bool {
        if findings.is_empty() {
            return false;
        }
        // Typing with no named target goes to the focused field. Match the
        // findings against that field, not against every sensitive control
        // somewhere on the screen — a password form elsewhere on the page must
        // not block typing into an unrelated search box.
        if let DesktopAction::Type { target: None, .. } = action {
            let Some(tree) = tree else {
                // No tree to identify the focused field: conservative answer,
                // but ignore a payment-page-level finding that names no field.
                return findings
                    .iter()
                    .any(|f| f.category != crate::sensitive_ui::SensitiveUiType::PaymentPage);
            };
            fn focused(nodes: &[UiElement]) -> Option<&UiElement> {
                for node in nodes {
                    if node.focused == crate::Tri::Known(true)
                        && crate::session::helpers::is_editable(&node.role)
                    {
                        return Some(node);
                    }
                    if let Some(found) = focused(&node.children) {
                        return Some(found);
                    }
                }
                None
            }
            let Some(field) = focused(tree) else {
                return false;
            };
            return findings.iter().any(|f| {
                (!f.element_id.is_empty() && f.element_id == field.id)
                    || field
                        .label
                        .as_deref()
                        .filter(|l| !l.is_empty())
                        .is_some_and(|label| f.description.contains(label))
            });
        }
        let target = match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Type { target: Some(target), .. }
            | DesktopAction::Semantic { target, .. } => target,
            _ => return false,
        };
        let Ok(resolved) = self.adapter.resolve_target(target).await else {
            return false;
        };
        let Some(element) = resolved.element.as_ref() else {
            return false;
        };
        findings.iter().any(|f| {
            (!f.element_id.is_empty() && f.element_id == element.id)
                || element
                    .label
                    .as_ref()
                    .map(|label| !label.is_empty() && f.description.contains(label.as_str()))
                    .unwrap_or(false)
        })
    }
}
