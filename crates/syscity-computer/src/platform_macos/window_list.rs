//! On-screen macOS window list, resolved from `CGWindowListCopyWindowInfo`.
//!
//! The window list is returned front-to-back. That order is the z-order used
//! both by preflight (which window is at a point) and by window capture (which
//! windows can occlude the target). Resolution and occlusion are pure functions
//! over the parsed list so they can be tested without TCC or a live display.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void, CStr};

use crate::types::Rect;

/// A window rectangle in global screen points, retaining fractional values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl WindowBounds {
    pub fn area(&self) -> f64 {
        if self.width > 0.0 && self.height > 0.0 {
            self.width * self.height
        } else {
            0.0
        }
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn contains_point(&self, x: f64, y: f64) -> bool {
        self.width > 0.0
            && self.height > 0.0
            && x >= self.x
            && y >= self.y
            && x < self.right()
            && y < self.bottom()
    }

    pub fn intersection(&self, other: &Self) -> Option<Self> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Self {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            })
        } else {
            None
        }
    }

    pub fn overlap_area(&self, other: &Self) -> f64 {
        self.intersection(other)
            .map(|overlap| overlap.area())
            .unwrap_or(0.0)
    }

    pub fn rounded_rect(&self) -> Option<Rect> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        Some(Rect::new(
            self.x.round() as i32,
            self.y.round() as i32,
            self.width.round().max(1.0) as u32,
            self.height.round().max(1.0) as u32,
        ))
    }

    /// Whether another value represents the same window frame within
    /// `tolerance` points on every edge. Used to catch a window that moved
    /// between `CGWindowList` and ScreenCaptureKit's own snapshot.
    pub fn matches_within(&self, other: &Self, tolerance: f64) -> bool {
        (self.x - other.x).abs() <= tolerance
            && (self.y - other.y).abs() <= tolerance
            && (self.width - other.width).abs() <= tolerance
            && (self.height - other.height).abs() <= tolerance
    }
}

/// One window from `CGWindowListCopyWindowInfo`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowRecord {
    pub window_number: u64,
    pub owner_pid: Option<i32>,
    /// Process start time for `owner_pid`, preventing PID reuse from
    /// masquerading as the same window owner.
    pub process_generation: Option<u64>,
    pub owner_name: Option<String>,
    pub title: Option<String>,
    pub bounds: Option<WindowBounds>,
    pub layer: i32,
    pub alpha: f64,
}

impl WindowRecord {
    pub fn rounded_bounds(&self) -> Option<Rect> {
        self.bounds.and_then(|bounds| bounds.rounded_rect())
    }
}

/// One window above the target that intersects it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowOccluder {
    pub window_number: u64,
    pub owner_name: Option<String>,
    pub title: Option<String>,
    pub bounds: WindowBounds,
    pub intersection: WindowBounds,
    pub alpha: f64,
    /// Whether this window is opaque enough (alpha >= 0.99) to count as
    /// hiding the target's bounds. Semitransparent windows are reported but
    /// do not make the target invisible.
    pub opaque: bool,
}

/// Visibility of a target window against the windows above it in z-order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowOcclusion {
    pub visible_ratio: f64,
    pub completely_occluded: bool,
    pub occluders: Vec<WindowOccluder>,
}

/// A resolved on-screen window and its visibility against higher windows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedWindow {
    pub window: WindowRecord,
    pub occlusion: WindowOcclusion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WindowResolveError {
    NotFound(String),
    Invalid(String),
    Unusable(String),
    Ambiguous {
        selector: String,
        candidates: Vec<String>,
    },
}

impl std::fmt::Display for WindowResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(message) | Self::Invalid(message) | Self::Unusable(message) => {
                f.write_str(message)
            }
            Self::Ambiguous { selector, candidates } => write!(
                f,
                "window selector {selector:?} matches more than one on-screen window: {}",
                candidates.join(", ")
            ),
        }
    }
}

