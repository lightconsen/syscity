//! macOS screen capture: ScreenCaptureKit primary, `screencapture` fallback.
//!
//! The native path captures a single frame through `SCScreenshotManager` on
//! macOS 14+, and through a short-lived `SCStream` on macOS 12.3–13 (where
//! `SCScreenshotManager` does not exist). On both, the screen content filter
//! is built from either a display or a resolved independent `SCWindow`. The
//! legacy path keeps the exact `screencapture` invocation the tool used before,
//! including `-x -C`, `-D`, `-R`, and `-l <windowid> -o` for window targeting.
//!
//! Fallback is deliberately narrow. It happens only when the native path is
//! explicitly switched off (`SYSCITY_MACOS_NATIVE_CAPTURE=0`), ScreenCaptureKit
//! single-frame capture is unavailable on this macOS (before 12.3, or the
//! framework cannot be loaded), or the native backend reports
//! [`CaptureError::Unsupported`]. A missing Screen Recording grant, a timeout,
//! a malformed frame, an occluded/closed window or a black/DRM-protected frame
//! is an error — not a reason to run `screencapture` and return whatever it
//! writes.
//!
//! All native work happens on a detached worker thread with a hard deadline;
//! the async wrapper never blocks a tokio worker on a hung screen-server call.

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use block2::{DynBlock, RcBlock};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{
    AnyClass, AnyObject, Bool as ObjcBool, MessageReceiver, NSObject, NSObjectProtocol, Sel,
};
use objc2::{define_class, extern_protocol, msg_send, AnyThread, DefinedClass};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use serde::Serialize;
use serde_json::Value;
use tracing::{info, warn};

use crate::platform_macos::window_list::{self, ResolvedWindow, WindowBounds};
use crate::platform_macos::{config, permissions};
use crate::types::{Rect, Screenshot};

/// Default hard deadline for one capture (native or legacy).
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the native capture may take before it reports a timeout itself.
/// Slightly shorter than the service deadline so the worker can unwind.
const NATIVE_CAPTURE_DEADLINE: Duration = Duration::from_secs(12);

/// Encoded image format a capture asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureFormat {
    Png,
    Jpeg,
}

impl CaptureFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// Which backend produced a frame. Logged and returned as diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackendKind {
    Native,
    Legacy,
}

impl CaptureBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Legacy => "legacy",
        }
    }
}

/// What one capture should contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    /// Display number in the `screencapture -D` sense (1 = main display).
    /// `None` means the main display when no window target is set.
    pub display: Option<u32>,
    /// Optional window selector: a `CGWindowID` (`"123"` or `"#123"`) or a
    /// unique on-screen window title. Mutually exclusive with `display` and
    /// `region`; the window's own bounds and scale are captured.
    pub window: Option<String>,
    /// Optional crop in global screen points.
    pub region: Option<Rect>,
    /// Whether the cursor should appear, matching the old `screencapture -C`.
    pub include_cursor: bool,
    pub format: CaptureFormat,
}

impl Default for CaptureRequest {
    fn default() -> Self {
        Self {
            display: None,
            window: None,
            region: None,
            include_cursor: true,
            format: CaptureFormat::Png,
        }
    }
}

/// Exact window bounds in global screen points, retaining fractional values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WindowCaptureBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<WindowBounds> for WindowCaptureBounds {
    fn from(bounds: WindowBounds) -> Self {
        Self {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
        }
    }
}

/// One on-screen window above the target that intersected its bounds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowOccluderInfo {
    pub window_number: u64,
    pub owner_name: Option<String>,
    pub title: Option<String>,
    pub bounds: WindowCaptureBounds,
    pub intersection: WindowCaptureBounds,
    pub alpha: f64,
    /// Only opaque occluders count toward `visible_ratio`.
    pub opaque: bool,
}

/// Visibility facts for a window-targeted capture.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowCaptureInfo {
    pub window_number: u64,
    pub title: Option<String>,
    pub owner_name: Option<String>,
    pub owner_pid: Option<i32>,
    pub process_generation: Option<u64>,
    pub layer: i32,
    pub bounds: WindowCaptureBounds,
    /// Fraction of the target bounds not covered by opaque windows above it.
    pub visible_ratio: f64,
    pub completely_occluded: bool,
    pub occluders: Vec<WindowOccluderInfo>,
}

impl WindowCaptureInfo {
    pub(crate) fn from_resolved(resolved: &ResolvedWindow) -> Option<Self> {
        let bounds = resolved.window.bounds?;
        Some(Self {
            window_number: resolved.window.window_number,
            title: resolved.window.title.clone(),
            owner_name: resolved.window.owner_name.clone(),
            owner_pid: resolved.window.owner_pid,
            process_generation: resolved.window.process_generation,
            layer: resolved.window.layer,
            bounds: bounds.into(),
            visible_ratio: resolved.occlusion.visible_ratio,
            completely_occluded: resolved.occlusion.completely_occluded,
            occluders: resolved
                .occlusion
                .occluders
                .iter()
                .map(|occluder| WindowOccluderInfo {
                    window_number: occluder.window_number,
                    owner_name: occluder.owner_name.clone(),
                    title: occluder.title.clone(),
                    bounds: occluder.bounds.into(),
                    intersection: occluder.intersection.into(),
                    alpha: occluder.alpha,
                    opaque: occluder.opaque,
                })
                .collect(),
        })
    }
}

/// One captured frame with the geometry facts a caller needs to map pixels
/// back to screen points.
#[derive(Debug, Clone)]
pub struct CaptureFrame {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub format: CaptureFormat,
    pub backend: CaptureBackendKind,
    pub display_id: Option<u32>,
    pub display_bounds: Option<Rect>,
    /// Pixel-per-point scale for the captured display, when known.
    pub scale: Option<f64>,
    pub duration_ms: u64,
    pub cursor_included: bool,
    /// Present only for a window-targeted capture.
    pub window: Option<WindowCaptureInfo>,
}

impl CaptureFrame {
    /// Convert to the adapter-facing [`Screenshot`] type (in-memory payload).
    pub fn to_screenshot(&self) -> Screenshot {
        use base64::Engine as _;
        let base64 = base64::engine::general_purpose::STANDARD.encode(&self.bytes);
        Screenshot::new(base64, self.width, self.height)
    }

    /// Diagnostics that can be attached to tool/adapter JSON without leaking
    /// pixel bytes.
    pub fn diagnostics(&self) -> Value {
        serde_json::json!({
            "backend": self.backend.as_str(),
            "display_id": self.display_id,
            "display_bounds": self.display_bounds,
            "scale": self.scale,
            "duration_ms": self.duration_ms,
            "cursor_included": self.cursor_included,
            "format": self.format.as_str(),
            "window": self.window,
        })
    }
}

/// Why a capture failed. Only [`CaptureError::Unsupported`] is allowed to
/// trigger the legacy fallback.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CaptureError {
    #[error("ScreenCaptureKit capture is unavailable: {0}")]
    Unsupported(String),
    #[error("Screen Recording permission is not granted")]
    PermissionDenied,
    #[error("screen capture produced a blank or protected frame")]
    BlankFrame,
    #[error("screen capture timed out")]
    Timeout,
    #[error("screen capture failed: {0}")]
    Failed(String),
}

impl CaptureError {
    /// Whether the capture service may retry this on the legacy backend.
    pub fn falls_back_to_legacy(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }

    /// Map to the crate's structured error vocabulary.
    pub fn into_computer_error(self) -> crate::ComputerError {
        match self {
            Self::PermissionDenied => crate::ComputerError::ScreenRecordingDenied,
            Self::BlankFrame => crate::ComputerError::BlankScreen(
                "the capture was blank (screen asleep, DRM-protected content, or no displayable \
                 pixels)"
                    .to_string(),
            ),
            Self::Timeout => crate::ComputerError::Timeout,
            Self::Unsupported(message) | Self::Failed(message) => {
                crate::ComputerError::ScreenshotFailed(message)
            }
        }
    }
}

/// One capture backend (fake for tests, ScreenCaptureKit or `screencapture`
/// in production).
#[async_trait]
pub trait MacosCaptureBackend: Send + Sync {
    async fn capture(&self, request: CaptureRequest) -> Result<CaptureFrame, CaptureError>;
}

/// Display geometry in both points and pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DisplayGeometry {
    pub display_id: u32,
    pub origin_points: (f64, f64),
    pub size_points: (f64, f64),
    pub pixel_width: u32,
    pub pixel_height: u32,
}

impl DisplayGeometry {
    pub fn scale_x(&self) -> f64 {
        if self.size_points.0 > 0.0 {
            self.pixel_width as f64 / self.size_points.0
        } else {
            1.0
        }
    }

    pub fn scale_y(&self) -> f64 {
        if self.size_points.1 > 0.0 {
            self.pixel_height as f64 / self.size_points.1
        } else {
            1.0
        }
    }

    /// The display rectangle rounded to integer screen points for metadata.
    pub fn bounds_rect(&self) -> Rect {
        Rect::new(
            self.origin_points.0.round() as i32,
            self.origin_points.1.round() as i32,
            self.size_points.0.round().max(1.0) as u32,
            self.size_points.1.round().max(1.0) as u32,
        )
    }
}

/// Where on the display the native backend should sample and how large the
/// output image must be.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CapturePlan {
    /// Display-local origin and size in points for `SCStreamConfiguration.sourceRect`.
    pub source_x: f64,
    pub source_y: f64,
    pub source_width: f64,
    pub source_height: f64,
    /// Output size in pixels.
    pub output_width: u32,
    pub output_height: u32,
    /// Window target in global points. `None` for a display capture; when
    /// present `sourceRect` is left unset so the independent-window filter
    /// streams the entire window.
    pub window_bounds: Option<WindowBounds>,
}

/// Turn a display's geometry and a global-points region into the rectangle
/// and pixel dimensions the native capture should produce.
///
/// The crop is clamped to the display; a region that does not intersect the
/// display is an error rather than an empty or full-screen picture. Pixel
/// dimensions are `round(points * scale)` using the display's own pixel size
/// over its point size, so integer Retina (2.0) and fractional display modes
/// (for example 1.5 or 1.777…) both keep their physical resolution.
pub(crate) fn plan_capture(
    geometry: &DisplayGeometry,
    region: Option<Rect>,
) -> Result<CapturePlan, CaptureError> {
    if geometry.size_points.0 <= 0.0 || geometry.size_points.1 <= 0.0 {
        return Err(CaptureError::Failed("display has non-positive point dimensions".to_string()));
    }
    if geometry.pixel_width == 0 || geometry.pixel_height == 0 {
        return Err(CaptureError::Failed("display has non-positive pixel dimensions".to_string()));
    }

    let (gx0, gy0) = geometry.origin_points;
    let gx1 = gx0 + geometry.size_points.0;
    let gy1 = gy0 + geometry.size_points.1;

    let (x0, y0, width_pts, height_pts) = match region {
        Some(region) => {
            if region.width == 0 || region.height == 0 {
                return Err(CaptureError::Failed("capture region has no area".to_string()));
            }
            let rx0 = region.x as f64;
            let ry0 = region.y as f64;
            let rx1 = rx0 + region.width as f64;
            let ry1 = ry0 + region.height as f64;
            let cx0 = rx0.max(gx0);
            let cy0 = ry0.max(gy0);
            let cx1 = rx1.min(gx1);
            let cy1 = ry1.min(gy1);
            if cx1 <= cx0 || cy1 <= cy0 {
                return Err(CaptureError::Failed(format!(
                    "capture region ({}, {} {}x{}) does not overlap display {} \
                     ({}, {} {}x{})",
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    geometry.display_id,
                    gx0,
                    gy0,
                    geometry.size_points.0,
                    geometry.size_points.1,
                )));
            }
            (cx0 - gx0, cy0 - gy0, cx1 - cx0, cy1 - cy0)
        }
        None => (0.0, 0.0, geometry.size_points.0, geometry.size_points.1),
    };

    let output_width = (width_pts * geometry.scale_x()).round().max(1.0) as u32;
    let output_height = (height_pts * geometry.scale_y()).round().max(1.0) as u32;
    Ok(CapturePlan {
        source_x: x0,
        source_y: y0,
        source_width: width_pts,
        source_height: height_pts,
        output_width,
        output_height,
        window_bounds: None,
    })
}

/// Plan a whole-window capture from exact window bounds in global points.
///
/// The output pixels use the scale of the display the window overlaps most,
/// matching how a window's backing surface is sized. No top-left offset is
/// needed because an independent-window `SCContentFilter` streams the whole
/// window and `sourceRect` stays unset.
pub(crate) fn plan_window_capture(
    bounds: &WindowBounds,
    geometry: &DisplayGeometry,
) -> Result<CapturePlan, CaptureError> {
    if geometry.size_points.0 <= 0.0 || geometry.size_points.1 <= 0.0 {
        return Err(CaptureError::Failed("display has non-positive point dimensions".to_string()));
    }
    if geometry.pixel_width == 0 || geometry.pixel_height == 0 {
        return Err(CaptureError::Failed("display has non-positive pixel dimensions".to_string()));
    }
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return Err(CaptureError::Failed("window has non-positive point dimensions".to_string()));
    }
    let output_width = (bounds.width * geometry.scale_x()).round().max(1.0) as u32;
    let output_height = (bounds.height * geometry.scale_y()).round().max(1.0) as u32;
    Ok(CapturePlan {
        source_x: 0.0,
        source_y: 0.0,
        source_width: bounds.width,
        source_height: bounds.height,
        output_width,
        output_height,
        window_bounds: Some(*bounds),
    })
}

fn display_point_bounds(geometry: &DisplayGeometry) -> WindowBounds {
    WindowBounds {
        x: geometry.origin_points.0,
        y: geometry.origin_points.1,
        width: geometry.size_points.0,
        height: geometry.size_points.1,
    }
}

