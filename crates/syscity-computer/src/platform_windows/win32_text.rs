//! Pure text, field and formatting helpers shared by the native Win32
//! window, clipboard and notification layers.
//!
//! Nothing here calls a Win32 API, so the behavior the syscall wrappers rely
//! on — UTF-16 field truncation, case-insensitive window title matching,
//! process-name normalization and the legacy `|||` window-list line format —
//! is unit-tested on every host.

use crate::types::Rect;

/// Marker the Windows clipboard tool reports for empty content.
pub const EMPTY_CLIPBOARD_MARKER: &str = "[EMPTY]";

/// Write `text` into a NUL-padded UTF-16 Win32 field.
///
/// `field` is fully zeroed first. The final code unit is reserved for the NUL
/// terminator, and truncation never splits a surrogate pair: a field of `N`
/// code units holds at most `N - 1` code units of text. Returns the number of
/// text code units written (excluding the terminator).
pub fn write_utf16_field(text: &str, field: &mut [u16]) -> usize {
    field.fill(0);
    if field.is_empty() {
        return 0;
    }
    let limit = field.len() - 1;
    let mut used = 0usize;
    for ch in text.chars() {
        let mut encoded = [0u16; 2];
        let units = ch.encode_utf16(&mut encoded);
        if used + units.len() > limit {
            break;
        }
        field[used..used + units.len()].copy_from_slice(units);
        used += units.len();
    }
    used
}

/// Whether `title` contains `query`, ignoring case.
///
/// This mirrors the legacy PowerShell `Where-Object { $_.MainWindowTitle -like
/// '*name*' }` substring match for ordinary names. PowerShell wildcard
/// metacharacters (`*`, `?`, `[`) are matched literally here and documented as
/// a known difference.
pub fn window_title_matches(title: &str, query: &str) -> bool {
    title.to_lowercase().contains(&query.to_lowercase())
}

/// Strip a trailing `.exe` from a process image name.
///
/// PowerShell's `Get-Process ... .ProcessName` omits the extension that
/// `QueryFullProcessImageNameW` leaves on the file name.
pub fn process_name_from_image(app_name: &str) -> &str {
    let bytes = app_name.as_bytes();
    if bytes.len() > 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &app_name[..app_name.len() - 4]
    } else {
        app_name
    }
}

/// Trim legacy clipboard stdout/read text and normalize empty content to
/// [`EMPTY_CLIPBOARD_MARKER`].
pub fn normalize_clipboard_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        EMPTY_CLIPBOARD_MARKER.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Format the three-line foreground-window summary the legacy PowerShell
/// `inspect` action printed.
pub fn format_inspect_output(title: &str, pid: u32, process_name: &str) -> String {
    format!("Window: {title}\nPID: {pid}\nProcess: {process_name}")
}

/// One line of the legacy `|||`-separated window list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowListRecord {
    pub hwnd: u64,
    pub title: String,
    pub pid: u32,
    pub bounds: Rect,
    pub focused: bool,
    pub minimized: bool,
    pub maximized: bool,
}

