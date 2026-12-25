//! The per-app boundary: which app an action names, and whether it may act.

use super::*;
use crate::types::Point;

/// A per-app boundary refusal with its stable machine-readable code.
#[derive(Debug, Clone)]
pub(super) struct ScopeRefusal {
    pub code: &'static str,
    pub reason: String,
}

impl ScopeRefusal {
    fn new(code: &'static str, reason: impl Into<String>) -> Self {
        Self { code, reason: reason.into() }
    }

    /// Classify a reason produced by the identity-aware allowlist checks.
    fn from_identity_reason(reason: String) -> Self {
        let code =
            if reason.contains("could not be established") || reason.contains("could not say") {
                crate::app_scope::ALLOWLIST_UNRESOLVED
            } else {
                crate::app_scope::ALLOWLIST_DENIED
            };
        Self::new(code, reason)
    }
}

impl ComputerSession {
    /// Why the per-app boundary refuses this action, when it does.
    ///
    /// Two questions, asked in one place because they must not be able to
    /// disagree. First: does the app the action *names* pass the list — the
    /// app it says outright, or the app the tree snapshot says its element
    /// came from. Second, for an action that names no app at all: which app
    /// would *receive* it, and is that one on the list?
    ///
    /// The second question is what turns "a coordinate click names nothing,
    /// so it is always refused" into a check: a session that may act on
    /// Safari can click a point while Safari is in front, because the platform
    /// can say that Safari is what would get the event — and a session that
    /// may not act on Finder still has its click refused when Finder is. When
    /// the platform cannot say, the answer stays no: "nobody could check" has
    /// never been clearance at this layer.
    ///
    /// An action that *names* an allowed app is judged on that name here. Its
    /// delivered receiver is checked later, per rung, by
    /// [`rung_border_refusal`](Self::rung_border_refusal) — the accessibility
    /// rung acts on the element itself and may succeed whatever is in front,
    /// so a receiver mismatch must not pre-empt it.
    ///
    /// Actions that are not input at all (a screenshot, a tree read, a system
    /// query) are not aimed at an app and are not what an allowlist exists to
    /// stop, so they pass. Reading a window's content is not acting on it.
    pub(super) async fn app_scope_refusal(&self, action: &DesktopAction) -> Option<ScopeRefusal> {
        if self.config.allow_apps.is_empty() || !aims_at_an_app(action) {
            return None;
        }
        // A drag has two endpoints, and the drop lands at the second: a drag
        // that starts inside the list and ends outside it moves data across
        // the boundary, so both have to be refused together.
        for claim in self.claimed_apps(action).await {
            match claim {
                Claim::App(app) => {
                    if let Some((code, reason)) =
                        self.config.allow_apps.refusal_detailed(Some(&app))
                    {
                        return Some(ScopeRefusal::new(code, reason));
                    }
                }
                // The action names an element (or a process) but the app
                // behind it could not be established. That is the older
                // situation and keeps the older verdict: an action nobody can
                // place inside the list is not assumed to be inside it.
                Claim::Unresolved => {
                    return Some(ScopeRefusal::new(
                        crate::app_scope::ALLOWLIST_UNRESOLVED,
                        format_unresolved_app(self.config.allow_apps.entries()),
                    ))
                }
            }
        }
        // Every part that claims an app passed. What is left is the part that
        // claims nothing — and that is answered by asking who would receive
        // the event, not by refusing on the absence of a claim.
        if self.adapter.supports_app_identity() {
            for (app, identity) in self.claimed_target_identities(action).await {
                if let Some(reason) = self
                    .config
                    .allow_apps
                    .refusal_for_identity(app.as_deref(), identity.as_ref())
                {
                    return Some(ScopeRefusal::from_identity_reason(reason));
                }
            }
            // Identity may also exist for actions with no resolved target
            // (window/process operations) where the app name came from a claim.
            if self.claimed_target_identities(action).await.is_empty() {
                for claim in self.claimed_apps(action).await {
                    if let Claim::App(app) = claim {
                        let identity = self.adapter.active_app_identity();
                        if let Some(reason) = self
                            .config
                            .allow_apps
                            .refusal_for_identity(Some(&app), identity.as_ref())
                        {
                            return Some(ScopeRefusal::from_identity_reason(reason));
                        }
                    }
                }
            }
        }
        self.unattributed_receivers(action).await
    }

