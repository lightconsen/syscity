//! macOS hit testing: which element would receive an event at a point.
//!
//! Everything else the macOS adapter does goes through System Events, which
//! is one AppleScript per query. The hit test is the one call worth making
//! natively: it runs before every pixel-rung click, and a `osascript`
//! round-trip there would cost more than the click itself.
//!
//! `AXUIElementCopyElementAtPosition` is the same query the system performs
//! when it routes a click, so it answers the question exactly — including the
//! case this exists for, where a dialog or a notification is drawn over the
//! element the caller named.
//!
//! The Core Foundation / Accessibility interop lives in
//! [`crate::platform_macos::ax`], which creates real `CFString` attribute
//! names and owns every copied object. This module maps the native answer to
//! the session's [`HitTestResult`] vocabulary.
//!
//! Every failure path reports [`HitTestResult::Unknown`] rather than a guess,
//! so a missing grant weakens the check to "not performed" instead of making
//! it wrong.

use crate::element_index::ActionTarget;
use crate::platform_macos::ax;
use crate::types::{HitTestResult, Occluder, Point, Rect};

/// One element as the hit test reported it.
#[derive(Debug, Clone)]
pub struct HitElement {
    /// `AXRole`, e.g. `"AXButton"`.
    pub role: String,
    /// `AXTitle`, then `AXDescription` — whichever is non-empty.
    pub label: Option<String>,
    /// `AXPosition` + `AXSize`, when both were readable.
    pub bounds: Option<Rect>,
}

impl HitElement {
    /// Whether the element the hit test reports is the one the caller named.
    ///
    /// The two sides come from different reads (a tree walk and a positional
    /// query), so identity is decided by the facts both reads publish. A
    /// disagreement about role or name is a different element, and the
    /// refusal that follows is the point of this check.
    ///
    /// The rectangle is used only as a tie-breaker when *neither* side has a
    /// name: that is the case where geometry is the only evidence there is
    /// (an unnamed image, an icon). When a name is available on either side,
    /// comparing rectangles as well would refuse the caller's own target over
    /// a rounding difference between two reads, which is worse than the
    /// occlusion it was meant to catch.
    pub fn is_the_same_element(
        &self,
        role: &str,
        label: Option<&str>,
        bounds: Option<Rect>,
    ) -> bool {
        if !self.role.eq_ignore_ascii_case(role) {
            return false;
        }
        match (self.label.as_deref(), label) {
            (Some(hit), Some(target)) => hit == target,
            (None, None) => match (self.bounds, bounds) {
                (Some(hit), Some(target)) => hit == target,
                // No geometry on one side: nothing says they differ.
                _ => true,
            },
            // A name only one side knows is silence, not disagreement.
            _ => true,
        }
    }

    /// The evidence form of this element.
    pub fn to_occluder(&self) -> Occluder {
        let mut occluder = Occluder::new(self.role.clone(), self.label.clone());
        if let Some(bounds) = self.bounds {
            occluder = occluder.with_bounds(bounds);
        }
        occluder
    }
}

/// The application that would receive an event at `point`.
///
/// `None` covers every failure — no grant, a point outside every window, a
/// pid the system would not translate — for the same reason [`element_at`]
/// reports `None`: an unanswered query is not an answer.
pub fn application_at(point: Point) -> Option<String> {
    ax::application_at_position(point).ok().flatten()
}

/// The element at `point`, or `None` when the system could not say.
///
/// `None` covers every failure the same way on purpose: no Accessibility
/// permission (`kAXErrorAPIDisabled`), a point outside every window
/// (`kAXErrorInvalidUIElement`), and a missing attribute all mean "the check
/// did not happen", and the caller must treat that as unknown rather than as
/// clearance.
pub fn element_at(point: Point) -> Option<HitElement> {
    let info = ax::element_at_position(point).ok().flatten()?;
    if info.role.is_empty() {
        return None;
    }
    Some(HitElement {
        role: info.role,
        label: info.label,
        bounds: info.bounds,
    })
}