/// Pick the active display with the largest intersection with a window.
/// Ties keep the earlier display (main display first).
pub(crate) fn select_display_for_window(
    bounds: &WindowBounds,
    displays: &[DisplayGeometry],
) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, display) in displays.iter().enumerate() {
        let overlap = bounds.overlap_area(&display_point_bounds(display));
        if overlap > 0.0 && best.is_none_or(|(_, best_overlap)| overlap > best_overlap) {
            best = Some((index, overlap));
        }
    }
    best.map(|(index, _)| index)
}

// ---------------------------------------------------------------------------
// CoreFoundation / CoreGraphics / ImageIO FFI
// ---------------------------------------------------------------------------

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> *mut c_void;
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFDataGetLength(data: *const c_void) -> isize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGImageGetWidth(image: *const c_void) -> usize;
    fn CGImageGetHeight(image: *const c_void) -> usize;
    fn CGImageGetDataProvider(image: *const c_void) -> *mut c_void;
    fn CGImageGetBitsPerPixel(image: *const c_void) -> usize;
    fn CGImageGetBytesPerRow(image: *const c_void) -> usize;
    fn CGDataProviderCopyData(provider: *const c_void) -> *mut c_void;
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageDestinationCreateWithData(
        data: *mut c_void,
        image_type: *const c_void,
        count: usize,
        options: *const c_void,
    ) -> *mut c_void;
    fn CGImageDestinationAddImage(
        destination: *mut c_void,
        image: *const c_void,
        properties: *const c_void,
    );
    fn CGImageDestinationFinalize(destination: *mut c_void) -> bool;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetImageBuffer(sample_buffer: *const c_void) -> *mut c_void;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTCreateCGImageFromCVPixelBuffer(
        pixel_buffer: *mut c_void,
        options: *const c_void,
        image_out: *mut *mut c_void,
    ) -> i32;
}

extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}

const RTLD_LAZY: c_int = 0x1;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

/// Load ScreenCaptureKit once, without linking it strongly.
///
/// A strong link to ScreenCaptureKit makes older macOS refuse to launch the
/// binary at all. `dlopen` lets the class lookup fail cleanly and route to the
/// legacy backend instead. The handle is intentionally kept for the process
/// lifetime: unloading a framework with live Objective-C classes is unsafe.
fn load_screen_capture_kit() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        // SAFETY: the path is a static NUL-terminated string. A null return
        // means the framework is unavailable on this macOS; the handle is
        // never closed, so it cannot dangle.
        let handle = unsafe {
            dlopen(
                c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit".as_ptr(),
                RTLD_LAZY,
            )
        };
        !handle.is_null()
    })
}

/// Active display IDs with the main display first, followed by the other
/// active displays in CoreGraphics enumeration order.
fn native_active_display_ids() -> Result<(u32, Vec<u32>), CaptureError> {
    // SAFETY: the call takes a fixed array and writes at most its length;
    // `count` is only read after a successful CGError.
    unsafe {
        let main = CGMainDisplayID();
        if main == 0 {
            return Err(CaptureError::Failed(
                "no active main display was reported by CoreGraphics".to_string(),
            ));
        }
        const MAX_DISPLAYS: usize = 16;
        let mut ids = [0u32; MAX_DISPLAYS];
        let mut count: u32 = 0;
        let err = CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count);
        if err != 0 {
            return Err(CaptureError::Failed(format!(
                "CoreGraphics could not enumerate displays (CGError {err})"
            )));
        }
        let mut ordered = Vec::with_capacity((count as usize).min(MAX_DISPLAYS).saturating_add(1));
        ordered.push(main);
        for id in ids[..(count as usize).min(MAX_DISPLAYS)].iter().copied() {
            if id != 0 && !ordered.contains(&id) {
                ordered.push(id);
            }
        }
        Ok((main, ordered))
    }
}

fn native_geometry_for_display_id(target: u32) -> Result<DisplayGeometry, CaptureError> {
    // SAFETY: every call below takes plain integers and returns values or a
    // +1 CGDisplayModeRef that is released before returning.
    unsafe {
        let bounds = CGDisplayBounds(target);
        let (width_pts, height_pts) = (bounds.size.width, bounds.size.height);
        if width_pts <= 0.0 || height_pts <= 0.0 {
            return Err(CaptureError::Failed(format!(
                "display {target} has invalid bounds {width_pts}x{height_pts}"
            )));
        }

        let mode = CGDisplayCopyDisplayMode(target);
        let (pixel_width, pixel_height) = if mode.is_null() {
            (width_pts.round().max(1.0) as u32, height_pts.round().max(1.0) as u32)
        } else {
            let w = CGDisplayModeGetPixelWidth(mode);
            let h = CGDisplayModeGetPixelHeight(mode);
            CGDisplayModeRelease(mode);
            if w == 0 || h == 0 {
                (width_pts.round().max(1.0) as u32, height_pts.round().max(1.0) as u32)
            } else {
                (w as u32, h as u32)
            }
        };

        Ok(DisplayGeometry {
            display_id: target,
            origin_points: (bounds.origin.x, bounds.origin.y),
            size_points: (width_pts, height_pts),
            pixel_width,
            pixel_height,
        })
    }
}

fn native_display_geometry(display: Option<u32>) -> Result<DisplayGeometry, CaptureError> {
    let (main, active) = native_active_display_ids()?;
    let requested = display.unwrap_or(1);
    let target = match requested {
        // Keep the historical meaning: `0` and `1` both select the main
        // display, matching `screencapture -D` numbering.
        0 | 1 => main,
        number => {
            let index = (number as usize).checked_sub(1).ok_or_else(|| {
                CaptureError::Failed(format!("display number {number} is invalid"))
            })?;
            *active.get(index).ok_or_else(|| {
                CaptureError::Failed(format!("display number {number} is not available"))
            })?
        }
    };
    native_geometry_for_display_id(target)
}

/// Geometry for every active display, main display first.
fn native_display_geometries() -> Result<Vec<DisplayGeometry>, CaptureError> {
    let (_main, active) = native_active_display_ids()?;
    let mut displays = Vec::with_capacity(active.len());
    for id in active {
        if let Ok(geometry) = native_geometry_for_display_id(id) {
            displays.push(geometry);
        }
    }
    if displays.is_empty() {
        return Err(CaptureError::Failed("no active display reported usable geometry".to_string()));
    }
    Ok(displays)
}

/// The active display's geometry as plain values, exposed for observation
/// bindings and preflight (no CG handles cross the boundary).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CaptureDisplayGeometry {
    pub display_id: u32,
    pub bounds: Rect,
    pub pixel_width: u32,
    pub pixel_height: u32,
}

/// Probe the geometry of the display a request would capture (main display
/// when `display` is `None`). Blocking CoreGraphics calls; callers run it off
/// the async worker or inside the bounded preflight worker.
pub(crate) fn display_geometry_snapshot(
    display: Option<u32>,
) -> Result<CaptureDisplayGeometry, CaptureError> {
    let geometry = native_display_geometry(display)?;
    Ok(CaptureDisplayGeometry {
        display_id: geometry.display_id,
        bounds: geometry.bounds_rect(),
        pixel_width: geometry.pixel_width,
        pixel_height: geometry.pixel_height,
    })
}

/// A retained CGImageRef that releases exactly once.
struct OwnedCgImage(*mut c_void);

// SAFETY: a CGImageRef is an immutable CoreFoundation object and
// `CFRelease` is safe to call from any thread. The frame is moved from the
// SCStream sample callback to the capture worker and never shared mutably.
unsafe impl Send for OwnedCgImage {}

impl OwnedCgImage {
    /// Take ownership of a +1 reference the caller already retained.
    ///
    /// # Safety
    /// `ptr` must be a non-null `CGImageRef` with one retain count owned by
    /// the caller, and must not be released anywhere else.
    unsafe fn from_retained(ptr: *mut c_void) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for OwnedCgImage {
    fn drop(&mut self) {
        // SAFETY: we own the +1 reference recorded in `from_retained`.
        unsafe { CFRelease(self.0) };
    }
}

/// Whether a raw pixel buffer is entirely black in its colour channels.
///
/// `bits_per_pixel` is inspected so the alpha byte is ignored: an opaque
/// black BGRA frame is `[0, 0, 0, 255]` and must count as black. Only a
/// bounded sample of pixels is read (at most 4096 spread over the image),
/// which is enough to catch the uniform black frame macOS returns for DRM
/// content, a sleeping display or a denied capture without scanning a 6K
/// framebuffer.
pub(crate) fn raw_frame_is_black(
    bytes: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    bits_per_pixel: usize,
) -> bool {
    let bytes_per_pixel = bits_per_pixel / 8;
    if width == 0 || height == 0 || bytes_per_pixel < 3 || bytes.is_empty() {
        // Unknown layout: cannot establish that the frame is black.
        return false;
    }
    let row_bytes = match width.checked_mul(bytes_per_pixel) {
        Some(v) => v,
        None => return false,
    };
    if bytes_per_row < row_bytes {
        return false;
    }
    let total_bytes = match bytes_per_row.checked_mul(height) {
        Some(v) => v,
        None => return false,
    };
    if bytes.len() < total_bytes {
        return false;
    }
    let colour_bytes = if bytes_per_pixel >= 6 {
        // 16-bit/float formats: reject if all RGB high/low bytes are zero.
        6
    } else {
        3
    };
    let pixel_count = width.saturating_mul(height);
    if pixel_count == 0 {
        return false;
    }
    let samples = pixel_count.min(4096);
    let step = (pixel_count / samples).max(1);

    let is_black = |pixel_index: usize| -> bool {
        let y = pixel_index / width;
        let x = pixel_index % width;
        let offset = y * bytes_per_row + x * bytes_per_pixel;
        bytes[offset..offset + colour_bytes].iter().all(|b| *b == 0)
    };

    let mut checked = 0usize;
    let mut index = 0usize;
    while index < pixel_count {
        if !is_black(index) {
            return false;
        }
        checked += 1;
        index += step;
    }
    // Always include the last pixel so a non-black strip at the end is seen.
    if checked == 0 || !is_black(pixel_count - 1) {
        return false;
    }
    true
}

fn cg_image_is_black(image: *mut c_void) -> bool {
    // SAFETY: image is a live CGImageRef for the duration of this call.
    unsafe {
        let provider = CGImageGetDataProvider(image);
        if provider.is_null() {
            return false;
        }
        let data = CGDataProviderCopyData(provider);
        if data.is_null() {
            return false;
        }
        let ptr = CFDataGetBytePtr(data);
        let len = CFDataGetLength(data);
        let black = if ptr.is_null() || len <= 0 {
            false
        } else {
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            raw_frame_is_black(
                slice,
                CGImageGetWidth(image),
                CGImageGetHeight(image),
                CGImageGetBytesPerRow(image),
                CGImageGetBitsPerPixel(image),
            )
        };
        CFRelease(data);
        black
    }
}

fn encode_cg_image(image: *mut c_void, format: CaptureFormat) -> Result<Vec<u8>, CaptureError> {
    let uti = match format {
        CaptureFormat::Png => c"public.png",
        CaptureFormat::Jpeg => c"public.jpeg",
    };
    // SAFETY: data and type_string are +1 CF objects released below; image is
    // borrowed and outlives this call.
    unsafe {
        let data = CFDataCreateMutable(std::ptr::null(), 0);
        if data.is_null() {
            return Err(CaptureError::Failed(
                "could not allocate an image data buffer".to_string(),
            ));
        }
        let type_string =
            CFStringCreateWithCString(std::ptr::null(), uti.as_ptr(), CF_STRING_ENCODING_UTF8);
        if type_string.is_null() {
            CFRelease(data);
            return Err(CaptureError::Failed(
                "could not create the image type identifier".to_string(),
            ));
        }
        let destination = CGImageDestinationCreateWithData(data, type_string, 1, std::ptr::null());
        let result = if destination.is_null() {
            Err(CaptureError::Failed("could not create an image destination".to_string()))
        } else {
            CGImageDestinationAddImage(destination, image, std::ptr::null());
            if !CGImageDestinationFinalize(destination) {
                Err(CaptureError::Failed("could not encode the captured image".to_string()))
            } else {
                let length = CFDataGetLength(data);
                let ptr = CFDataGetBytePtr(data);
                if length <= 0 || ptr.is_null() {
                    Err(CaptureError::Failed("the encoded capture was empty".to_string()))
                } else {
                    Ok(std::slice::from_raw_parts(ptr, length as usize).to_vec())
                }
            }
        };
        if !destination.is_null() {
            CFRelease(destination);
        }
        CFRelease(type_string);
        CFRelease(data);
        result
    }
}

// ---------------------------------------------------------------------------
// ScreenCaptureKit backend
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum SckFailure {
    Permission(String),
    Other { code: isize, message: String },
}

impl SckFailure {
    fn from_error(code: isize, message: String) -> Self {
        if sck_error_is_permission(code, &message) {
            Self::Permission(message)
        } else {
            Self::Other { code, message }
        }
    }