impl std::error::Error for WindowResolveError {}

// ── CoreFoundation / CoreGraphics FFI ───────────────────────────────────

type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CG_WINDOW_LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CG_NULL_WINDOW_ID: u32 = 0;
const CF_NUMBER_SINT64: i32 = 4;
const CF_NUMBER_DOUBLE: i32 = 13;

/// Alpha at or above this is treated as opaque for occlusion coverage.
const OPAQUE_ALPHA: f64 = 0.99;
/// A visible strip smaller than this fraction is not meaningfully visible.
const FULLY_OCCLUDED_VISIBLE_RATIO: f64 = 1e-6;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: CFTypeRef);
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetLength(string: CFStringRef) -> isize;
    fn CFStringGetCString(
        string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(dictionary: CFDictionaryRef, key: *const c_void) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: i32, value: *mut c_void) -> u8;
}

/// Read the on-screen window list in front-to-back order.
pub(crate) fn on_screen_windows() -> Result<Vec<WindowRecord>, String> {
    // SAFETY: the window list is a +1 CFArray copied here and released before
    // returning; every dictionary/array/value pointer is used only while the
    // owned array is alive, and string keys are created and released inside
    // `dict_value`.
    unsafe {
        let array = CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            K_CG_NULL_WINDOW_ID,
        );
        if array.is_null() {
            return Err("CGWindowListCopyWindowInfo returned no window list".to_string());
        }
        let count = CFArrayGetCount(array);
        let mut windows = Vec::new();
        for index in 0..count {
            let dictionary = CFArrayGetValueAtIndex(array, index);
            if dictionary.is_null() {
                continue;
            }
            let Some(window_number) = dict_i64(dictionary, "kCGWindowNumber") else {
                continue;
            };
            if window_number < 0 {
                continue;
            }
            let layer = dict_i64(dictionary, "kCGWindowLayer").unwrap_or(0) as i32;
            let alpha = dict_double(dictionary, "kCGWindowAlpha").unwrap_or(1.0);
            if alpha <= 0.0 {
                continue;
            }
            let owner_pid =
                dict_i64(dictionary, "kCGWindowOwnerPID").and_then(|pid| i32::try_from(pid).ok());
            let owner_name = dict_string(dictionary, "kCGWindowOwnerName");
            let title = dict_string(dictionary, "kCGWindowName");
            let bounds = dict_bounds(dictionary, "kCGWindowBounds");
            windows.push(WindowRecord {
                window_number: window_number as u64,
                owner_pid,
                process_generation: None,
                owner_name,
                title,
                bounds,
                layer,
                alpha,
            });
        }
        CFRelease(array);
        let system = sysinfo::System::new_with_specifics(sysinfo::RefreshKind::everything()).ok();
        if let Some(system) = system.as_ref() {
            for window in &mut windows {
                if let Some(pid) = window.owner_pid {
                    window.process_generation = pid_generation(system, pid);
                }
            }
        }
        Ok(windows)
    }
}

fn pid_generation(system: &sysinfo::System, pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    system
        .process(sysinfo::Pid::from_u32(pid as u32))
        .map(|process| process.start_time())
        .filter(|generation| *generation > 0)
}

/// Process start generation for one PID, when the process exists.
pub(crate) fn process_generation(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let system = sysinfo::System::new_with_specifics(sysinfo::RefreshKind::everything()).ok()?;
    pid_generation(&system, pid)
}

unsafe fn cf_string(text: &str) -> CFStringRef {
    CFStringCreateWithCString(
        std::ptr::null(),
        text.as_ptr() as *const c_char,
        CF_STRING_ENCODING_UTF8,
    )
}

unsafe fn dict_value(dictionary: CFDictionaryRef, key: &str) -> CFTypeRef {
    let key_ref = cf_string(key);
    if key_ref.is_null() {
        return std::ptr::null();
    }
    let value = CFDictionaryGetValue(dictionary, key_ref);
    CFRelease(key_ref);
    value
}

