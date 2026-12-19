/// Canonical name for a key, so callers can say "enter" and each backend gets
/// the spelling it understands.
///
/// The session picks activation keys by element role and hands over lowercase
/// tokens; xdotool, ydotool and SendKeys each spell those differently, and a
/// mistranslation is not a no-op — the literal word ends up typed into the
/// focused field.
pub fn canonical_key(key: &str) -> &str {
    match key.trim().to_ascii_lowercase().as_str() {
        "return" | "enter" => "enter",
        "space" | "spacebar" => "space",
        "tab" => "tab",
        "esc" | "escape" => "escape",
        "backspace" | "delete" => "backspace",
        _ => key,
    }
}

/// Spelling an X11/Wayland key injector (xdotool, ydotool) accepts.
pub fn evdev_key_name(key: &str) -> String {
    match canonical_key(key) {
        "enter" => "Return".to_string(),
        "space" => "space".to_string(),
        "tab" => "Tab".to_string(),
        "escape" => "Escape".to_string(),
        "backspace" => "BackSpace".to_string(),
        other => other.to_string(),
    }
}