    fn into_capture_error(self) -> CaptureError {
        match self {
            Self::Permission(message) => {
                let _ = message;
                CaptureError::PermissionDenied
            }
            Self::Other { code, message } => CaptureError::Failed(if message.trim().is_empty() {
                format!("ScreenCaptureKit error {code}")
            } else {
                format!("ScreenCaptureKit error {code}: {message}")
            }),
        }
    }
}

/// ScreenCaptureKit error code for a declined Screen Recording grant and
/// message spellings the framework uses for the same condition.
pub(crate) fn sck_error_is_permission(code: isize, message: &str) -> bool {
    if code == -3801 {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("declined")
        || lower.contains("permission")
        || lower.contains("not authorized")
        || lower.contains("not permitted")
}

/// Describe an NSError argument from a completion block.
///
/// # Safety
/// `error` must be null or a valid NSError pointer for the call duration.
unsafe fn describe_nserror(error: *mut AnyObject) -> (isize, String) {
    if error.is_null() {
        return (0, "ScreenCaptureKit reported an error".to_string());
    }
    let code: isize = msg_send![error, code];
    let description: *mut AnyObject = msg_send![error, localizedDescription];
    if description.is_null() {
        return (code, format!("ScreenCaptureKit error {code}"));
    }
    let utf8: *const c_char = msg_send![description, UTF8String];
    if utf8.is_null() {
        return (code, format!("ScreenCaptureKit error {code}"));
    }
    let text = CStr::from_ptr(utf8).to_string_lossy().into_owned();
    (code, text)
}

/// A completion block may be invoked on ScreenCaptureKit's queue with no
/// autorelease pool of ours; make sure the pool covers our own messaging.
fn fetch_shareable_content(timeout: Duration) -> Result<Retained<AnyObject>, CaptureError> {
    if !load_screen_capture_kit() {
        return Err(CaptureError::Unsupported(
            "ScreenCaptureKit framework is unavailable on this macOS".to_string(),
        ));
    }
    let Some(cls) = AnyClass::get(c"SCShareableContent") else {
        return Err(CaptureError::Unsupported(
            "SCShareableContent is unavailable on this macOS".to_string(),
        ));
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let block = RcBlock::new(move |content: *mut AnyObject, error: *mut AnyObject| {
        let outcome = autoreleasepool(|_| {
            if content.is_null() {
                // SAFETY: error is the NSError argument passed to this block.
                let (code, message) = unsafe { describe_nserror(error) };
                Err(SckFailure::from_error(code, message))
            } else {
                // The callback argument is +0; retain +1 before handing the
                // pointer across the channel.
                // SAFETY: content is a live SCShareableContent object.
                unsafe { Retained::retain(content) }
                    .map(|retained| Retained::into_raw(retained) as usize)
                    .ok_or_else(|| {
                        SckFailure::from_error(0, "content object unavailable".to_string())
                    })
            }
        });
        if let Err(mpsc::SendError(Ok(raw))) = tx.send(outcome) {
            // The receiver is gone (the capture already timed out). Release
            // the +1 reference the callback took rather than leaking it.
            // SAFETY: raw was the retained pointer produced just above.
            drop(unsafe { Retained::<AnyObject>::from_raw(raw as *mut AnyObject) });
        }
    });
    let block_ref: &DynBlock<dyn Fn(*mut AnyObject, *mut AnyObject)> = &block;
    // SAFETY: selector and block argument type match the SCShareableContent
    // declaration. The block is copied by the method before it returns.
    let _: () = unsafe { msg_send![cls, getShareableContentWithCompletionHandler: block_ref] };
    let result = match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return Err(CaptureError::Timeout);
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(CaptureError::Failed(
                "ScreenCaptureKit shareable-content callback stopped".to_string(),
            ));
        }
    };
    let raw = result.map_err(SckFailure::into_capture_error)?;
    let ptr = raw as *mut AnyObject;
    // SAFETY: raw is the +1 retained pointer sent by the callback exactly once.
    unsafe { Retained::from_raw(ptr) }.ok_or_else(|| {
        CaptureError::Failed("ScreenCaptureKit returned a null content object".to_string())
    })
}

fn remaining(deadline: Instant) -> Result<Duration, CaptureError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(CaptureError::Timeout)
}

fn create_content_filter(
    content: &Retained<AnyObject>,
    display_id: u32,
) -> Result<Retained<AnyObject>, CaptureError> {
    let Some(filter_cls) = AnyClass::get(c"SCContentFilter") else {
        return Err(CaptureError::Unsupported(
            "SCContentFilter is unavailable on this macOS".to_string(),
        ));
    };
    let Some(array_cls) = AnyClass::get(c"NSArray") else {
        return Err(CaptureError::Failed("Foundation NSArray is unavailable".to_string()));
    };
    // SAFETY: content is a live SCShareableContent object; the getters return
    // valid Objective-C objects, each retained before use.
    unsafe {
        let displays: *mut AnyObject = msg_send![content, displays];
        let displays = Retained::retain(displays).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned no display list".to_string())
        })?;
        let count: usize = msg_send![&*displays, count];
        let mut wanted: Option<Retained<AnyObject>> = None;
        for index in 0..count {
            let display: *mut AnyObject = msg_send![&*displays, objectAtIndex: index];
            let Some(display) = Retained::retain(display) else {
                continue;
            };
            let id: u32 = msg_send![&*display, displayID];
            if id == display_id {
                wanted = Some(display);
                break;
            }
        }
        let display = wanted.ok_or_else(|| {
            CaptureError::Failed(format!(
                "display {display_id} is not available for ScreenCaptureKit capture"
            ))
        })?;
        let empty: *mut AnyObject = msg_send![array_cls, array];
        let empty = Retained::retain(empty).ok_or_else(|| {
            CaptureError::Failed("could not create an empty window exclusion list".to_string())
        })?;
        let allocated: *mut AnyObject = msg_send![filter_cls, alloc];
        if allocated.is_null() {
            return Err(CaptureError::Failed("could not allocate an SCContentFilter".to_string()));
        }
        let filter: *mut AnyObject = msg_send![
            allocated,
            initWithDisplay: &*display,
            excludingWindows: &*empty
        ];
        if filter.is_null() {
            // The init did not consume a returned object; release the
            // allocation we own.
            let _ = Retained::from_raw(allocated);
            return Err(CaptureError::Failed(
                "could not create an SCContentFilter for the display".to_string(),
            ));
        }
        Retained::from_raw(filter).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned a null content filter".to_string())
        })
    }
}

/// Which ScreenCaptureKit single-frame mechanism is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SckNativePath {
    /// macOS 14+: one-shot `SCScreenshotManager`.
    ScreenshotManager,
    /// macOS 12.3–13: a short-lived `SCStream` stopped after its first frame.
    Stream,
    /// Before 12.3 (or classes missing): the caller may use `screencapture`.
    Unsupported,
}

/// Choose the single-frame mechanism from what the runtime actually exposes.
pub(crate) fn select_sck_path(
    screenshot_manager_available: bool,
    stream_available: bool,
) -> SckNativePath {
    if screenshot_manager_available {
        SckNativePath::ScreenshotManager
    } else if stream_available {
        SckNativePath::Stream
    } else {
        SckNativePath::Unsupported
    }
}

/// The subset of `SCStreamConfiguration` that differs by macOS version.
///
/// `preservesAspectRatio` arrived in macOS 14 and `ignoreShadowsSingleWindow`
/// in 14 too. Sending either selector on 12.3–13 raises an unrecognized
/// selector exception, so the caller only applies them when the runtime class
/// responds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StreamConfigSpec {
    pub width: u32,
    pub height: u32,
    /// `None` for an independent-window capture: the entire window is streamed.
    pub source_rect: Option<(f64, f64, f64, f64)>,
    pub shows_cursor: bool,
    pub scales_to_fit: bool,
    pub preserves_aspect_ratio: Option<bool>,
    pub ignore_shadows_single_window: Option<bool>,
}

/// Plan the stream configuration attributes for a capture plan.
///
/// A window capture leaves `sourceRect` unset because its independent-window
/// filter already selects exactly that window; a display capture passes the
/// display-local crop rectangle. `showsCursor` carries the request's cursor
/// choice. `preservesAspectRatio = false` is requested only when supported so
/// the planner's exact output pixels are not letterboxed; older systems keep
/// the framework's aspect-preserving default. Shadows are excluded for a
/// window capture only on systems that expose the 14+ property, so the
/// captured bounds match the CGWindowID bounds used for scaling.
pub(crate) fn plan_stream_configuration(
    plan: &CapturePlan,
    include_cursor: bool,
    supports_preserves_aspect_ratio: bool,
    supports_ignore_shadows_single_window: bool,
) -> StreamConfigSpec {
    let is_window = plan.window_bounds.is_some();
    StreamConfigSpec {
        width: plan.output_width,
        height: plan.output_height,
        source_rect: (!is_window).then_some((
            plan.source_x,
            plan.source_y,
            plan.source_width,
            plan.source_height,
        )),
        shows_cursor: include_cursor,
        scales_to_fit: true,
        preserves_aspect_ratio: supports_preserves_aspect_ratio.then_some(false),
        ignore_shadows_single_window: (is_window && supports_ignore_shadows_single_window)
            .then_some(true),
    }
}

/// Whether a live Objective-C object responds to `selector`.
unsafe fn object_responds_to(object: &AnyObject, selector: &CStr) -> bool {
    let selector = Sel::register(selector);
    let responds: ObjcBool = msg_send![object, respondsToSelector: selector];
    responds.as_bool()
}

/// One shareable window as ScreenCaptureKit sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ScWindowSnapshot {
    pub window_id: u32,
    pub on_screen: bool,
    pub bounds: WindowBounds,
}

/// Maximum difference between the CGWindowList bounds used to plan and
/// resolve visibility and ScreenCaptureKit's own window frame. A larger
/// difference means the window moved between the two snapshots, so capturing
/// it at the planned pixel size would return a mis-scaled frame.
const SC_WINDOW_FRAME_TOLERANCE: f64 = 1.0;

/// Pick ScreenCaptureKit's window matching the resolved `CGWindowID` and
/// verify it is still on-screen with the bounds the capture was planned from.
/// Pure so mismatch/visibility refusal is testable without TCC.
pub(crate) fn select_sc_window(
    snapshots: &[ScWindowSnapshot],
    window_number: u64,
    bounds: &WindowBounds,
) -> Result<usize, CaptureError> {
    let expected_id = u32::try_from(window_number).map_err(|_| {
        CaptureError::Failed(format!("window ID {window_number} does not fit a CGWindowID"))
    })?;
    let index = snapshots
        .iter()
        .position(|snapshot| snapshot.window_id == expected_id)
        .ok_or_else(|| {
            CaptureError::Failed(format!(
                "window #{window_number} is not in ScreenCaptureKit's shareable content"
            ))
        })?;
    let snapshot = snapshots[index];
    if !snapshot.on_screen {
        return Err(CaptureError::Failed(format!("window #{window_number} is not on screen")));
    }
    if !snapshot
        .bounds
        .matches_within(bounds, SC_WINDOW_FRAME_TOLERANCE)
    {
        return Err(CaptureError::Failed(format!(
            "window #{window_number} moved or resized between listing and capture"
        )));
    }
    Ok(index)
}

/// ScreenCaptureKit windows and their retained Objective-C objects.
struct ShareableWindows {
    snapshots: Vec<ScWindowSnapshot>,
    objects: Vec<Retained<AnyObject>>,
}

fn read_shareable_windows(content: &Retained<AnyObject>) -> Result<ShareableWindows, CaptureError> {
    // SAFETY: content is a live SCShareableContent object; `windows` is an
    // NSArray of SCWindow objects. Each element is retained before crossing
    // the array's lifetime, and every getter used below is macOS 12.3+.
    unsafe {
        let windows: *mut AnyObject = msg_send![content, windows];
        let windows = Retained::retain(windows).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned no window list".to_string())
        })?;
        let count: usize = msg_send![&*windows, count];
        let mut snapshots = Vec::with_capacity(count);
        let mut objects = Vec::with_capacity(count);
        for index in 0..count {
            let window: *mut AnyObject = msg_send![&*windows, objectAtIndex: index];
            let Some(window) = Retained::retain(window) else {
                return Err(CaptureError::Failed(
                    "ScreenCaptureKit returned a null window entry".to_string(),
                ));
            };
            let window_id: u32 = msg_send![&*window, windowID];
            let on_screen_raw: ObjcBool = msg_send![&*window, isOnScreen];
            let frame: CGRect = msg_send![&*window, frame];
            snapshots.push(ScWindowSnapshot {
                window_id,
                on_screen: on_screen_raw.as_bool(),
                bounds: WindowBounds {
                    x: frame.origin.x,
                    y: frame.origin.y,
                    width: frame.size.width,
                    height: frame.size.height,
                },
            });
            objects.push(window);
        }
        Ok(ShareableWindows { snapshots, objects })
    }
}

/// Create an independent-window content filter for the resolved window.
///
/// The window is located by `CGWindowID` in ScreenCaptureKit's snapshot and
/// must still be on-screen with the same bounds; the filter then streams that
/// window alone, so other windows (including those that occluded it) are not
/// composited into the result.
fn create_window_content_filter(
    content: &Retained<AnyObject>,
    window_number: u64,
    bounds: &WindowBounds,
) -> Result<Retained<AnyObject>, CaptureError> {
    let Some(filter_cls) = AnyClass::get(c"SCContentFilter") else {
        return Err(CaptureError::Unsupported(
            "SCContentFilter is unavailable on this macOS".to_string(),
        ));
    };
    let shareable = read_shareable_windows(content)?;
    let index = select_sc_window(&shareable.snapshots, window_number, bounds)?;
    let window = &shareable.objects[index];
    // SAFETY: window is a retained SCWindow from the shareable content;
    // `initWithDesktopIndependentWindow:` is available since macOS 12.3.
    unsafe {
        let allocated: *mut AnyObject = msg_send![filter_cls, alloc];
        if allocated.is_null() {
            return Err(CaptureError::Failed("could not allocate an SCContentFilter".to_string()));
        }
        let filter: *mut AnyObject =
            msg_send![allocated, initWithDesktopIndependentWindow: &**window];
        if filter.is_null() {
            let _ = Retained::from_raw(allocated);
            return Err(CaptureError::Failed(format!(
                "could not create an independent-window SCContentFilter for window #{window_number}"
            )));
        }
        Retained::from_raw(filter).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned a null content filter".to_string())
        })
    }
}