unsafe fn dict_i64(dictionary: CFDictionaryRef, key: &str) -> Option<i64> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: i64 = 0;
    if CFNumberGetValue(value, CF_NUMBER_SINT64, &mut out as *mut i64 as *mut c_void) == 0 {
        return None;
    }
    Some(out)
}

unsafe fn dict_double(dictionary: CFDictionaryRef, key: &str) -> Option<f64> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: f64 = 0.0;
    if CFNumberGetValue(value, CF_NUMBER_DOUBLE, &mut out as *mut f64 as *mut c_void) == 0 {
        return None;
    }
    Some(out)
}

unsafe fn dict_string(dictionary: CFDictionaryRef, key: &str) -> Option<String> {
    let value = dict_value(dictionary, key);
    if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
        return None;
    }
    let length = CFStringGetLength(value);
    if length <= 0 {
        return Some(String::new());
    }
    let size = (length as usize).saturating_mul(4).saturating_add(1);
    let mut buffer = vec![0i8; size];
    if CFStringGetCString(
        value,
        buffer.as_mut_ptr() as *mut c_char,
        buffer.len() as isize,
        CF_STRING_ENCODING_UTF8,
    ) == 0
    {
        return None;
    }
    Some(
        CStr::from_ptr(buffer.as_ptr() as *const c_char)
            .to_string_lossy()
            .into_owned(),
    )
}

unsafe fn dict_bounds(dictionary: CFDictionaryRef, key: &str) -> Option<WindowBounds> {
    let bounds = dict_value(dictionary, key);
    if bounds.is_null() {
        return None;
    }
    let x = dict_double(bounds, "X")?;
    let y = dict_double(bounds, "Y")?;
    let width = dict_double(bounds, "Width")?;
    let height = dict_double(bounds, "Height")?;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(WindowBounds { x, y, width, height })
}

// ── Resolution and occlusion (pure, unit-testable) ──────────────────────

fn candidate_label(window: &WindowRecord) -> String {
    let title = window.title.as_deref().unwrap_or("(untitled)");
    let owner = window.owner_name.as_deref().unwrap_or("unknown owner");
    format!("#{} {:?} ({owner})", window.window_number, title)
}

fn ambiguous_error(
    selector: &str,
    windows: &[WindowRecord],
    indices: &[usize],
) -> WindowResolveError {
    WindowResolveError::Ambiguous {
        selector: selector.to_string(),
        candidates: indices
            .iter()
            .take(8)
            .map(|&index| candidate_label(&windows[index]))
            .collect(),
    }
}

fn select_title_index(
    windows: &[WindowRecord],
    selector: &str,
) -> Result<usize, WindowResolveError> {
    #[derive(Clone, Copy)]
    enum TitleTier {
        Exact,
        CaseInsensitive,
        Substring,
    }

    let usable: Vec<usize> = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| window.bounds.is_some() && window.title.is_some())
        .map(|(index, _)| index)
        .collect();
    let selector_lower = selector.to_lowercase();

    for tier in [
        TitleTier::Exact,
        TitleTier::CaseInsensitive,
        TitleTier::Substring,
    ] {
        let matching: Vec<usize> = usable
            .iter()
            .copied()
            .filter(|&index| {
                let title = windows[index].title.as_deref();
                match tier {
                    TitleTier::Exact => title == Some(selector),
                    TitleTier::CaseInsensitive => {
                        title.is_some_and(|title| title.to_lowercase() == selector_lower)
                    }
                    TitleTier::Substring => title.is_some_and(|title| {
                        !selector_lower.is_empty() && title.to_lowercase().contains(&selector_lower)
                    }),
                }
            })
            .collect();
        match matching.as_slice() {
            [] => continue,
            [only] => return Ok(*only),
            _ => return Err(ambiguous_error(selector, windows, &matching)),
        }
    }

    Err(WindowResolveError::NotFound(format!(
        "no on-screen window with a usable title matches {selector:?}"
    )))
}