/// Render a window list in the legacy `EnumAll()` format:
/// `hwnd|||title|||pid|||left,top,width,height|||focused|||iconic|||zoomed`,
/// one line per window, with `|` stripped from titles so a title can never
/// introduce a field separator.
pub fn format_window_list(records: &[WindowListRecord]) -> String {
    records
        .iter()
        .map(|record| {
            let safe_title: String = record.title.chars().filter(|&ch| ch != '|').collect();
            format!(
                "{}|||{}|||{}|||{},{},{},{}|||{}|||{}|||{}",
                record.hwnd,
                safe_title,
                record.pid,
                record.bounds.x,
                record.bounds.y,
                record.bounds.width,
                record.bounds.height,
                if record.focused { 1 } else { 0 },
                if record.minimized { 1 } else { 0 },
                if record.maximized { 1 } else { 0 },
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_field_reserves_nul_and_truncates_on_scalar_boundaries() {
        let mut field = [0xFFFFu16; 5];
        let used = write_utf16_field("abcdef", &mut field);
        assert_eq!(used, 4);
        assert_eq!(field, [b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16, 0]);

        // A four-unit field holds "a" plus a two-unit emoji and reserves the
        // last unit for NUL; a three-unit field cannot fit the pair and stops
        // before it rather than writing a lone high surrogate.
        let mut emoji = [0u16; 4];
        assert_eq!(write_utf16_field("a\u{1F600}", &mut emoji), 3);
        assert_eq!(emoji, [b'a' as u16, 0xD83D, 0xDE00, 0]);
        let mut tight = [0xFFFFu16; 3];
        assert_eq!(write_utf16_field("a\u{1F600}", &mut tight), 1);
        assert_eq!(tight, [b'a' as u16, 0, 0]);
    }

    #[test]
    fn utf16_field_handles_empty_and_zero_length_fields() {
        let mut empty = [0xFFFFu16; 3];
        assert_eq!(write_utf16_field("", &mut empty), 0);
        assert_eq!(empty, [0, 0, 0]);
        let mut zero: [u16; 0] = [];
        assert_eq!(write_utf16_field("text", &mut zero), 0);
    }

    #[test]
    fn balloon_fields_hold_63_and_255_units() {
        let mut title = [0u16; 64];
        assert_eq!(write_utf16_field(&"t".repeat(100), &mut title), 63);
        assert_eq!(title[63], 0);
        let mut body = [0u16; 256];
        assert_eq!(write_utf16_field(&"m".repeat(400), &mut body), 255);
        assert_eq!(body[255], 0);
    }

    #[test]
    fn title_matching_is_case_insensitive_substring() {
        assert!(window_title_matches("Notes — Shopping", "shopping"));
        assert!(window_title_matches("Calculator", "Calc"));
        assert!(window_title_matches("Anything", ""));
        assert!(!window_title_matches("Calculator", "editor"));
    }

    #[test]
    fn process_name_drops_only_an_exe_suffix() {
        assert_eq!(process_name_from_image("Notepad.exe"), "Notepad");
        assert_eq!(process_name_from_image("NOTEPAD.EXE"), "NOTEPAD");
        assert_eq!(process_name_from_image("notepad"), "notepad");
        assert_eq!(process_name_from_image("ééa"), "ééa");
        assert_eq!(process_name_from_image(""), "");
    }

    #[test]
    fn clipboard_text_is_trimmed_and_empty_becomes_marker() {
        assert_eq!(normalize_clipboard_text("  hello \n"), "hello");
        assert_eq!(normalize_clipboard_text(""), "[EMPTY]");
        assert_eq!(normalize_clipboard_text(" \r\n\t"), "[EMPTY]");
        assert_eq!(normalize_clipboard_text("[EMPTY]"), "[EMPTY]");
    }

    #[test]
    fn inspect_output_matches_legacy_three_line_shape() {
        assert_eq!(
            format_inspect_output("Notes", 4242, "Notepad"),
            "Window: Notes\nPID: 4242\nProcess: Notepad"
        );
        assert_eq!(format_inspect_output("", 0, ""), "Window: \nPID: 0\nProcess: ");
    }

    #[test]
    fn window_list_lines_match_legacy_format_and_strip_pipes() {
        let records = vec![
            WindowListRecord {
                hwnd: 12345,
                title: "Notes | Shopping".to_string(),
                pid: 4242,
                bounds: Rect::new(10, 20, 800, 600),
                focused: true,
                minimized: false,
                maximized: true,
            },
            WindowListRecord {
                hwnd: 67890,
                title: "Calculator".to_string(),
                pid: 7,
                bounds: Rect::new(0, 0, 400, 300),
                focused: false,
                minimized: true,
                maximized: false,
            },
        ];
        let text = format_window_list(&records);
        assert_eq!(
            text,
            "12345|||Notes  Shopping|||4242|||10,20,800,600|||1|||0|||1\n\
             67890|||Calculator|||7|||0,0,400,300|||0|||1|||0"
        );
        assert_eq!(format_window_list(&[]), "");
    }
}