fn create_stream_configuration(
    plan: &CapturePlan,
    include_cursor: bool,
) -> Result<Retained<AnyObject>, CaptureError> {
    let Some(config_cls) = AnyClass::get(c"SCStreamConfiguration") else {
        return Err(CaptureError::Unsupported(
            "SCStreamConfiguration is unavailable on this macOS".to_string(),
        ));
    };
    // SAFETY: dynamic message sends target a live object we own; sizes are
    // plain integers and the rect uses the ABI-compatible CGRect type. The two
    // version-gated setters are sent only after checking respondsToSelector.
    unsafe {
        let allocated: *mut AnyObject = msg_send![config_cls, alloc];
        if allocated.is_null() {
            return Err(CaptureError::Failed(
                "could not allocate an SCStreamConfiguration".to_string(),
            ));
        }
        let initialized: *mut AnyObject = msg_send![allocated, init];
        if initialized.is_null() {
            let _ = Retained::from_raw(allocated);
            return Err(CaptureError::Failed(
                "could not initialize an SCStreamConfiguration".to_string(),
            ));
        }
        let config = Retained::from_raw(initialized).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned a null configuration".to_string())
        })?;
        let supports_preserves_aspect_ratio =
            object_responds_to(&config, c"setPreservesAspectRatio:");
        let supports_ignore_shadows_single_window =
            object_responds_to(&config, c"setIgnoreShadowsSingleWindow:");
        let spec = plan_stream_configuration(
            plan,
            include_cursor,
            supports_preserves_aspect_ratio,
            supports_ignore_shadows_single_window,
        );
        let _: () = msg_send![&*config, setWidth: spec.width as usize];
        let _: () = msg_send![&*config, setHeight: spec.height as usize];
        if let Some((x, y, width, height)) = spec.source_rect {
            let source_rect = CGRect::new(CGPoint::new(x, y), CGSize::new(width, height));
            let _: () = msg_send![&*config, setSourceRect: source_rect];
        }
        let _: () = msg_send![&*config, setShowsCursor: ObjcBool::new(spec.shows_cursor)];
        let _: () = msg_send![&*config, setScalesToFit: ObjcBool::new(spec.scales_to_fit)];
        // A display-bound capture must keep the exact output pixels the
        // planner chose, including fractional display scales; letterboxing
        // would change the dimensions the caller maps back to points.
        if let Some(preserves) = spec.preserves_aspect_ratio {
            let _: () = msg_send![
                &*config,
                setPreservesAspectRatio: ObjcBool::new(preserves)
            ];
        }
        if let Some(ignore_shadows) = spec.ignore_shadows_single_window {
            let _: () = msg_send![
                &*config,
                setIgnoreShadowsSingleWindow: ObjcBool::new(ignore_shadows)
            ];
        }
        Ok(config)
    }
}

// Output protocol for a short-lived `SCStream` on macOS 12.3–13.
// ScreenCaptureKit only delivers frames through an `SCStreamOutput` object;
// `SCScreenshotManager` (14+) did not exist yet. The required callback is
// `stream:didOutputSampleBuffer:ofType:`.
// SAFETY: the only implementation is `StreamOutputHandler` below, whose
// `#[unsafe(method(...))]` matches this required selector signature.
extern_protocol!(
    #[allow(clippy::missing_safety_doc)]
    unsafe trait SCStreamOutput: NSObjectProtocol {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            stream: &AnyObject,
            sample_buffer: *mut c_void,
            output_type: isize,
        );
    }
);

type StreamSample = Result<OwnedCgImage, SckFailure>;

#[derive(Debug)]
struct StreamOutputIvars {
    /// Taken by the first screen callback so only one frame crosses the
    /// channel and later callbacks are no-ops.
    sender: Mutex<Option<mpsc::SyncSender<StreamSample>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SyscityScreenCaptureStreamOutput"]
    #[ivars = StreamOutputIvars]
    struct StreamOutputHandler;

    unsafe impl NSObjectProtocol for StreamOutputHandler {}

    unsafe impl SCStreamOutput for StreamOutputHandler {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output_sample_buffer(
            &self,
            _stream: &AnyObject,
            sample_buffer: *mut c_void,
            output_type: isize,
        ) {
            // SCStreamOutputTypeScreen is the first (zero) enum case.
            const SC_STREAM_OUTPUT_TYPE_SCREEN: isize = 0;
            if output_type != SC_STREAM_OUTPUT_TYPE_SCREEN {
                return;
            }
            let sender = {
                let mut guard = self
                    .ivars()
                    .sender
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.take()
            };
            let Some(sender) = sender else {
                return;
            };
            // The sample callback runs on a dispatch queue without an
            // autorelease pool of its own.
            let outcome = autoreleasepool(|_| stream_image_from_sample_buffer(sample_buffer));
            if sender.send(outcome).is_err() {
                // Receiver gone (capture deadline): dropping the SendError
                // drops the OwnedCgImage and releases its CGImageRef.
            }
        }
    }
);

fn new_stream_output_handler(
    sender: mpsc::SyncSender<StreamSample>,
) -> Retained<StreamOutputHandler> {
    let handler = StreamOutputHandler::alloc().set_ivars(StreamOutputIvars {
        sender: Mutex::new(Some(sender)),
    });
    // SAFETY: NSObject's init returns the same initialized object; the
    // allocated +1 reference transfers to the returned Retained.
    unsafe { msg_send![super(handler), init] }
}

/// Convert the first screen sample buffer into a retained CGImage.
fn stream_image_from_sample_buffer(sample_buffer: *mut c_void) -> StreamSample {
    // SAFETY: ScreenCaptureKit passes a live CMSampleBufferRef to this
    // callback; we only read its image buffer and create one retained CGImage
    // while the sample buffer is alive. VTCreateCGImageFromCVPixelBuffer
    // documents that it may retain the pixel buffer for the CGImage lifetime.
    unsafe {
        if sample_buffer.is_null() {
            return Err(SckFailure::Other {
                code: 0,
                message: "ScreenCaptureKit delivered a null sample buffer".to_string(),
            });
        }
        let pixel_buffer = CMSampleBufferGetImageBuffer(sample_buffer as *const c_void);
        if pixel_buffer.is_null() {
            return Err(SckFailure::Other {
                code: 0,
                message: "ScreenCaptureKit sample buffer had no image buffer".to_string(),
            });
        }
        let mut image: *mut c_void = std::ptr::null_mut();
        let status = VTCreateCGImageFromCVPixelBuffer(pixel_buffer, std::ptr::null(), &mut image);
        if status != 0 {
            return Err(SckFailure::Other {
                code: status as isize,
                message: format!(
                    "VideoToolbox could not decode the stream frame (status {status})"
                ),
            });
        }
        OwnedCgImage::from_retained(image).ok_or_else(|| SckFailure::Other {
            code: 0,
            message: "VideoToolbox returned a null image".to_string(),
        })
    }
}

/// Bounded grace period for `stopCaptureWithCompletionHandler:` after the
/// first frame (or a failed start). Leaves room inside the 12 s native
/// deadline for the capture worker's overall 15 s service timeout.
const STREAM_STOP_GRACE: Duration = Duration::from_secs(1);

fn wait_stream_callback<T>(
    rx: &mpsc::Receiver<Result<T, SckFailure>>,
    deadline: Instant,
    action: &str,
) -> Result<T, CaptureError> {
    match rx.recv_timeout(remaining(deadline)?) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(failure)) => Err(failure.into_capture_error()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(CaptureError::Failed(format!("ScreenCaptureKit {action} callback stopped")))
        }
    }
}

fn start_stream_capture(
    stream: &Retained<AnyObject>,
    deadline: Instant,
) -> Result<(), CaptureError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let block = RcBlock::new(move |error: *mut AnyObject| {
        let outcome = autoreleasepool(|_| {
            if error.is_null() {
                Ok(())
            } else {
                // SAFETY: error is the NSError argument supplied by
                // ScreenCaptureKit for the duration of this block.
                let (code, message) = unsafe { describe_nserror(error) };
                Err(SckFailure::from_error(code, message))
            }
        });
        if tx.send(outcome).is_err() {
            // Receiver stopped waiting (deadline); no resources in outcome.
        }
    });
    let block_ref: &DynBlock<dyn Fn(*mut AnyObject)> = &block;
    // SAFETY: selector and block signature match
    // `startCaptureWithCompletionHandler:` (macOS 12.3+).
    let _: () = unsafe { msg_send![&**stream, startCaptureWithCompletionHandler: block_ref] };
    wait_stream_callback(&rx, deadline, "start")
}

/// Stop a stream and wait a bounded time for its completion callback.
///
/// Failures are logged rather than silently dropped, but never replace the
/// capture result: the frame (or start error) is what the caller needs.
fn stop_stream_capture(stream: &Retained<AnyObject>, deadline: Instant) {
    let (tx, rx) = mpsc::sync_channel(1);
    let block = RcBlock::new(move |error: *mut AnyObject| {
        let outcome = autoreleasepool(|_| {
            if error.is_null() {
                Ok(())
            } else {
                // SAFETY: error is the NSError argument supplied by
                // ScreenCaptureKit for the duration of this block.
                let (code, message) = unsafe { describe_nserror(error) };
                Err(SckFailure::from_error(code, message))
            }
        });
        if tx.send(outcome).is_err() {
            // Receiver timed out waiting for stop; nothing is leaked here.
        }
    });
    let block_ref: &DynBlock<dyn Fn(*mut AnyObject)> = &block;
    // SAFETY: selector and block signature match
    // `stopCaptureWithCompletionHandler:` (macOS 12.3+).
    let _: () = unsafe { msg_send![&**stream, stopCaptureWithCompletionHandler: block_ref] };
    let wait = match remaining(deadline) {
        Ok(time_left) => time_left.min(STREAM_STOP_GRACE),
        Err(_) => STREAM_STOP_GRACE,
    };
    match rx.recv_timeout(wait) {
        Ok(Ok(())) => {}
        Ok(Err(failure)) => {
            warn!(error = ?failure, "ScreenCaptureKit stopCapture reported an error");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!(
                grace_ms = wait.as_millis() as u64,
                "ScreenCaptureKit stopCapture did not complete before its grace deadline"
            );
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            warn!("ScreenCaptureKit stopCapture callback stopped without answering");
        }
    }
}

/// Capture one frame through a short-lived `SCStream` (macOS 12.3–13).
///
/// The stream is retained for the whole call, starts with one screen output,
/// waits for the first screen sample (dropping non-screen types), then stops
/// before returning whether the frame arrived or not. No stream persists.
fn capture_image_with_stream(
    filter: &Retained<AnyObject>,
    config: &Retained<AnyObject>,
    deadline: Instant,
) -> Result<OwnedCgImage, CaptureError> {
    let Some(stream_cls) = AnyClass::get(c"SCStream") else {
        return Err(CaptureError::Unsupported("SCStream is unavailable on this macOS".to_string()));
    };
    let (tx, rx) = mpsc::sync_channel(1);
    let handler = new_stream_output_handler(tx);
    // SAFETY: filter/config are live ScreenCaptureKit objects; stream init is
    // available since macOS 12.3 and returns a +1 Retained object.
    let stream = unsafe {
        let allocated: *mut AnyObject = msg_send![stream_cls, alloc];
        if allocated.is_null() {
            return Err(CaptureError::Failed("could not allocate an SCStream".to_string()));
        }
        let initialized: *mut AnyObject = msg_send![
            allocated,
            initWithFilter: &**filter,
            configuration: &**config,
            delegate: std::ptr::null_mut::<AnyObject>()
        ];
        if initialized.is_null() {
            let _ = Retained::from_raw(allocated);
            return Err(CaptureError::Failed("could not initialize an SCStream".to_string()));
        }
        Retained::from_raw(initialized).ok_or_else(|| {
            CaptureError::Failed("ScreenCaptureKit returned a null stream".to_string())
        })?
    };
    let queue = unsafe { dispatch_get_global_queue(0, 0) } as *mut AnyObject;
    if queue.is_null() {
        return Err(CaptureError::Failed(
            "could not obtain a dispatch queue for the stream output".to_string(),
        ));
    }
    // `addStreamOutput:type:sampleHandlerQueue:error:` has a `type:` label,
    // which cannot be written as a normal `msg_send!` selector label in Rust.
    // Send the same selector dynamically through MessageReceiver instead.
    let add_selector = Sel::register(c"addStreamOutput:type:sampleHandlerQueue:error:");
    let handler_object: &AnyObject =
        unsafe { &*(&*handler as *const StreamOutputHandler as *const AnyObject) };
    let mut error: *mut AnyObject = std::ptr::null_mut();
    // SAFETY: stream, handler and queue are live objects; `type` is
    // SCStreamOutputTypeScreen (0); the method returns BOOL and writes NSError
    // into `error` on failure. The stream retains the handler.
    let added: ObjcBool = unsafe {
        (&*stream).send_message(add_selector, (handler_object, 0isize, queue, &mut error))
    };
    if !added.as_bool() {
        // SAFETY: error is null or the NSError written by addStreamOutput.
        let (code, message) = unsafe { describe_nserror(error) };
        return Err(SckFailure::from_error(code, message).into_capture_error());
    }

    let start_result = start_stream_capture(&stream, deadline);
    let frame_result = match start_result {
        Ok(()) => match remaining(deadline) {
            Ok(timeout) => match rx.recv_timeout(timeout) {
                Ok(Ok(image)) => Ok(image),
                Ok(Err(failure)) => Err(failure.into_capture_error()),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(CaptureError::Failed("ScreenCaptureKit frame callback stopped".to_string()))
                }
            },
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    // Stop even when start failed: a timed-out start can still complete later
    // on the framework's queue and would otherwise leave a live stream.
    stop_stream_capture(&stream, deadline + STREAM_STOP_GRACE);
    frame_result
}

fn capture_image_with_manager(
    manager_cls: &AnyClass,
    filter: &Retained<AnyObject>,
    config: &Retained<AnyObject>,
    deadline: Instant,
) -> Result<OwnedCgImage, CaptureError> {
    let (tx, rx) = mpsc::sync_channel(1);
    let block = RcBlock::new(move |image: *mut c_void, error: *mut AnyObject| {
        let outcome = autoreleasepool(|_| {
            if image.is_null() {
                // SAFETY: error is the NSError argument passed to this block.
                let (code, message) = unsafe { describe_nserror(error) };
                Err(SckFailure::from_error(code, message))
            } else {
                // The callback hands us a +0 CGImageRef; retain it before
                // leaving the callback because the framework releases its
                // reference when the block returns.
                // SAFETY: image is a live CGImageRef.
                unsafe { CFRetain(image) };
                Ok(image as usize)
            }
        });
        if let Err(mpsc::SendError(Ok(raw))) = tx.send(outcome) {
            // The receiver is gone (deadline / cancelled capture). Drop the
            // +1 reference taken just above: losing it here was a per-timeout
            // CGImage leak.
            // SAFETY: raw is the retained CGImageRef produced above.
            unsafe { CFRelease(raw as *mut c_void) };
        }
    });
    let block_ref: &DynBlock<dyn Fn(*mut c_void, *mut AnyObject)> = &block;
    // SAFETY: selector, argument order and block signature match
    // `SCScreenshotManager captureImageWithFilter:configuration:completionHandler:`.
    let _: () = unsafe {
        msg_send![
            manager_cls,
            captureImageWithFilter: &**filter,
            configuration: &**config,
            completionHandler: block_ref
        ]
    };
    let result = match rx.recv_timeout(remaining(deadline)?) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(CaptureError::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(CaptureError::Failed(
                "ScreenCaptureKit screenshot callback stopped".to_string(),
            ));
        }
    };
    let raw = result.map_err(SckFailure::into_capture_error)?;
    // SAFETY: raw is the +1 retained CGImageRef sent by the callback once.
    unsafe { OwnedCgImage::from_retained(raw as *mut c_void) }
        .ok_or_else(|| CaptureError::Failed("ScreenCaptureKit returned a null image".to_string()))
}