    /// Resolved app and platform identity for every named screen target in
    /// `action`. Coordinate targets belong to `unattributed_receivers`.
    pub(super) async fn claimed_target_identities(
        &self,
        action: &DesktopAction,
    ) -> Vec<(Option<String>, Option<crate::app_scope::AppTargetIdentity>)> {
        let targets: Vec<&ClickTarget> = match action {
            DesktopAction::Drag { from, to, .. } => vec![from, to],
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Semantic { target, .. } => vec![target],
            DesktopAction::Type { target: Some(target), .. } => vec![target],
            _ => Vec::new(),
        };
        let mut resolved = Vec::new();
        for target in targets {
            if matches!(target, ClickTarget::Coordinate(_)) {
                continue;
            }
            match self.adapter.resolve_target(target).await {
                Ok(action_target) => {
                    let identity = self.adapter.target_identity(Some(&action_target));
                    let app = self
                        .app_of_target(target)
                        .await
                        .or_else(|| identity.as_ref().and_then(|i| i.app.clone()));
                    resolved.push((app, identity));
                }
                Err(_) => resolved.push((None, None)),
            }
        }
        resolved
    }

    async fn unnamed_receiver_identities(
        &self,
        action: &DesktopAction,
    ) -> Vec<Option<crate::app_scope::AppTargetIdentity>> {
        let mut receivers = Vec::new();
        let mut push_point = |point: Point| {
            receivers.push(self.adapter.application_identity_at(point));
        };
        match action {
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Semantic { target, .. } => {
                if let ClickTarget::Coordinate(point) = target {
                    push_point(*point);
                }
            }
            DesktopAction::Type { target, .. } => match target {
                None => receivers.push(self.adapter.active_app_identity()),
                Some(ClickTarget::Coordinate(point)) => push_point(*point),
                Some(_) => {}
            },
            DesktopAction::KeyPress { .. } => receivers.push(self.adapter.active_app_identity()),
            DesktopAction::Drag { from, to, .. } => {
                for target in [from, to] {
                    if let ClickTarget::Coordinate(point) = target {
                        push_point(*point);
                    }
                }
            }
            DesktopAction::PointerMove { to } => push_point(*to),
            _ => {}
        }
        receivers
    }

    /// The app each part of `action` claims, where it claims one.
    ///
    /// A part that names nothing (a coordinate, a bare key press) contributes
    /// nothing here — it is [`unattributed_receivers`]'s question. A part that
    /// names something the adapter cannot place contributes
    /// [`Claim::Unresolved`], which is a refusal rather than a question: the
    /// caller said where it meant to act, and nothing corroborated it.
    pub(super) async fn claimed_apps(&self, action: &DesktopAction) -> Vec<Claim> {
        let targets: Vec<&ClickTarget> = match action {
            DesktopAction::Drag { from, to, .. } => vec![from, to],
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Semantic { target, .. } => vec![target],
            DesktopAction::Type { target: Some(target), .. } => vec![target],
            _ => Vec::new(),
        };
        // An element target is a claim about one app, and the adapter's
        // snapshot is what corroborates it. A coordinate in the same position
        // claims nothing, and is left to `unattributed_receivers`.
        if !targets.is_empty() {
            let mut claims = Vec::new();
            for target in targets {
                if matches!(target, ClickTarget::Coordinate(_)) {
                    continue;
                }
                match self.app_of_target(target).await {
                    Some(app) => claims.push(Claim::App(app)),
                    None => claims.push(Claim::Unresolved),
                }
            }
            return claims;
        }
        let mut claims = Vec::new();
        match self.action_app(action).await {
            Some(app) => claims.push(Claim::App(app)),
            // The action names a target but only in terms the platform cannot
            // turn into an app — a process id. Refusing is the older, safer
            // answer, and it is the named side that has to produce it: no
            // receiving app exists to ask about.
            None if names_an_app(action) => claims.push(Claim::Unresolved),
            None => {}
        }
        claims
    }

