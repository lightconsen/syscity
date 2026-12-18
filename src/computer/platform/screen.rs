//! Shared screen-change verdicts; the pure rules live in `syscity-computer`.

pub use syscity_computer::platform_screen::*;

/// Whether a device event is evidence that the screen under an action moved.
pub fn content_event_matters(event: &crate::device::DeviceEvent, package: Option<&str>) -> bool {
    match event.kind {
        crate::device::EventKind::Content => {
            package.is_none_or(|package| event.package.is_empty() || event.package == package)
        }
        crate::device::EventKind::Window | crate::device::EventKind::Notification => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{DeviceEvent, EventKind};

    fn event(kind: EventKind, package: &str) -> DeviceEvent {
        DeviceEvent {
            seq: 1,
            kind,
            package: package.to_string(),
            at_uptime_ms: 0,
            title: None,
            text: None,
            truncated: false,
        }
    }

    #[test]
    fn a_content_event_matters_only_for_the_app_being_judged() {
        assert!(content_event_matters(&event(EventKind::Content, "a"), None));
        assert!(content_event_matters(&event(EventKind::Content, "a"), Some("a")));
        assert!(!content_event_matters(&event(EventKind::Content, "b"), Some("a")));
        // A phone that withheld the package still tells us the screen moved.
        assert!(content_event_matters(&event(EventKind::Content, ""), Some("a")));
    }

    #[test]
    fn a_window_or_notification_is_not_evidence_the_screen_moved() {
        // A window change is a place change, judged by the packages; a
        // notification arrives without the screen changing at all.
        assert!(!content_event_matters(&event(EventKind::Window, "a"), Some("a")));
        assert!(!content_event_matters(&event(EventKind::Notification, "a"), Some("a")));
    }
}