fn native_capture_blocking(
    request: &CaptureRequest,
    start: Instant,
) -> Result<CaptureFrame, CaptureError> {
    let deadline = start + NATIVE_CAPTURE_DEADLINE;
    if !load_screen_capture_kit() {
        return Err(CaptureError::Unsupported(
            "ScreenCaptureKit framework is unavailable on this macOS".to_string(),
        ));
    }
    // Check the classes before touching window lists/displays so a pre-12.3
    // system reports `Unsupported` promptly and deterministically, independent
    // of the specific request.
    let path = select_sck_path(
        AnyClass::get(c"SCScreenshotManager").is_some(),
        AnyClass::get(c"SCStream").is_some()
            && AnyClass::get(c"SCStreamConfiguration").is_some()
            && AnyClass::get(c"SCContentFilter").is_some(),
    );
    if path == SckNativePath::Unsupported {
        return Err(CaptureError::Unsupported(
            "ScreenCaptureKit single-frame capture requires macOS 12.3 or newer".to_string(),
        ));
    }

    let resolved_window = match request.window.as_deref() {
        Some(selector) => {
            if request.region.is_some() || request.display.is_some() {
                return Err(CaptureError::Failed(
                    "a window capture cannot be combined with display or region".to_string(),
                ));
            }
            let resolved =
                window_list::resolve_window_selector(selector).map_err(CaptureError::Failed)?;
            if resolved.occlusion.completely_occluded {
                return Err(CaptureError::Failed(format!(
                    "window #{} is completely occluded by windows above it",
                    resolved.window.window_number
                )));
            }
            if resolved.window.bounds.is_none() {
                return Err(CaptureError::Failed(format!(
                    "window #{} has no usable bounds",
                    resolved.window.window_number
                )));
            }
            Some(resolved)
        }
        None => None,
    };

    let geometry = if resolved_window.is_some() {
        let displays = native_display_geometries()?;
        let bounds = resolved_window
            .as_ref()
            .and_then(|resolved| resolved.window.bounds)
            .ok_or_else(|| CaptureError::Failed("window has no usable bounds".to_string()))?;
        let index = select_display_for_window(&bounds, &displays).ok_or_else(|| {
            CaptureError::Failed(format!(
                "window #{} does not intersect any active display",
                resolved_window
                    .as_ref()
                    .map(|resolved| resolved.window.window_number)
                    .unwrap_or(0)
            ))
        })?;
        displays[index]
    } else {
        native_display_geometry(request.display)?
    };
    let plan = if let Some(resolved) = &resolved_window {
        let bounds = resolved
            .window
            .bounds
            .ok_or_else(|| CaptureError::Failed("window has no usable bounds".to_string()))?;
        plan_window_capture(&bounds, &geometry)?
    } else {
        plan_capture(&geometry, request.region)?
    };

    let content = fetch_shareable_content(remaining(deadline)?)?;
    let filter = if let Some(resolved) = &resolved_window {
        let bounds = resolved
            .window
            .bounds
            .ok_or_else(|| CaptureError::Failed("window has no usable bounds".to_string()))?;
        create_window_content_filter(&content, resolved.window.window_number, &bounds)?
    } else {
        create_content_filter(&content, geometry.display_id)?
    };
    let config = create_stream_configuration(&plan, request.include_cursor)?;
    let image = match path {
        SckNativePath::ScreenshotManager => {
            let Some(manager_cls) = AnyClass::get(c"SCScreenshotManager") else {
                return Err(CaptureError::Unsupported(
                    "SCScreenshotManager is unavailable on this macOS".to_string(),
                ));
            };
            capture_image_with_manager(manager_cls, &filter, &config, deadline)?
        }
        SckNativePath::Stream => capture_image_with_stream(&filter, &config, deadline)?,
        SckNativePath::Unsupported => {
            return Err(CaptureError::Unsupported(
                "ScreenCaptureKit single-frame capture requires macOS 12.3 or newer".to_string(),
            ));
        }
    };

    // SAFETY: image is a live CGImageRef owned by `image`.
    let (actual_width, actual_height) =
        unsafe { (CGImageGetWidth(image.as_ptr()), CGImageGetHeight(image.as_ptr())) };
    if actual_width != plan.output_width as usize || actual_height != plan.output_height as usize {
        return Err(CaptureError::Failed(format!(
            "captured frame is {actual_width}x{actual_height}, expected {}x{}",
            plan.output_width, plan.output_height
        )));
    }
    if cg_image_is_black(image.as_ptr()) {
        return Err(CaptureError::BlankFrame);
    }
    let bytes = encode_cg_image(image.as_ptr(), request.format)?;
    if bytes.is_empty() {
        return Err(CaptureError::Failed("captured frame encoded to no bytes".to_string()));
    }
    let duration_ms = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let window_info = resolved_window
        .as_ref()
        .and_then(WindowCaptureInfo::from_resolved);
    Ok(CaptureFrame {
        bytes,
        width: plan.output_width,
        height: plan.output_height,
        format: request.format,
        backend: CaptureBackendKind::Native,
        display_id: Some(geometry.display_id),
        display_bounds: Some(geometry.bounds_rect()),
        scale: Some(geometry.scale_x()),
        duration_ms,
        cursor_included: request.include_cursor,
        window: window_info,
    })
}

/// Native ScreenCaptureKit single-frame capture backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScreenCaptureKitBackend;

#[async_trait]
impl MacosCaptureBackend for ScreenCaptureKitBackend {
    async fn capture(&self, request: CaptureRequest) -> Result<CaptureFrame, CaptureError> {
        let start = Instant::now();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("macos-sck-capture".to_string())
            .spawn(move || {
                // A private autorelease pool drains every autoreleased object
                // created on this worker thread.
                let result = autoreleasepool(|_| native_capture_blocking(&request, start));
                let _ = tx.send(result);
            })
            .map_err(|error| {
                CaptureError::Failed(format!("could not start the capture worker: {error}"))
            })?;
        match tokio::time::timeout(NATIVE_CAPTURE_DEADLINE, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                Err(CaptureError::Failed("the capture worker stopped before answering".to_string()))
            }
            Err(_) => Err(CaptureError::Timeout),
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy `screencapture` backend
// ---------------------------------------------------------------------------

/// Build the legacy `screencapture` argv for a request.
///
/// `window_number` is the resolved `CGWindowID` for a window-targeted
/// request. Kept separate and pure so tests can pin the join between
/// window/region/display arguments and the image file without running
/// `screencapture`. A window capture uses `-l <id> -o` (no shadow and no
/// `-D`/`-R`); display captures keep the historical `-D`/`-R` flags.
pub(crate) fn legacy_capture_arguments(
    request: &CaptureRequest,
    window_number: Option<u64>,
    destination: &Path,
) -> Vec<String> {
    let mut args = vec!["-x".to_string()];
    if request.include_cursor {
        args.push("-C".to_string());
    }
    if let Some(window_number) = window_number {
        args.push("-l".to_string());
        args.push(window_number.to_string());
        // `-o` omits the window's shadow so the image matches the window
        // bounds recorded for scaling.
        args.push("-o".to_string());
    } else {
        if let Some(display) = request.display {
            args.push("-D".to_string());
            args.push(display.to_string());
        }
        if let Some(region) = request.region {
            args.push("-R".to_string());
            args.push(format!("{},{},{},{}", region.x, region.y, region.width, region.height));
        }
    }
    if request.format == CaptureFormat::Jpeg {
        args.push("-t".to_string());
        args.push("jpg".to_string());
    }
    args.push(destination.display().to_string());
    args
}

fn temp_capture_path(format: CaptureFormat) -> PathBuf {
    let extension = match format {
        CaptureFormat::Png => "png",
        CaptureFormat::Jpeg => "jpg",
    };
    std::env::temp_dir().join(format!(
        "syscity_capture_{}_{}.{}",
        std::process::id(),
        uuid::Uuid::new_v4(),
        extension
    ))
}

fn detect_image_format(bytes: &[u8]) -> Option<CaptureFormat> {
    if bytes.len() >= 8 && bytes[..8] == [137, 80, 78, 71, 13, 10, 26, 10] {
        Some(CaptureFormat::Png)
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        Some(CaptureFormat::Jpeg)
    } else {
        None
    }
}

/// Legacy `screencapture` backend, matching the previous tool invocation.
#[derive(Debug, Clone, Copy)]
pub struct LegacyScreencaptureBackend {
    pub timeout: Duration,
}

impl Default for LegacyScreencaptureBackend {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_CAPTURE_TIMEOUT,
        }
    }
}

impl LegacyScreencaptureBackend {
    pub fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

#[async_trait]
impl MacosCaptureBackend for LegacyScreencaptureBackend {
    async fn capture(&self, request: CaptureRequest) -> Result<CaptureFrame, CaptureError> {
        let start = Instant::now();
        let resolved_window = match request.window.as_deref() {
            Some(selector) => {
                if request.region.is_some() || request.display.is_some() {
                    return Err(CaptureError::Failed(
                        "a window capture cannot be combined with display or region".to_string(),
                    ));
                }
                let resolved =
                    window_list::resolve_window_selector(selector).map_err(CaptureError::Failed)?;
                if resolved.occlusion.completely_occluded {
                    return Err(CaptureError::Failed(format!(
                        "window #{} is completely occluded by windows above it",
                        resolved.window.window_number
                    )));
                }
                Some(resolved)
            }
            None => None,
        };
        let window_info = resolved_window
            .as_ref()
            .and_then(WindowCaptureInfo::from_resolved);
        let window_number = resolved_window
            .as_ref()
            .map(|resolved| resolved.window.window_number);
        let destination = temp_capture_path(request.format);
        let args = legacy_capture_arguments(&request, window_number, &destination);
        let mut command = tokio::process::Command::new("screencapture");
        command.args(&args).kill_on_drop(true);

        let output = match tokio::time::timeout(self.timeout, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                let _ = tokio::fs::remove_file(&destination).await;
                return Err(CaptureError::Failed(format!("failed to run screencapture: {error}")));
            }
            Err(_) => {
                let _ = tokio::fs::remove_file(&destination).await;
                return Err(CaptureError::Timeout);
            }
        };

        if !output.status.success() {
            let _ = tokio::fs::remove_file(&destination).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = stderr.trim();
            return Err(CaptureError::Failed(if message.is_empty() {
                format!("screencapture exited with {}", output.status)
            } else {
                format!("screencapture failed: {message}")
            }));
        }

        let bytes = tokio::fs::read(&destination).await;
        let _ = tokio::fs::remove_file(&destination).await;
        let bytes = bytes.map_err(|error| {
            CaptureError::Failed(format!("could not read screencapture output: {error}"))
        })?;
        if bytes.is_empty() {
            return Err(CaptureError::Failed("screencapture produced an empty file".to_string()));
        }
        let (width, height) = crate::platform_common::image_dimensions(&bytes);
        if width == 0 || height == 0 {
            return Err(CaptureError::Failed(
                "screencapture produced an image with unreadable dimensions".to_string(),
            ));
        }
        let format = detect_image_format(&bytes).unwrap_or(request.format);
        let duration_ms = start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        Ok(CaptureFrame {
            bytes,
            width,
            height,
            format,
            backend: CaptureBackendKind::Legacy,
            display_id: None,
            display_bounds: None,
            scale: None,
            duration_ms,
            cursor_included: request.include_cursor,
            window: window_info,
        })
    }
}