    /// The receiving app for every part of `action` that names none.
    ///
    /// The pre-dispatch half of the boundary. An action whose parts are all
    /// named has nothing to ask here — its claimed app was already judged, and
    /// its delivery is checked per rung.
    pub(super) async fn unattributed_receivers(
        &self,
        action: &DesktopAction,
    ) -> Option<ScopeRefusal> {
        if self.adapter.supports_app_identity() {
            let identities = self.unnamed_receiver_identities(action).await;
            if !identities.is_empty() {
                for identity in identities {
                    if let Some(reason) = self
                        .config
                        .allow_apps
                        .refusal_for_identity(None, identity.as_ref())
                    {
                        return Some(ScopeRefusal::from_identity_reason(reason));
                    }
                }
                return None;
            }
        }
        let mut receivers: Vec<Option<String>> = Vec::new();
        let mut unnamed_parts = 0usize;
        match action {
            // A click lands at a point, not in "the frontmost app": the window
            // drawn there decides, and that may be a background window of a
            // different app.
            DesktopAction::Click { target, .. }
            | DesktopAction::DoubleClick { target, .. }
            | DesktopAction::Hover { target }
            | DesktopAction::Scroll { target, .. }
            | DesktopAction::Semantic { target, .. } => {
                if let ClickTarget::Coordinate(point) = target {
                    unnamed_parts += 1;
                    receivers.push(self.adapter.application_at(*point).await);
                }
            }
            DesktopAction::Type { target, .. } => match target {
                // Typing blind: the keystrokes go to whatever holds focus.
                None => {
                    unnamed_parts += 1;
                    receivers.push(self.adapter.active_app().await);
                }
                Some(ClickTarget::Coordinate(point)) => {
                    unnamed_parts += 1;
                    receivers.push(self.adapter.application_at(*point).await);
                }
                Some(_) => {}
            },
            // Keys go to whatever holds focus. There is no point to hit test:
            // the keyboard has one receiver, and it is the frontmost app.
            DesktopAction::KeyPress { .. } => {
                unnamed_parts += 1;
                receivers.push(self.adapter.active_app().await);
            }
            DesktopAction::Drag { from, to, .. } => {
                for target in [from, to] {
                    if let ClickTarget::Coordinate(point) = target {
                        unnamed_parts += 1;
                        receivers.push(self.adapter.application_at(*point).await);
                    }
                }
            }
            // A pointer move is a bare point: the app drawn there receives the
            // move event, exactly as it would receive a click.
            DesktopAction::PointerMove { to } => {
                unnamed_parts += 1;
                receivers.push(self.adapter.application_at(*to).await);
            }
            _ => {}
        }
        if unnamed_parts == 0 {
            // The clipboard is the one action with no receiver to ask about
            // that the boundary still gates: it carries data out of the app
            // that wrote it, and where it will be pasted is not knowable at
            // the time it is set.
            if matches!(action, DesktopAction::ClipboardSet { .. }) {
                return self
                    .config
                    .allow_apps
                    .refusal_detailed(None)
                    .map(|(code, reason)| ScopeRefusal::new(code, reason));
            }
            return None;
        }
        receivers.iter().find_map(|app| {
            self.config
                .allow_apps
                .refusal_reaching_detailed(app.as_deref())
                .map(|(code, reason)| ScopeRefusal::new(code, reason))
        })
    }