/// Ask the system what would receive an event at `point`, and turn that into
/// an answer the session can act on.
///
/// `target` is the element the caller named. When it is present, a hit on a
/// *different* element is a refusal; a hit on the target itself is clearance.
/// A hit on an element the caller did not name happens whenever a sheet, a
/// menu, or another window is on top, which is exactly what this must catch.
///
/// Without a target (a bare coordinate) there is nothing to disagree with, so
/// the point is reported as reaching what is there.
pub fn check(point: Point, target: Option<&ActionTarget>) -> HitTestResult {
    let Some(hit) = element_at(point) else {
        return HitTestResult::Unknown;
    };
    let Some(element) = target.and_then(|t| t.element.as_ref()) else {
        return HitTestResult::ReachesTarget;
    };
    if hit.is_the_same_element(&element.role, element.label.as_deref(), element.bounds) {
        HitTestResult::ReachesTarget
    } else {
        HitTestResult::InterceptedBy(hit.to_occluder())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The occluder this reports is what a refusal shows, so the mapping is
    /// worth pinning without a live accessibility grant.
    #[test]
    fn a_hit_element_becomes_evidence() {
        let element = HitElement {
            role: "AXSheet".to_string(),
            label: Some("Save changes?".to_string()),
            bounds: Some(Rect::new(100, 80, 400, 200)),
        };
        let occluder = element.to_occluder();
        assert_eq!(occluder.role, "AXSheet");
        assert_eq!(occluder.label.as_deref(), Some("Save changes?"));
        assert_eq!(occluder.bounds, Some(Rect::new(100, 80, 400, 200)));
        assert!(occluder.summary().contains("Save changes?"));
    }

    fn hit(role: &str, label: Option<&str>, bounds: Option<Rect>) -> HitElement {
        HitElement {
            role: role.to_string(),
            label: label.map(str::to_string),
            bounds,
        }
    }

    /// A hit on a point no window covers leaves the session with `Unknown`,
    /// which is "the check did not happen", not clearance.
    #[test]
    fn a_point_outside_every_window_is_unknown() {
        let target = ActionTarget::point(-100_000, -100_000);
        assert_eq!(check(Point::new(-100_000, -100_000), Some(&target)), HitTestResult::Unknown);
    }

    /// Same role and same name is the element the caller named.
    #[test]
    fn a_matching_role_and_label_is_the_target() {
        let element = hit("AXButton", Some("Save"), None);
        assert!(element.is_the_same_element("AXButton", Some("Save"), None));
        // Roles come from different spellings on different platforms.
        assert!(element.is_the_same_element("axbutton", Some("Save"), None));
    }

    /// A dialog drawn over the element is a different element, whatever the
    /// geometry says.
    #[test]
    fn a_different_label_is_somewhere_else() {
        let element = hit("AXButton", Some("Cancel"), None);
        assert!(!element.is_the_same_element("AXButton", Some("Save"), None));
    }

    /// A menu covering a button is a different role, which is the clearest
    /// answer the hit test gives.
    #[test]
    fn a_different_role_is_somewhere_else() {
        let element = hit("AXMenu", Some("Save"), None);
        assert!(!element.is_the_same_element("AXButton", Some("Save"), None));
    }

    /// A name on one side and none on the other is silence, not disagreement:
    /// the tree read and the hit test use different attributes (`AXTitle` vs
    /// `AXDescription`), so either side can come back unnamed for the element
    /// itself. Reporting that as an occluder would refuse the caller's own
    /// target.
    #[test]
    fn a_missing_name_on_one_side_is_not_a_contradiction() {
        assert!(hit("AXButton", None, None).is_the_same_element("AXButton", Some("Save"), None));
        assert!(hit("AXButton", Some("Save"), None).is_the_same_element("AXButton", None, None));
    }

    /// A name only the tree knows about, on both sides matching, never turns
    /// into a refusal — pinned because the check runs before every pixel
    /// click.
    #[test]
    fn both_sides_unnamed_with_the_same_role_is_the_target() {
        assert!(hit("AXImage", None, None).is_the_same_element("AXImage", None, None));
    }

    /// Two unnamed elements are compared by rectangle, because that is the
    /// only evidence either read has. An icon the tree and the hit test agree
    /// on is the caller's target.
    #[test]
    fn unnamed_elements_are_compared_by_geometry() {
        let rect = Rect::new(10, 20, 30, 40);
        assert!(hit("AXImage", None, Some(rect)).is_the_same_element("AXImage", None, Some(rect)));
        assert!(!hit("AXImage", None, Some(rect)).is_the_same_element(
            "AXImage",
            None,
            Some(Rect::new(0, 0, 30, 40))
        ));
        // No geometry on one side says nothing about a difference.
        assert!(hit("AXImage", None, Some(rect)).is_the_same_element("AXImage", None, None));
    }

    /// Without a live grant the query reports nothing, and nothing is not a
    /// clearance. This is the property the session relies on: an unanswered
    /// hit test must not reject the action.
    #[test]
    fn an_unanswerable_point_is_not_reported_as_a_target() {
        // A point no window can occupy. Whether the grant exists or not, the
        // answer is `None` — never a fabricated element.
        let far = Point::new(-100_000, -100_000);
        assert!(element_at(far).is_none());
    }
}
