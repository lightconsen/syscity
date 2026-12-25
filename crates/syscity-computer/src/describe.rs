//! Human-readable action descriptions for prompts, logs and records.

use crate::types::{ClickTarget, DesktopAction, ScrollDirection};

/// Trim a tool message to something that fits on one prompt line.
pub fn summary_of(message: &str) -> String {
    let flat = message.replace(['\n', '\r'], " ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub fn describe_action(action: &DesktopAction) -> String {
    match action {
        DesktopAction::Click { target, .. } => format!("click {}", describe_target(target)),
        DesktopAction::DoubleClick { target, .. } => {
            format!("double-click {}", describe_target(target))
        }
        DesktopAction::Hover { target } => format!("hover {}", describe_target(target)),
        DesktopAction::PointerMove { to } => format!("move the pointer to ({}, {})", to.x, to.y),
        DesktopAction::Type { text, target, replace, .. } => {
            let preview = summary_of(text);
            let verb = if *replace { "replace" } else { "type" };
            match target {
                Some(t) => format!("{verb} {:?} into {}", preview, describe_target(t)),
                None => format!("{verb} {:?}", preview),
            }
        }
        DesktopAction::KeyPress { keys } => format!("press {}", keys.join("+")),
        DesktopAction::Scroll { target, direction, amount } => format!(
            "scroll {} by {} at {}",
            direction_word(*direction),
            amount,
            describe_target(target)
        ),
        DesktopAction::Drag { from, to, .. } => {
            format!("drag {} to {}", describe_target(from), describe_target(to))
        }
        DesktopAction::Semantic { target, action } => {
            format!("{} {}", action.as_str(), describe_target(target))
        }
        DesktopAction::ReadUiTree { app } => match app {
            Some(app) => format!("read the UI tree of {app}"),
            None => "read the UI tree".to_string(),
        },
        DesktopAction::LaunchApp { name, .. } => format!("launch {name}"),
        DesktopAction::ActivateWindow { title_pattern } => {
            format!("activate the window {title_pattern:?}")
        }
        DesktopAction::CloseWindow { title_pattern } => {
            format!("close the window {title_pattern:?}")
        }
        DesktopAction::ListWindows => "list windows".to_string(),
        DesktopAction::GetWindowGeometry { title_pattern } => {
            format!("measure the window {title_pattern:?}")
        }
        DesktopAction::MoveWindow { title_pattern, .. } => {
            format!("move the window {title_pattern:?}")
        }
        DesktopAction::ResizeWindow { title_pattern, .. } => {
            format!("resize the window {title_pattern:?}")
        }
        DesktopAction::MinimizeWindow { title_pattern } => {
            format!("minimize the window {title_pattern:?}")
        }
        DesktopAction::MaximizeWindow { title_pattern } => {
            format!("maximize the window {title_pattern:?}")
        }
        DesktopAction::Screenshot { .. } => "take a screenshot".to_string(),
        other => format!("{other:?}"),
    }
}

fn describe_target(target: &ClickTarget) -> String {
    match target {
        ClickTarget::ElementId(id) => format!("[{id}]"),
        ClickTarget::ElementLabel(label) => format!("{label:?}"),
        ClickTarget::ElementRoleLabel { role, label } => format!("{role} {label:?}"),
        ClickTarget::Coordinate(p) => format!("({}, {})", p.x, p.y),
    }
}

fn direction_word(direction: ScrollDirection) -> &'static str {
    match direction {
        ScrollDirection::Up => "up",
        ScrollDirection::Down => "down",
        ScrollDirection::Left => "left",
        ScrollDirection::Right => "right",
    }
}