    /// Why one rung must not deliver this action, for the per-app boundary.
    ///
    /// The pre-dispatch check judges what an action *names*. This judges where
    /// a rung would actually deliver. The two input rungs reach a screen and a
    /// focus, and on this ladder they are the fallbacks that run after another
    /// rung failed — exactly the moment a covering window or a different
    /// frontmost app decides who receives the event. An action that named an
    /// allowed app must not then have its keystrokes typed into someone else's
    /// window, which is the edge the name-level check cannot see.
    ///
    /// The accessibility and page rungs are deliberately not checked: they act
    /// on an element, not on a point or a focus, so the app that holds the
    /// foreground has nothing to do with where they land.
    ///
    /// Only a positive mismatch refuses. A platform that cannot say which app
    /// is at the point or in front gets the benefit of the evidence that
    /// already passed the name check: unlike the unnamed case, something *has*
    /// established where this action is aimed.
    pub(super) async fn rung_border_refusal(
        &self,
        action: &DesktopAction,
        rung: Rung,
    ) -> Option<ScopeRefusal> {
        if self.config.allow_apps.is_empty() {
            return None;
        }
        let identity_aware = self.adapter.supports_app_identity();
        let (receiving, receiving_identity) = match (rung, action) {
            (Rung::Pixel, DesktopAction::Click { target, .. })
            | (Rung::Pixel, DesktopAction::DoubleClick { target, .. })
            | (Rung::Pixel, DesktopAction::Scroll { target, .. })
            // The pixel rung of a typing step is a click into the field, and
            // whatever it focuses is where the keystrokes go next — so the
            // point belongs to this check just as much as a click does.
            | (Rung::Pixel, DesktopAction::Type { target: Some(target), .. }) => {
                // Only for a named target: a coordinate click was already
                // placed by the pre-dispatch check, and asking again a few
                // calls later would only be able to disagree with the answer
                // the action was admitted on.
                if matches!(target, ClickTarget::Coordinate(_)) {
                    return None;
                }
                let resolved = match self.adapter.resolve_target(target).await {
                    Ok(resolved) => resolved,
                    Err(_) => {
                        return Some(ScopeRefusal::new(
                            crate::app_scope::ALLOWLIST_UNRESOLVED,
                            format!(
                                "the {rung:?} fallback could not resolve its target, so the app \
                                 that would receive it cannot be established while [computer] \
                                 allow_apps is set ({}); the action was not sent",
                                self.config.allow_apps.entries().join(", ")
                            ),
                        ))
                    }
                };
                let Some(point) = resolved.point else {
                    return Some(ScopeRefusal::new(
                        crate::app_scope::ALLOWLIST_UNRESOLVED,
                        format!(
                            "the {rung:?} fallback has no target point, so the app that would \
                             receive it cannot be established while [computer] allow_apps is set \
                             ({}); the action was not sent",
                            self.config.allow_apps.entries().join(", ")
                        ),
                    ));
                };
                let receiving = self.adapter.application_at(point).await;
                // Element identity may vanish between preflight and fallback;
                // a point identity still proves which executable draws there.
                let identity = if identity_aware {
                    self.adapter.target_identity(Some(&resolved)).or_else(|| {
                        self.adapter.application_identity_at(point)
                    })
                } else {
                    None
                };
                (receiving, identity)
            }
            (Rung::Keyboard, _) => {
                let identity = if identity_aware {
                    self.adapter.active_app_identity()
                } else {
                    None
                };
                (self.adapter.active_app().await, identity)
            }
            _ => return None,
        };
        if identity_aware {
            if let Some(reason) = self
                .config
                .allow_apps
                .refusal_for_identity(receiving.as_deref(), receiving_identity.as_ref())
            {
                return Some(ScopeRefusal::from_identity_reason(format!(
                    "the {rung:?} fallback would deliver this action outside the [computer] \
                     allow_apps list: {reason}"
                )));
            }
            return None;
        }
        let Some(receiving) = receiving else {
            return Some(ScopeRefusal::new(
                crate::app_scope::ALLOWLIST_UNRESOLVED,
                format!(
                    "the {rung:?} fallback could not establish which app would receive it while \
                     [computer] allow_apps is set ({}), so it cannot be shown to stay inside the \
                     list; the action was not sent",
                    self.config.allow_apps.entries().join(", ")
                ),
            ));
        };
        // Same app as the action named: the fallback is delivering where the
        // action was always aimed.
        if let Some(named) = self.action_app(action).await {
            if named.eq_ignore_ascii_case(&receiving) {
                return None;
            }
        }
        if self.config.allow_apps.allows(&receiving) {
            return None;
        }
        Some(ScopeRefusal::new(
            crate::app_scope::ALLOWLIST_DENIED,
            format!(
                "the {rung:?} fallback would deliver this action to {receiving:?}, which is not \
                 on the [computer] allow_apps list — the action was not sent to that app. Bring \
                 the app the action names to the front (or ask the operator to add {receiving:?}) \
                 and retry"
            ),
        ))
    }