/// Compute visibility for the window at `target_index` in a front-to-back
/// list. Only windows earlier in the list can occlude it. Coverage is the
/// union of opaque occluder intersections measured in points.
pub(crate) fn occlusion_for_window(
    windows: &[WindowRecord],
    target_index: usize,
) -> WindowOcclusion {
    let Some(target) = windows.get(target_index) else {
        return WindowOcclusion {
            visible_ratio: 0.0,
            completely_occluded: true,
            occluders: Vec::new(),
        };
    };
    let Some(target_bounds) = target.bounds else {
        return WindowOcclusion {
            visible_ratio: 0.0,
            completely_occluded: true,
            occluders: Vec::new(),
        };
    };
    let target_area = target_bounds.area();
    if target_area <= 0.0 {
        return WindowOcclusion {
            visible_ratio: 0.0,
            completely_occluded: true,
            occluders: Vec::new(),
        };
    }

    let mut occluders = Vec::new();
    let mut opaque_intersections = Vec::new();
    for above in windows.iter().take(target_index) {
        if above.window_number == target.window_number {
            continue;
        }
        let Some(above_bounds) = above.bounds else {
            continue;
        };
        let Some(intersection) = target_bounds.intersection(&above_bounds) else {
            continue;
        };
        let opaque = above.alpha >= OPAQUE_ALPHA;
        if opaque {
            opaque_intersections.push(intersection);
        }
        occluders.push(WindowOccluder {
            window_number: above.window_number,
            owner_name: above.owner_name.clone(),
            title: above.title.clone(),
            bounds: above_bounds,
            intersection,
            alpha: above.alpha,
            opaque,
        });
    }

    let covered = union_area(&opaque_intersections).min(target_area);
    let visible_ratio = ((target_area - covered) / target_area).clamp(0.0, 1.0);
    WindowOcclusion {
        visible_ratio,
        completely_occluded: visible_ratio <= FULLY_OCCLUDED_VISIBLE_RATIO,
        occluders,
    }
}

/// Area of the union of axis-aligned rectangles by coordinate compression.
fn union_area(rectangles: &[WindowBounds]) -> f64 {
    if rectangles.is_empty() {
        return 0.0;
    }
    let mut xs: Vec<f64> = Vec::with_capacity(rectangles.len() * 2);
    let mut ys: Vec<f64> = Vec::with_capacity(rectangles.len() * 2);
    for rect in rectangles {
        xs.push(rect.x);
        xs.push(rect.right());
        ys.push(rect.y);
        ys.push(rect.bottom());
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    xs.dedup_by(|a, b| (*a - *b).abs() <= f64::EPSILON);
    ys.dedup_by(|a, b| (*a - *b).abs() <= f64::EPSILON);

    let mut area = 0.0;
    for window_xs in xs.windows(2) {
        let x0 = window_xs[0];
        let x1 = window_xs[1];
        if x1 <= x0 {
            continue;
        }
        let mid_x = (x0 + x1) / 2.0;
        for window_ys in ys.windows(2) {
            let y0 = window_ys[0];
            let y1 = window_ys[1];
            if y1 <= y0 {
                continue;
            }
            let mid_y = (y0 + y1) / 2.0;
            if rectangles
                .iter()
                .any(|rect| rect.contains_point(mid_x, mid_y))
            {
                area += (x1 - x0) * (y1 - y0);
            }
        }
    }
    area
}

/// Resolve a numeric CGWindowID (`123` or `#123`) or a window title against
/// an on-screen front-to-back list, then compute its occlusion.
pub(crate) fn resolve_window(
    windows: &[WindowRecord],
    selector: &str,
) -> Result<ResolvedWindow, WindowResolveError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(WindowResolveError::Invalid("window selector is empty".to_string()));
    }

    let index = if let Some(rest) = selector.strip_prefix('#') {
        if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
            return Err(WindowResolveError::Invalid(format!(
                "window selector {selector:?} is not a valid CGWindowID or title"
            )));
        }
        parse_window_id(rest, selector, windows)?
    } else if selector.chars().all(|c| c.is_ascii_digit()) {
        parse_window_id(selector, selector, windows)?
    } else {
        select_title_index(windows, selector)?
    };

    let record = &windows[index];
    if record.bounds.is_none() {
        return Err(WindowResolveError::Unusable(format!(
            "window #{} has no usable on-screen bounds",
            record.window_number
        )));
    }
    let occlusion = occlusion_for_window(windows, index);
    Ok(ResolvedWindow {
        window: record.clone(),
        occlusion,
    })
}