// ---------------------------------------------------------------------------
// Capture service: permission gate, native-first, narrow fallback
// ---------------------------------------------------------------------------

type PermissionProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Native-first capture orchestrator with an injected permission probe and
/// backends so fallback semantics are unit-testable without TCC.
#[derive(Clone)]
pub struct CaptureService {
    native: Option<Arc<dyn MacosCaptureBackend>>,
    legacy: Arc<dyn MacosCaptureBackend>,
    native_enabled: bool,
    timeout: Duration,
    permission_probe: PermissionProbe,
}

impl std::fmt::Debug for CaptureService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureService")
            .field("native_enabled", &self.native_enabled)
            .field("has_native_backend", &self.native.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl CaptureService {
    /// The production service: ScreenCaptureKit primary, `screencapture`
    /// fallback, gated by the real Screen Recording preflight and
    /// `SYSCITY_MACOS_NATIVE_CAPTURE`.
    pub fn system() -> Self {
        Self {
            native: Some(Arc::new(ScreenCaptureKitBackend)),
            legacy: Arc::new(LegacyScreencaptureBackend::default()),
            native_enabled: config::native_capture_enabled(),
            timeout: DEFAULT_CAPTURE_TIMEOUT,
            permission_probe: Arc::new(|| permissions::permission_status().screen_recording),
        }
    }

    /// Backends and policy for a service. Used by tests and by callers that
    /// need a different deadline.
    pub fn new(
        native: Option<Arc<dyn MacosCaptureBackend>>,
        legacy: Arc<dyn MacosCaptureBackend>,
        native_enabled: bool,
        timeout: Duration,
        permission_probe: PermissionProbe,
    ) -> Self {
        Self {
            native,
            legacy,
            native_enabled,
            timeout,
            permission_probe,
        }
    }

    fn ensure_permission(&self) -> Result<(), CaptureError> {
        if (self.permission_probe)() {
            Ok(())
        } else {
            Err(CaptureError::PermissionDenied)
        }
    }

    fn validate_frame(frame: &CaptureFrame) -> Result<(), CaptureError> {
        if frame.width == 0 || frame.height == 0 {
            return Err(CaptureError::Failed(format!(
                "capture returned invalid dimensions {}x{}",
                frame.width, frame.height
            )));
        }
        if frame.bytes.is_empty() {
            return Err(CaptureError::Failed("capture returned no image bytes".to_string()));
        }
        Ok(())
    }

    /// Validate request shape before any permission or backend work.
    fn validate_request(request: &CaptureRequest) -> Result<(), CaptureError> {
        if let Some(window) = request.window.as_deref() {
            if window.trim().is_empty() {
                return Err(CaptureError::Failed("window selector must not be empty".to_string()));
            }
            if request.display.is_some() || request.region.is_some() {
                return Err(CaptureError::Failed(
                    "a window capture cannot be combined with display or region".to_string(),
                ));
            }
        }
        if request
            .region
            .is_some_and(|region| region.width == 0 || region.height == 0)
        {
            return Err(CaptureError::Failed("capture region has no area".to_string()));
        }
        Ok(())
    }

    /// Capture one frame.
    ///
    /// Order: request validation → permission → native (when enabled) → legacy
    /// only for a native `Unsupported` error. Every other native error —
    /// denied permission, timeout, blank frame, validation failure, occluded
    /// window — is returned as-is without touching the legacy backend.
    pub async fn capture(&self, request: CaptureRequest) -> Result<CaptureFrame, CaptureError> {
        Self::validate_request(&request)?;
        self.ensure_permission()?;

        if self.native_enabled {
            if let Some(native) = &self.native {
                match tokio::time::timeout(self.timeout, native.capture(request.clone())).await {
                    Ok(Ok(frame)) => {
                        Self::validate_frame(&frame)?;
                        info!(
                            backend = frame.backend.as_str(),
                            width = frame.width,
                            height = frame.height,
                            duration_ms = frame.duration_ms,
                            "/macos capture succeeded"
                        );
                        return Ok(frame);
                    }
                    Ok(Err(error)) if error.falls_back_to_legacy() => {
                        warn!(
                            error = %error,
                            "native ScreenCaptureKit capture unavailable; using screencapture fallback"
                        );
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        // A hung ScreenCaptureKit call must not silently turn
                        // into a second capture attempt.
                        warn!(
                            timeout_ms = self.timeout.as_millis() as u64,
                            "native ScreenCaptureKit capture timed out; not falling back"
                        );
                        return Err(CaptureError::Timeout);
                    }
                }
            }
        }

        let frame = match tokio::time::timeout(self.timeout, self.legacy.capture(request)).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(CaptureError::Timeout),
        };
        Self::validate_frame(&frame)?;
        info!(
            backend = frame.backend.as_str(),
            width = frame.width,
            height = frame.height,
            duration_ms = frame.duration_ms,
            "/macos capture succeeded"
        );
        Ok(frame)
    }
}

/// Capture one frame through the production capture service.
pub async fn capture(request: CaptureRequest) -> crate::Result<CaptureFrame> {
    CaptureService::system()
        .capture(request)
        .await
        .map_err(CaptureError::into_computer_error)
}

/// Capture the main display (or a region on it) as PNG with the cursor shown,
/// matching the adapter's historical default request.
pub async fn capture_frame(region: Option<Rect>) -> crate::Result<CaptureFrame> {
    capture(CaptureRequest {
        region,
        ..CaptureRequest::default()
    })
    .await
}