    /// The application an action is aimed at, as well as this session can tell.
    ///
    /// Two sources: the action names one (`launch_app`), or the resolved
    /// target says which app the snapshot came from. A resolved app is
    /// evidence rather than a claim; a name the caller supplied is a claim,
    /// and is used because the alternative is refusing every launch. Window
    /// actions instead ask the adapter which app owns the matched window.
    pub(super) async fn action_app(&self, action: &DesktopAction) -> Option<String> {
        match action {
            DesktopAction::LaunchApp { name, .. } => Some(name.clone()),
            // A window action names its window, not its app. `title_pattern`
            // is a glob over titles, not an application name: treating it as
            // the claimed app let `title_pattern: "Safari"` admit a different
            // app's window whose title merely contains that text. Ask the
            // adapter's native observation for the matched window's owning
            // app; when that cannot be established the claim stays unresolved
            // and the boundary refuses it rather than guessing.
            DesktopAction::ActivateWindow { title_pattern }
            | DesktopAction::CloseWindow { title_pattern }
            | DesktopAction::GetWindowGeometry { title_pattern }
            | DesktopAction::MoveWindow { title_pattern, .. }
            | DesktopAction::ResizeWindow { title_pattern, .. }
            | DesktopAction::MinimizeWindow { title_pattern }
            | DesktopAction::MaximizeWindow { title_pattern } => {
                self.adapter.window_app(title_pattern).await
            }
            // A process action names its target when the caller gave a
            // process name; a pid identifies a process, not an app, so
            // `action_app` returns `None` and the boundary refuses rather
            // than guessing which app owns that pid.
            DesktopAction::KillProcess { name, .. }
            | DesktopAction::RestartProcess { name, .. }
            | DesktopAction::SetProcessPriority { name, .. } => name.clone(),
            // A scroll names its target the way a click does, but it is not
            // one of the actions the ladder aims through `resolved_target`, so
            // ask the adapter directly: a session that may act on Safari must
            // not have scrolling its window refused while clicking the same
            // element is allowed.
            DesktopAction::Scroll { target, .. } => self.app_of_target(target).await,
            other => self
                .resolved_target(other)
                .await
                .and_then(|resolved| resolved.app),
        }
    }

    /// The app an element target belongs to, resolved through the adapter's
    /// snapshot. A bare point belongs to whatever draws under it, which is no
    /// answer at all.
    pub(super) async fn app_of_target(&self, target: &ClickTarget) -> Option<String> {
        if matches!(target, ClickTarget::Coordinate(_)) {
            return None;
        }
        self.adapter
            .resolve_target(target)
            .await
            .ok()
            .and_then(|resolved| resolved.app)
    }
}