fn parse_window_id(
    digits: &str,
    original: &str,
    windows: &[WindowRecord],
) -> Result<usize, WindowResolveError> {
    let id = digits.parse::<u64>().map_err(|_| {
        WindowResolveError::Invalid(format!(
            "window selector {original:?} is not a valid CGWindowID"
        ))
    })?;
    if id == 0 {
        return Err(WindowResolveError::NotFound(format!(
            "window {original:?} is not an on-screen window"
        )));
    }
    windows
        .iter()
        .position(|window| window.window_number == id)
        .ok_or_else(|| {
            WindowResolveError::NotFound(format!(
                "window {original:?} is not an on-screen window (closed, hidden, or minimized)"
            ))
        })
}

/// Load the on-screen list and resolve `selector` against it.
pub(crate) fn resolve_window_selector(selector: &str) -> Result<ResolvedWindow, String> {
    let windows = on_screen_windows()?;
    resolve_window(&windows, selector).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        id: u64,
        title: Option<&str>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> WindowRecord {
        WindowRecord {
            window_number: id,
            owner_pid: Some(100 + id as i32),
            process_generation: Some(1_700_000_000),
            owner_name: Some("TestApp".to_string()),
            title: title.map(str::to_string),
            bounds: Some(WindowBounds { x, y, width, height }),
            layer: 0,
            alpha: 1.0,
        }
    }

    #[test]
    fn resolves_numeric_window_id_and_computes_visibility() {
        let windows = vec![
            record(10, Some("Front"), 100.0, 100.0, 50.0, 100.0),
            record(20, Some("Target"), 100.0, 100.0, 100.0, 100.0),
            record(30, Some("Behind"), 100.0, 100.0, 100.0, 100.0),
        ];
        let resolved = resolve_window(&windows, "20").expect("resolve");
        assert_eq!(resolved.window.window_number, 20);
        assert!((resolved.occlusion.visible_ratio - 0.5).abs() < 1e-9);
        assert!(!resolved.occlusion.completely_occluded);
        assert_eq!(resolved.occlusion.occluders.len(), 1);
        assert_eq!(resolved.occlusion.occluders[0].window_number, 10);
        assert_eq!(
            resolve_window(&windows, "#20")
                .unwrap()
                .window
                .window_number,
            20
        );
    }

    #[test]
    fn windows_behind_the_target_do_not_occlude() {
        let windows = vec![
            record(20, Some("Target"), 0.0, 0.0, 100.0, 100.0),
            record(30, Some("Behind"), 0.0, 0.0, 300.0, 300.0),
        ];
        let resolved = resolve_window(&windows, "20").expect("resolve");
        assert_eq!(resolved.occlusion.visible_ratio, 1.0);
        assert!(!resolved.occlusion.completely_occluded);
        assert!(resolved.occlusion.occluders.is_empty());
    }

    #[test]
    fn complete_occlusion_uses_union_coverage() {
        let windows = vec![
            record(11, Some("Left"), 0.0, 0.0, 60.0, 100.0),
            record(12, Some("Right"), 40.0, 0.0, 60.0, 100.0),
            record(20, Some("Target"), 0.0, 0.0, 100.0, 100.0),
        ];
        let resolved = resolve_window(&windows, "20").expect("resolve");
        assert_eq!(resolved.occlusion.occluders.len(), 2);
        assert!(resolved.occlusion.completely_occluded);
        assert_eq!(resolved.occlusion.visible_ratio, 0.0);
    }

    #[test]
    fn semitransparent_windows_are_reported_but_not_counted_as_full_occlusion() {
        let mut translucent = record(10, Some("Panel"), 0.0, 0.0, 100.0, 100.0);
        translucent.alpha = 0.5;
        let windows = vec![
            translucent,
            record(20, Some("Target"), 0.0, 0.0, 100.0, 100.0),
        ];
        let resolved = resolve_window(&windows, "20").expect("resolve");
        assert_eq!(resolved.occlusion.visible_ratio, 1.0);
        assert!(!resolved.occlusion.completely_occluded);
        assert_eq!(resolved.occlusion.occluders.len(), 1);
        assert!(!resolved.occlusion.occluders[0].opaque);
    }

    #[test]
    fn title_resolution_prefers_exact_then_case_insensitive_then_substring() {
        let windows = vec![
            record(10, Some("Project Notes"), 0.0, 0.0, 100.0, 100.0),
            record(20, Some("Notes"), 0.0, 0.0, 100.0, 100.0),
        ];
        assert_eq!(
            resolve_window(&windows, "Notes")
                .unwrap()
                .window
                .window_number,
            20
        );
        assert_eq!(
            resolve_window(&windows, "notes")
                .unwrap()
                .window
                .window_number,
            20
        );
        assert_eq!(
            resolve_window(&windows, "project")
                .unwrap()
                .window
                .window_number,
            10
        );
        let ambiguous = vec![
            record(10, Some("Mail"), 0.0, 0.0, 100.0, 100.0),
            record(20, Some("Mail"), 200.0, 0.0, 100.0, 100.0),
        ];
        assert!(matches!(
            resolve_window(&ambiguous, "mail"),
            Err(WindowResolveError::Ambiguous { .. })
        ));
    }

    #[test]
    fn unknown_numeric_id_and_invalid_selectors_are_refused() {
        let windows = vec![record(10, Some("Notes"), 0.0, 0.0, 100.0, 100.0)];
        assert!(matches!(resolve_window(&windows, "999"), Err(WindowResolveError::NotFound(_))));
        assert!(matches!(resolve_window(&windows, "#abc"), Err(WindowResolveError::Invalid(_))));
        assert!(matches!(
            resolve_window(&windows, "missing"),
            Err(WindowResolveError::NotFound(_))
        ));
        assert!(matches!(resolve_window(&windows, "0"), Err(WindowResolveError::NotFound(_))));
    }

    #[test]
    fn window_without_bounds_is_unusable() {
        let mut hidden = record(10, Some("Hidden"), 0.0, 0.0, 100.0, 100.0);
        hidden.bounds = None;
        let windows = vec![hidden];
        assert!(matches!(resolve_window(&windows, "10"), Err(WindowResolveError::Unusable(_))));
        assert!(matches!(
            resolve_window(&windows, "Hidden"),
            Err(WindowResolveError::NotFound(_))
        ));
    }

    #[test]
    fn rounded_bounds_keep_retina_fractional_geometry_for_occlusion() {
        let windows = vec![
            record(10, Some("Front"), 0.0, 0.0, 10.5, 20.5),
            record(20, Some("Target"), 0.0, 0.0, 21.0, 41.0),
        ];
        let resolved = resolve_window(&windows, "20").expect("resolve");
        let expected = 10.5 * 20.5 / (21.0 * 41.0);
        assert!((resolved.occlusion.visible_ratio - (1.0 - expected)).abs() < 1e-9);
        assert_eq!(resolved.window.rounded_bounds(), Some(Rect::new(0, 0, 21, 41)));
    }
}