/// Capture and convert straight to a [`Screenshot`].
pub async fn capture_screenshot(region: Option<Rect>) -> crate::Result<Screenshot> {
    Ok(capture_frame(region).await?.to_screenshot())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn geometry(bounds: Rect, pixel_width: u32, pixel_height: u32) -> DisplayGeometry {
        DisplayGeometry {
            display_id: 1,
            origin_points: (bounds.x as f64, bounds.y as f64),
            size_points: (bounds.width as f64, bounds.height as f64),
            pixel_width,
            pixel_height,
        }
    }

    fn frame(bytes: &[u8], width: u32, height: u32, backend: CaptureBackendKind) -> CaptureFrame {
        CaptureFrame {
            bytes: bytes.to_vec(),
            width,
            height,
            format: CaptureFormat::Png,
            backend,
            display_id: Some(1),
            display_bounds: Some(Rect::new(0, 0, width, height)),
            scale: Some(1.0),
            duration_ms: 1,
            cursor_included: true,
            window: None,
        }
    }

    #[derive(Clone)]
    enum FakeMode {
        Success(CaptureFrame),
        Fail(CaptureError),
        SleepThenSuccess(Duration, CaptureFrame),
    }

    struct FakeBackend {
        calls: Arc<AtomicUsize>,
        last_request: Arc<Mutex<Option<CaptureRequest>>>,
        mode: FakeMode,
    }

    impl FakeBackend {
        fn new(mode: FakeMode) -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                last_request: Arc::new(Mutex::new(None)),
                mode,
            }
        }
    }

    #[async_trait]
    impl MacosCaptureBackend for FakeBackend {
        async fn capture(&self, request: CaptureRequest) -> Result<CaptureFrame, CaptureError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_request.lock().unwrap() = Some(request);
            match &self.mode {
                FakeMode::Success(frame) => Ok(frame.clone()),
                FakeMode::Fail(error) => Err(error.clone()),
                FakeMode::SleepThenSuccess(delay, frame) => {
                    tokio::time::sleep(*delay).await;
                    Ok(frame.clone())
                }
            }
        }
    }

    fn service(
        native: Option<Arc<FakeBackend>>,
        legacy: Arc<FakeBackend>,
        native_enabled: bool,
        timeout: Duration,
        permission: bool,
    ) -> CaptureService {
        CaptureService::new(
            native.map(|backend| backend as Arc<dyn MacosCaptureBackend>),
            legacy as Arc<dyn MacosCaptureBackend>,
            native_enabled,
            timeout,
            Arc::new(move || permission),
        )
    }

    #[test]
    fn full_display_plan_uses_retina_pixels() {
        let display = geometry(Rect::new(0, 0, 1512, 982), 3024, 1964);
        let plan = plan_capture(&display, None).expect("plan");
        assert_eq!((plan.source_x, plan.source_y), (0.0, 0.0));
        assert_eq!((plan.source_width, plan.source_height), (1512.0, 982.0));
        assert_eq!((plan.output_width, plan.output_height), (3024, 1964));
    }

    #[test]
    fn region_plan_crops_in_points_and_scales_to_pixels() {
        let display = geometry(Rect::new(0, 0, 1512, 982), 3024, 1964);
        let plan = plan_capture(&display, Some(Rect::new(100, 50, 300, 200))).expect("plan");
        assert_eq!((plan.source_x, plan.source_y), (100.0, 50.0));
        assert_eq!((plan.source_width, plan.source_height), (300.0, 200.0));
        assert_eq!((plan.output_width, plan.output_height), (600, 400));
    }

    #[test]
    fn fractional_display_scale_rounds_output_pixels() {
        // A scaled mode: 1000 points map to 1500 pixels (1.5x).
        let display = geometry(Rect::new(0, 0, 1000, 700), 1500, 1050);
        let plan = plan_capture(&display, Some(Rect::new(10, 10, 333, 333))).expect("plan");
        assert_eq!(plan.output_width, 500); // round(333 * 1.5) = round(499.5) = 500
        assert_eq!(plan.output_height, 500);
        assert_eq!(plan.source_width, 333.0);
    }

    #[test]
    fn non_integer_dpr_like_mode_keeps_pixel_ratio() {
        // 1440x900 points rendered at 2560x1600 pixels (1.777...).
        let display = geometry(Rect::new(0, 0, 1440, 900), 2560, 1600);
        let plan = plan_capture(&display, Some(Rect::new(0, 0, 720, 450))).expect("plan");
        assert_eq!((plan.output_width, plan.output_height), (1280, 800));
    }

    #[test]
    fn region_is_clamped_to_the_display_and_offsets_become_local() {
        // Secondary display at a negative global origin.
        let display = geometry(Rect::new(-1280, 0, 1280, 720), 2560, 1440);
        let plan = plan_capture(&display, Some(Rect::new(-1200, -20, 200, 100))).expect("plan");
        assert_eq!((plan.source_x, plan.source_y), (80.0, 0.0));
        assert_eq!((plan.source_width, plan.source_height), (200.0, 80.0));
        assert_eq!((plan.output_width, plan.output_height), (400, 160));
    }

    #[test]
    fn fractional_scale_and_negative_origin_plan_region_and_window_consistently() {
        let display = DisplayGeometry {
            display_id: 3,
            ..geometry(Rect::new(-1000, -500, 1000, 700), 1500, 1050)
        };
        let plan = plan_capture(&display, Some(Rect::new(-950, -490, 333, 221))).expect("plan");
        assert_eq!((plan.source_x, plan.source_y), (50.0, 10.0));
        assert_eq!((plan.source_width, plan.source_height), (333.0, 221.0));
        assert_eq!((plan.output_width, plan.output_height), (500, 332));

        let bounds = WindowBounds {
            x: -900.5,
            y: -450.25,
            width: 101.5,
            height: 33.25,
        };
        let window = plan_window_capture(&bounds, &display).expect("window plan");
        assert_eq!(window.window_bounds, Some(bounds));
        assert_eq!((window.output_width, window.output_height), (152, 50));
    }

    #[test]
    fn mixed_scale_negative_origin_displays_select_the_largest_overlap() {
        let main = DisplayGeometry {
            display_id: 1,
            ..geometry(Rect::new(0, 0, 1512, 982), 3024, 1964)
        };
        let external = DisplayGeometry {
            display_id: 2,
            ..geometry(Rect::new(-1920, -200, 1920, 1080), 1920, 1080)
        };
        let displays = vec![main, external];
        let on_external = WindowBounds {
            x: -1500.0,
            y: -100.0,
            width: 800.0,
            height: 600.0,
        };
        assert_eq!(select_display_for_window(&on_external, &displays), Some(1));
        let plan = plan_window_capture(&on_external, &displays[1]).expect("external plan");
        assert_eq!((plan.output_width, plan.output_height), (800, 600));

        // Overlaps both, but more of its area sits on the Retina display.
        let crossing = WindowBounds {
            x: -100.0,
            y: 0.0,
            width: 600.0,
            height: 400.0,
        };
        assert_eq!(select_display_for_window(&crossing, &displays), Some(0));
        let plan = plan_window_capture(&crossing, &displays[0]).expect("main plan");
        assert_eq!((plan.output_width, plan.output_height), (1200, 800));
    }

    #[test]
    fn region_outside_the_display_is_refused() {
        let display = geometry(Rect::new(0, 0, 1000, 700), 2000, 1400);
        let error =
            plan_capture(&display, Some(Rect::new(2000, 2000, 100, 100))).expect_err("must refuse");
        assert!(matches!(error, CaptureError::Failed(_)), "{error:?}");
        let error = plan_capture(&display, Some(Rect::new(0, 0, 0, 10))).expect_err("must refuse");
        assert!(matches!(error, CaptureError::Failed(_)), "{error:?}");
    }

    #[test]
    fn black_frames_are_detected_including_opaque_alpha() {
        // 2x2 opaque BGRA black.
        let black = [
            0, 0, 0, 255, 0, 0, 0, 255, //
            0, 0, 0, 255, 0, 0, 0, 255,
        ];
        assert!(raw_frame_is_black(&black, 2, 2, 8, 32));
        // Premultiplied transparent black.
        let transparent = [0u8; 16];
        assert!(raw_frame_is_black(&transparent, 2, 2, 8, 32));
        // One coloured pixel in the corner must not count as blank.
        let mut colored = black;
        colored[12] = 12;
        assert!(!raw_frame_is_black(&colored, 2, 2, 8, 32));
        // Row padding is respected.
        let mut padded = vec![0u8; 12 * 2];
        padded[12] = 99;
        assert!(!raw_frame_is_black(&padded, 2, 2, 12, 32));
        // Unsupported layout is not declared black.
        assert!(!raw_frame_is_black(&black, 2, 2, 8, 16));
        assert!(!raw_frame_is_black(&[], 2, 2, 8, 32));
    }

    #[test]
    fn black_frame_detection_handles_16_bit_bgra() {
        // 1x1 BGRA FX4444 / 16-bit: colour channels zero, alpha all ones.
        let mut black16 = [0u8; 8];
        black16[6] = 0xFF;
        black16[7] = 0xFF;
        assert!(raw_frame_is_black(&black16, 1, 1, 8, 64));
        let mut blue16 = black16;
        blue16[4] = 1; // low byte of blue channel
        assert!(!raw_frame_is_black(&blue16, 1, 1, 8, 64));
    }

    #[tokio::test]
    async fn native_success_never_calls_legacy() {
        let native = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"native",
            10,
            10,
            CaptureBackendKind::Native,
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let request = CaptureRequest {
            region: Some(Rect::new(1, 2, 3, 4)),
            ..CaptureRequest::default()
        };
        let captured = service.capture(request.clone()).await.expect("capture");
        assert_eq!(captured.backend, CaptureBackendKind::Native);
        assert_eq!(native.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
        assert_eq!(native.last_request.lock().unwrap().clone(), Some(request));
        assert_eq!(captured.diagnostics()["backend"], "native");
    }

    #[tokio::test]
    async fn unsupported_native_falls_back_to_legacy() {
        let native = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::Unsupported(
            "SCScreenshotManager requires macOS 14".to_string(),
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            20,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let captured = service
            .capture(CaptureRequest::default())
            .await
            .expect("capture");
        assert_eq!(captured.backend, CaptureBackendKind::Legacy);
        assert_eq!((captured.width, captured.height), (20, 10));
        assert_eq!(native.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn permission_denial_from_native_does_not_fall_back() {
        let native = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::PermissionDenied)));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let error = service
            .capture(CaptureRequest::default())
            .await
            .expect_err("denied");
        assert!(matches!(error, CaptureError::PermissionDenied), "{error:?}");
        assert!(matches!(
            error.into_computer_error(),
            crate::ComputerError::ScreenRecordingDenied
        ));
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn blank_and_invalid_native_frames_do_not_fall_back() {
        for mode in [
            FakeMode::Fail(CaptureError::BlankFrame),
            FakeMode::Success(frame(b"", 10, 10, CaptureBackendKind::Native)),
            FakeMode::Success(frame(b"png", 0, 10, CaptureBackendKind::Native)),
        ] {
            let native = Arc::new(FakeBackend::new(mode));
            let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
                b"legacy",
                10,
                10,
                CaptureBackendKind::Legacy,
            ))));
            let service = service(
                Some(native.clone()),
                legacy.clone(),
                true,
                Duration::from_millis(200),
                true,
            );
            assert!(service.capture(CaptureRequest::default()).await.is_err());
            assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn native_timeout_does_not_fall_back() {
        let native = Arc::new(FakeBackend::new(FakeMode::SleepThenSuccess(
            Duration::from_secs(1),
            frame(b"late", 10, 10, CaptureBackendKind::Native),
        )));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service = service(Some(native), legacy.clone(), true, Duration::from_millis(30), true);
        let error = service
            .capture(CaptureRequest::default())
            .await
            .expect_err("timeout");
        assert!(matches!(error, CaptureError::Timeout), "{error:?}");
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn legacy_switch_uses_screencapture_without_asking_native() {
        let native = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"native",
            10,
            10,
            CaptureBackendKind::Native,
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            20,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service = service(
            Some(native.clone()),
            legacy.clone(),
            false, // SYSCITY_MACOS_NATIVE_CAPTURE=0
            Duration::from_millis(200),
            true,
        );
        let captured = service
            .capture(CaptureRequest::default())
            .await
            .expect("capture");
        assert_eq!(captured.backend, CaptureBackendKind::Legacy);
        assert_eq!(native.calls.load(Ordering::SeqCst), 0);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_permission_is_refused_before_any_backend() {
        let native = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"native",
            10,
            10,
            CaptureBackendKind::Native,
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), false);
        let error = service
            .capture(CaptureRequest::default())
            .await
            .expect_err("denied");
        assert!(matches!(error, CaptureError::PermissionDenied), "{error:?}");
        assert_eq!(native.calls.load(Ordering::SeqCst), 0);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn legacy_failure_is_returned_as_a_structured_error() {
        let native = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::Unsupported(
            "unavailable".to_string(),
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::Failed(
            "screencapture failed: not permitted".to_string(),
        ))));
        let service = service(Some(native), legacy, true, Duration::from_millis(200), true);
        let error = service
            .capture(CaptureRequest::default())
            .await
            .expect_err("failed");
        assert!(matches!(error, CaptureError::Failed(_)), "{error:?}");
    }

    #[test]
    fn legacy_arguments_keep_the_existing_flags_and_add_format() {
        let request = CaptureRequest {
            display: Some(2),
            window: None,
            region: Some(Rect::new(100, 50, 300, 200)),
            include_cursor: true,
            format: CaptureFormat::Png,
        };
        assert_eq!(
            legacy_capture_arguments(&request, None, Path::new("/tmp/out.png")),
            vec![
                "-x",
                "-C",
                "-D",
                "2",
                "-R",
                "100,50,300,200",
                "/tmp/out.png"
            ]
        );
        let no_cursor = CaptureRequest {
            include_cursor: false,
            format: CaptureFormat::Jpeg,
            ..request
        };
        assert_eq!(
            legacy_capture_arguments(&no_cursor, None, Path::new("/tmp/out.jpg")),
            vec![
                "-x",
                "-D",
                "2",
                "-R",
                "100,50,300,200",
                "-t",
                "jpg",
                "/tmp/out.jpg"
            ]
        );
    }

    #[test]
    fn error_mapping_names_permission_and_blank_frames() {
        assert!(matches!(
            CaptureError::PermissionDenied.into_computer_error(),
            crate::ComputerError::ScreenRecordingDenied
        ));
        assert!(matches!(
            CaptureError::BlankFrame.into_computer_error(),
            crate::ComputerError::BlankScreen(_)
        ));
        assert!(matches!(
            CaptureError::Timeout.into_computer_error(),
            crate::ComputerError::Timeout
        ));
        assert!(matches!(
            CaptureError::Failed("boom".to_string()).into_computer_error(),
            crate::ComputerError::ScreenshotFailed(message) if message == "boom"
        ));
    }

    #[test]
    fn sck_permission_errors_are_classified() {
        assert!(sck_error_is_permission(-3801, "anything"));
        assert!(sck_error_is_permission(-1, "The user declined TCCs"));
        assert!(sck_error_is_permission(-1, "not authorized to capture"));
        assert!(!sck_error_is_permission(-3800, "stream failed to start"));
    }

    #[test]
    fn capture_format_helpers_match_image_mime_types() {
        assert_eq!(CaptureFormat::Png.as_str(), "png");
        assert_eq!(CaptureFormat::Png.mime_type(), "image/png");
        assert_eq!(CaptureFormat::Jpeg.as_str(), "jpeg");
        assert_eq!(CaptureFormat::Jpeg.mime_type(), "image/jpeg");
    }

    #[test]
    fn sck_path_selection_prefers_manager_then_stream_and_refuses_old_macos() {
        assert_eq!(select_sck_path(true, true), SckNativePath::ScreenshotManager);
        assert_eq!(select_sck_path(true, false), SckNativePath::ScreenshotManager);
        assert_eq!(select_sck_path(false, true), SckNativePath::Stream);
        assert_eq!(select_sck_path(false, false), SckNativePath::Unsupported);
    }

    #[test]
    fn window_plan_uses_exact_bounds_and_display_scale() {
        let display = geometry(Rect::new(0, 0, 1000, 700), 1500, 1050);
        let bounds = WindowBounds {
            x: 100.5,
            y: 50.25,
            width: 320.5,
            height: 200.25,
        };
        let plan = plan_window_capture(&bounds, &display).expect("plan");
        assert_eq!((plan.source_x, plan.source_y), (0.0, 0.0));
        assert_eq!(plan.source_width, 320.5);
        assert_eq!(plan.source_height, 200.25);
        assert_eq!(plan.window_bounds, Some(bounds));
        assert_eq!((plan.output_width, plan.output_height), (481, 300));

        let zero = WindowBounds { width: 0.0, ..bounds };
        assert!(matches!(plan_window_capture(&zero, &display), Err(CaptureError::Failed(_))));
    }

    #[test]
    fn display_selection_uses_largest_overlap_and_keeps_earlier_display_on_ties() {
        let main = geometry(Rect::new(0, 0, 1000, 1000), 2000, 2000);
        let second = DisplayGeometry {
            display_id: 2,
            ..geometry(Rect::new(1000, 0, 800, 800), 1600, 1600)
        };
        let displays = vec![main, second];

        let mostly_second = WindowBounds {
            x: 900.0,
            y: 100.0,
            width: 300.0,
            height: 200.0,
        };
        assert_eq!(select_display_for_window(&mostly_second, &displays), Some(1));

        let tied = WindowBounds {
            x: 900.0,
            y: 100.0,
            width: 200.0,
            height: 200.0,
        };
        assert_eq!(select_display_for_window(&tied, &displays), Some(0));

        let off_display = WindowBounds {
            x: 2500.0,
            y: 100.0,
            width: 100.0,
            height: 100.0,
        };
        assert_eq!(select_display_for_window(&off_display, &displays), None);
    }

    #[test]
    fn stream_config_preserves_region_cursor_and_gates_new_selectors() {
        let display = geometry(Rect::new(0, 0, 1512, 982), 3024, 1964);
        let plan = plan_capture(&display, Some(Rect::new(100, 50, 300, 200))).expect("plan");
        let modern = plan_stream_configuration(&plan, true, true, true);
        assert_eq!(
            modern,
            StreamConfigSpec {
                width: 600,
                height: 400,
                source_rect: Some((100.0, 50.0, 300.0, 200.0)),
                shows_cursor: true,
                scales_to_fit: true,
                preserves_aspect_ratio: Some(false),
                ignore_shadows_single_window: None,
            }
        );

        let older = plan_stream_configuration(&plan, false, false, true);
        assert_eq!(
            older,
            StreamConfigSpec {
                width: 600,
                height: 400,
                source_rect: Some((100.0, 50.0, 300.0, 200.0)),
                shows_cursor: false,
                scales_to_fit: true,
                preserves_aspect_ratio: None,
                ignore_shadows_single_window: None,
            }
        );
    }

    #[test]
    fn window_stream_config_omits_source_rect_and_gates_window_properties() {
        let display = geometry(Rect::new(0, 0, 1000, 700), 1500, 1050);
        let bounds = WindowBounds {
            x: 100.5,
            y: 50.25,
            width: 320.5,
            height: 200.25,
        };
        let plan = plan_window_capture(&bounds, &display).expect("plan");
        let modern = plan_stream_configuration(&plan, true, true, true);
        assert_eq!(
            modern,
            StreamConfigSpec {
                width: 481,
                height: 300,
                source_rect: None,
                shows_cursor: true,
                scales_to_fit: true,
                preserves_aspect_ratio: Some(false),
                ignore_shadows_single_window: Some(true),
            }
        );

        let older = plan_stream_configuration(&plan, false, false, false);
        assert_eq!(
            older,
            StreamConfigSpec {
                width: 481,
                height: 300,
                source_rect: None,
                shows_cursor: false,
                scales_to_fit: true,
                preserves_aspect_ratio: None,
                ignore_shadows_single_window: None,
            }
        );
    }

    #[test]
    fn sc_window_selection_refuses_offscreen_missing_and_moved_windows() {
        let bounds = WindowBounds {
            x: 10.0,
            y: 20.0,
            width: 300.0,
            height: 200.0,
        };
        let snapshots = vec![
            ScWindowSnapshot {
                window_id: 10,
                on_screen: true,
                bounds,
            },
            ScWindowSnapshot {
                window_id: 20,
                on_screen: false,
                bounds: WindowBounds { x: 11.0, ..bounds },
            },
            ScWindowSnapshot {
                window_id: 30,
                on_screen: true,
                bounds: WindowBounds { width: 301.5, ..bounds },
            },
        ];
        assert!(matches!(select_sc_window(&snapshots, 10, &bounds), Ok(0)));
        let within_tolerance = WindowBounds { x: 11.0, ..bounds };
        assert!(matches!(select_sc_window(&snapshots, 10, &within_tolerance), Ok(0)));
        let moved = WindowBounds { x: 11.01, ..bounds };
        assert!(matches!(select_sc_window(&snapshots, 10, &moved), Err(CaptureError::Failed(_))));
        assert!(matches!(
            select_sc_window(&snapshots, 20, &bounds),
            Err(CaptureError::Failed(_))
        ));
        assert!(matches!(
            select_sc_window(&snapshots, 30, &bounds),
            Err(CaptureError::Failed(_))
        ));
        assert!(matches!(
            select_sc_window(&snapshots, 99, &bounds),
            Err(CaptureError::Failed(_))
        ));
        let invalid_id = u64::from(u32::MAX) + 1;
        assert!(matches!(
            select_sc_window(&snapshots, invalid_id, &bounds),
            Err(CaptureError::Failed(_))
        ));
    }

    fn sample_window_info() -> WindowCaptureInfo {
        WindowCaptureInfo {
            window_number: 20,
            title: Some("Docs".to_string()),
            owner_name: Some("Editor".to_string()),
            owner_pid: Some(42),
            process_generation: Some(1_700_000_000),
            layer: 0,
            bounds: WindowCaptureBounds {
                x: 10.0,
                y: 20.0,
                width: 300.5,
                height: 200.5,
            },
            visible_ratio: 1.0,
            completely_occluded: false,
            occluders: Vec::new(),
        }
    }

    #[test]
    fn window_capture_info_and_diagnostics_report_occlusion_metadata() {
        use crate::platform_macos::window_list::{self, WindowRecord};

        let above = WindowRecord {
            window_number: 10,
            owner_pid: Some(42),
            process_generation: Some(1_700_000_000),
            owner_name: Some("Panel".to_string()),
            title: Some("Front".to_string()),
            bounds: Some(WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 50.0,
            }),
            layer: 0,
            alpha: 1.0,
        };
        let target = WindowRecord {
            window_number: 20,
            owner_pid: Some(43),
            process_generation: Some(1_700_000_000),
            owner_name: Some("Editor".to_string()),
            title: Some("Docs".to_string()),
            bounds: Some(WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }),
            layer: 0,
            alpha: 1.0,
        };
        let resolved =
            window_list::resolve_window(&[above, target.clone()], "20").expect("resolve");
        let info = WindowCaptureInfo::from_resolved(&resolved).expect("info");
        assert_eq!(info.window_number, 20);
        assert_eq!(
            info.bounds,
            WindowCaptureBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }
        );
        assert!((info.visible_ratio - 0.5).abs() < 1e-9);
        assert!(!info.completely_occluded);
        assert_eq!(info.occluders.len(), 1);
        assert_eq!(info.occluders[0].window_number, 10);
        assert!(info.occluders[0].opaque);
        assert_eq!(
            info.occluders[0].intersection,
            WindowCaptureBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 50.0,
            }
        );

        let mut native_frame = frame(b"native", 100, 100, CaptureBackendKind::Native);
        native_frame.window = Some(info);
        let diagnostics = native_frame.diagnostics();
        assert_eq!(diagnostics["window"]["window_number"].as_u64(), Some(20));
        assert_eq!(diagnostics["window"]["occluders"][0]["window_number"].as_u64(), Some(10));
        assert!(
            ((diagnostics["window"]["visible_ratio"]
                .as_f64()
                .expect("ratio"))
                - 0.5)
                .abs()
                < 1e-9
        );

        let plain = frame(b"native", 10, 10, CaptureBackendKind::Native);
        assert!(plain.diagnostics()["window"].is_null());

        let mut hidden = target;
        hidden.bounds = None;
        let unresolved = window_list::ResolvedWindow {
            window: hidden,
            occlusion: window_list::WindowOcclusion {
                visible_ratio: 0.0,
                completely_occluded: true,
                occluders: Vec::new(),
            },
        };
        assert!(WindowCaptureInfo::from_resolved(&unresolved).is_none());
    }

    #[test]
    fn legacy_window_arguments_use_window_id_and_omit_display_region_flags() {
        let request = CaptureRequest {
            display: Some(2),
            window: Some("20".to_string()),
            region: Some(Rect::new(100, 50, 300, 200)),
            include_cursor: true,
            format: CaptureFormat::Png,
        };
        assert_eq!(
            legacy_capture_arguments(&request, Some(20), Path::new("/tmp/out.png")),
            vec!["-x", "-C", "-l", "20", "-o", "/tmp/out.png"]
        );
        let no_cursor = CaptureRequest {
            include_cursor: false,
            format: CaptureFormat::Jpeg,
            ..request
        };
        assert_eq!(
            legacy_capture_arguments(&no_cursor, Some(20), Path::new("/tmp/out.jpg")),
            vec!["-x", "-l", "20", "-o", "-t", "jpg", "/tmp/out.jpg"]
        );
    }

    #[tokio::test]
    async fn native_window_capture_returns_visibility_metadata_without_legacy() {
        let info = sample_window_info();
        let mut native_frame = frame(b"native", 301, 201, CaptureBackendKind::Native);
        native_frame.window = Some(info.clone());
        let native = Arc::new(FakeBackend::new(FakeMode::Success(native_frame)));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let request = CaptureRequest {
            window: Some("20".to_string()),
            include_cursor: false,
            ..CaptureRequest::default()
        };
        let captured = service.capture(request.clone()).await.expect("capture");
        assert_eq!(captured.window, Some(info));
        assert_eq!(captured.diagnostics()["window"]["window_number"].as_u64(), Some(20));
        assert_eq!(native.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
        assert_eq!(native.last_request.lock().unwrap().clone(), Some(request));
    }

    #[tokio::test]
    async fn window_request_validation_runs_before_permission_and_backends() {
        let native = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"native",
            10,
            10,
            CaptureBackendKind::Native,
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), false);
        let invalid = [
            CaptureRequest {
                window: Some("   ".to_string()),
                ..CaptureRequest::default()
            },
            CaptureRequest {
                window: Some("20".to_string()),
                display: Some(1),
                ..CaptureRequest::default()
            },
            CaptureRequest {
                window: Some("20".to_string()),
                region: Some(Rect::new(0, 0, 10, 10)),
                ..CaptureRequest::default()
            },
        ];
        for request in invalid {
            let error = service
                .capture(request.clone())
                .await
                .expect_err("request must be refused");
            assert!(matches!(error, CaptureError::Failed(_)), "{request:?}: {error:?}");
        }
        assert_eq!(native.calls.load(Ordering::SeqCst), 0);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn unsupported_window_path_falls_back_with_the_window_selector_intact() {
        let info = sample_window_info();
        let native = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::Unsupported(
            "SCStream is unavailable on this macOS".to_string(),
        ))));
        let mut legacy_frame = frame(b"legacy", 301, 201, CaptureBackendKind::Legacy);
        legacy_frame.window = Some(info.clone());
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(legacy_frame)));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let request = CaptureRequest {
            window: Some("20".to_string()),
            ..CaptureRequest::default()
        };
        let captured = service.capture(request.clone()).await.expect("capture");
        assert_eq!(captured.backend, CaptureBackendKind::Legacy);
        assert_eq!(captured.window, Some(info));
        assert_eq!(native.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.last_request.lock().unwrap().clone(), Some(request));
    }

    #[tokio::test]
    async fn occluded_window_failure_does_not_fall_back() {
        let native = Arc::new(FakeBackend::new(FakeMode::Fail(CaptureError::Failed(
            "window #20 is completely occluded by windows above it".to_string(),
        ))));
        let legacy = Arc::new(FakeBackend::new(FakeMode::Success(frame(
            b"legacy",
            10,
            10,
            CaptureBackendKind::Legacy,
        ))));
        let service =
            service(Some(native.clone()), legacy.clone(), true, Duration::from_millis(200), true);
        let error = service
            .capture(CaptureRequest {
                window: Some("20".to_string()),
                ..CaptureRequest::default()
            })
            .await
            .expect_err("occluded window must not fall back");
        assert!(matches!(error, CaptureError::Failed(_)), "{error:?}");
        assert_eq!(native.calls.load(Ordering::SeqCst), 1);
        assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    }

    /// Manual performance measurement: not part of the normal test run.
    ///
    /// Run with:
    /// `cargo test -p syscity-computer --all-features -- --ignored live_capture_performance_100 --nocapture`
    #[tokio::test]
    #[ignore = "manual live measurement: needs Screen Recording and an interactive display"]
    async fn live_capture_performance_100() {
        let status = permissions::permission_status();
        if !status.screen_recording || !status.accessibility {
            eprintln!(
                "[LIVE SKIP] live_capture_performance_100 skipped: Screen Recording and \
                 Accessibility must both be granted (status={status:?}). Grant them in System \
                 Settings → Privacy & Security → Screen Recording and Accessibility for the \
                 terminal/host running tests, restart it, and re-run."
            );
            return;
        }
        let geometry = match native_display_geometry(None) {
            Ok(geometry) => geometry,
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_capture_performance_100 skipped: no usable display ({error})"
                );
                return;
            }
        };
        println!(
            "[LIVE PERF] display={} points={}x{} pixels={}x{} scale={:.3}",
            geometry.display_id,
            geometry.size_points.0,
            geometry.size_points.1,
            geometry.pixel_width,
            geometry.pixel_height,
            geometry.scale_x()
        );
        let native = ScreenCaptureKitBackend;
        let region = Some(Rect::new(40, 40, 640, 400));
        for (label, request) in [
            ("full", CaptureRequest::default()),
            (
                "region",
                CaptureRequest {
                    region,
                    ..CaptureRequest::default()
                },
            ),
        ] {
            let processes_before = system_process_count();
            let mut durations = Vec::with_capacity(100);
            let mut failures = 0usize;
            let mut bytes_total = 0usize;
            for _ in 0..100 {
                let started = Instant::now();
                match native.capture(request.clone()).await {
                    Ok(frame) => {
                        durations.push(started.elapsed().as_secs_f64() * 1000.0);
                        bytes_total += frame.bytes.len();
                    }
                    Err(error) => {
                        failures += 1;
                        eprintln!("[LIVE PERF] {label} capture failed: {error}");
                    }
                }
            }
            let processes_after = system_process_count();
            if durations.is_empty() {
                eprintln!("[LIVE PERF] {label}: all 100 captures failed");
                continue;
            }
            durations.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p50 = durations[durations.len() / 2];
            let p95 = durations[(durations.len() * 95) / 100].min(*durations.last().unwrap());
            println!(
                "[LIVE PERF] {label}: n={} failures={} p50={p50:.1}ms p95={p95:.1}ms \
                 avg_bytes={} processes_before={} processes_after={}",
                durations.len(),
                failures,
                bytes_total / durations.len(),
                processes_before,
                processes_after
            );
        }
    }

    fn system_process_count() -> usize {
        sysinfo::System::new_all()
            .map(|system| system.processes().len())
            .unwrap_or(0)
    }

    /// Live qualification: runs only when Screen Recording is granted and
    /// loudly reports a skip otherwise.
    #[tokio::test]
    async fn live_screen_capture_qualification() {
        let status = permissions::permission_status();
        if !status.screen_recording || !status.accessibility {
            eprintln!(
                "[LIVE SKIP] live_screen_capture_qualification skipped: Screen Recording and \
                 Accessibility must both be granted (status={status:?}). Grant them in System \
                 Settings → Privacy & Security → Screen Recording and Accessibility for the \
                 terminal/host running tests, restart it, and re-run."
            );
            return;
        }
        let geometry = match native_display_geometry(None) {
            Ok(geometry) => geometry,
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_screen_capture_qualification skipped: no usable display \
                     ({error}); permission status={status:?}"
                );
                return;
            }
        };
        println!(
            "[LIVE CAPTURE] permission={status:?} display={} bounds={:?} pixels={}x{}",
            geometry.display_id,
            geometry.bounds_rect(),
            geometry.pixel_width,
            geometry.pixel_height
        );

        let native = ScreenCaptureKitBackend;
        match native.capture(CaptureRequest::default()).await {
            Ok(full) => {
                println!(
                    "[LIVE CAPTURE] native full: {}x{} bytes={} backend={} duration_ms={}",
                    full.width,
                    full.height,
                    full.bytes.len(),
                    full.backend.as_str(),
                    full.duration_ms
                );
                assert_eq!(
                    (full.width, full.height),
                    (geometry.pixel_width, geometry.pixel_height),
                    "native full capture must use display pixel dimensions"
                );
            }
            Err(CaptureError::Unsupported(message)) => {
                eprintln!(
                    "[LIVE SKIP] native ScreenCaptureKit unavailable on this macOS ({message}); \
                     the service would use the legacy screencapture path"
                );
            }
            Err(error) => {
                panic!("native capture failed while permission was reported granted: {error}")
            }
        }

        let legacy = LegacyScreencaptureBackend::default();
        match legacy.capture(CaptureRequest::default()).await {
            Ok(frame) => println!(
                "[LIVE CAPTURE] legacy full: {}x{} bytes={} backend={} duration_ms={}",
                frame.width,
                frame.height,
                frame.bytes.len(),
                frame.backend.as_str(),
                frame.duration_ms
            ),
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] legacy screencapture failed in this environment ({error}); \
                     permission status={status:?}"
                );
            }
        }

        let region = Rect::new(10, 10, 200, 100);
        match native
            .capture(CaptureRequest {
                region: Some(region),
                ..CaptureRequest::default()
            })
            .await
        {
            Ok(frame) => println!(
                "[LIVE CAPTURE] native region {}x{}: {}x{} bytes={} duration_ms={}",
                region.width,
                region.height,
                frame.width,
                frame.height,
                frame.bytes.len(),
                frame.duration_ms
            ),
            Err(CaptureError::Unsupported(_)) => {}
            Err(error) => {
                eprintln!("[LIVE SKIP] native region capture failed in this environment ({error})")
            }
        }

        // Two fresh requests must each actually ask for a new capture. The
        // frames may be byte-identical when the screen is static, so compare
        // success plus reported metadata rather than pretending a static
        // screen must change.
        let first = capture_frame(None).await;
        let second = capture_frame(None).await;
        match (first, second) {
            (Ok(a), Ok(b)) => println!(
                "[LIVE CAPTURE] fresh pair: {}x{} / {}x{} backends={}/{} identical_bytes={}",
                a.width,
                a.height,
                b.width,
                b.height,
                a.backend.as_str(),
                b.backend.as_str(),
                a.bytes == b.bytes
            ),
            (Err(error), _) | (_, Err(error)) => {
                eprintln!("[LIVE SKIP] fresh-pair capture failed in this environment: {error}");
            }
        }
    }
}
