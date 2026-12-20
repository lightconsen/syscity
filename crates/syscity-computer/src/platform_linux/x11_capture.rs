//! Native X11 capture: raw ZPixmap → cropped RGB, XFixes cursor compositing,
//! PNG encoding and the controlled legacy-CLI fallback catalogue.

#[cfg(target_os = "linux")]
use base64::Engine as _;

use crate::types::Rect;

/// Native backend identifier in capture diagnostics.
pub const BACKEND_X11_NATIVE: &str = "x11_native";
/// Legacy CLI fallback identifier.
pub const BACKEND_X11_LEGACY_CLI: &str = "x11_legacy_cli";

/// Capture utilities tried in order when the native path cannot be used.
pub const LEGACY_CAPTURE_TOOLS: [&str; 4] = ["maim", "import", "gnome-screenshot", "flameshot"];

/// Raw pixel buffer straight from `GetImage` or a test fake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawImage {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// X11 visual depth (24 or 32 supported).
    pub depth: u8,
    pub bytes: Vec<u8>,
}

/// An XFixes cursor bitmap (ARGB words).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorBitmap {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub xhot: u32,
    pub yhot: u32,
    pub pixels_argb: Vec<u32>,
}

/// What to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    /// Root-screen rectangle; `Rect::new(0,0,w,h)` style root coordinates.
    pub region: Rect,
    pub include_cursor: bool,
    /// Diagnostic backend label (`x11_native` / `x11_legacy_cli`).
    pub backend: String,
}

/// A decoded, cropped capture ready for encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedImage {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Row-major RGB triples.
    pub rgb: Vec<u8>,
    pub backend: String,
    pub cursor_composited: bool,
}

/// Which legacy tool to run and the diagnostic label to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCapturePlan {
    pub tool: String,
    pub backend: String,
    /// Reason the native path was not used.
    pub fallback_reason: Option<String>,
}

impl LegacyCapturePlan {
    pub fn new(tool: impl Into<String>, fallback_reason: Option<String>) -> Self {
        Self {
            tool: tool.into(),
            backend: BACKEND_X11_LEGACY_CLI.to_string(),
            fallback_reason,
        }
    }
}

/// Decide whether the legacy CLI path should be used.
///
/// An explicit `backend` of `x11_legacy_cli` (set by `SYSCITY_LINUX_NATIVE_X11=0`)
/// always yields the legacy plan. Native availability errors produce a legacy
/// plan carrying the reason. Only a genuinely native request is served by X11.
pub fn choose_capture_backend(
    native_available: bool,
    native_error: Option<&str>,
    legacy_override: bool,
) -> Result<&'static str, LegacyCapturePlan> {
    if legacy_override {
        return Err(LegacyCapturePlan::new(
            LEGACY_CAPTURE_TOOLS[0],
            Some("SYSCITY_LINUX_NATIVE_X11=0".to_string()),
        ));
    }
    if native_available {
        Ok(BACKEND_X11_NATIVE)
    } else {
        Err(LegacyCapturePlan::new(
            LEGACY_CAPTURE_TOOLS[0],
            native_error.map(str::to_string),
        ))
    }
}

/// Parse `SYSCITY_LINUX_NATIVE_X11` (0/false/off disables the native path).
pub fn native_x11_enabled() -> bool {
    match std::env::var("SYSCITY_LINUX_NATIVE_X11") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"),
        Err(_) => true,
    }
}

/// Convert a raw ZPixmap to RGB, validating dimensions and buffer length.
///
/// Supports 24/32-bit depths with 4 bytes per pixel (the common BGRX layout
/// from an LSB-first TrueColor server) and 24bpp packed BGR. The pixel format
/// assumption is explicit: an unsupported depth returns an error instead of
/// producing garbage pixels.
pub fn raw_to_rgb(raw: &RawImage) -> Result<Vec<u8>, String> {
    let width = raw.width as usize;
    let height = raw.height as usize;
    if width == 0 || height == 0 {
        return Err("capture region has zero area".to_string());
    }
    if !matches!(raw.depth, 24 | 32) {
        return Err(format!("unsupported X11 capture depth {}", raw.depth));
    }
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| "capture dimensions overflow".to_string())?;
    if raw.bytes.len() == pixels * 4 {
        let mut rgb = Vec::with_capacity(pixels * 3);
        for px in raw.bytes.chunks_exact(4) {
            // LSB-first TrueColor: B, G, R, X.
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        return Ok(rgb);
    }
    if raw.bytes.len() == pixels * 3 {
        let mut rgb = Vec::with_capacity(pixels * 3);
        for px in raw.bytes.chunks_exact(3) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        return Ok(rgb);
    }
    Err(format!(
        "raw capture buffer has {} bytes, expected {} or {} for {}x{}",
        raw.bytes.len(),
        pixels * 4,
        pixels * 3,
        width,
        height
    ))
}

fn crop_rgb(
    rgb: &[u8],
    raw_origin: (i32, i32),
    width: u32,
    height: u32,
    region: Rect,
) -> Result<Vec<u8>, String> {
    if region.width == 0 || region.height == 0 {
        return Err("capture region has zero area".to_string());
    }
    // Region is in root coordinates; translate to offsets inside the raw
    // buffer before clamping.
    let rel_x = region.x - raw_origin.0;
    let rel_y = region.y - raw_origin.1;
    let x0 = rel_x.max(0) as u32;
    let y0 = rel_y.max(0) as u32;
    let x1 = (rel_x as i64 + region.width as i64).clamp(0, width as i64) as u32;
    let y1 = (rel_y as i64 + region.height as i64).clamp(0, height as i64) as u32;
    if x1 <= x0 || y1 <= y0 {
        return Err(format!(
            "capture region {region:?} lies outside {width}x{height} at {raw_origin:?}"
        ));
    }
    let out_w = x1 - x0;
    let out_h = y1 - y0;
    let mut out = Vec::with_capacity(out_w as usize * out_h as usize * 3);
    for y in y0..y1 {
        let row = ((y * width + x0) * 3) as usize;
        let len = out_w as usize * 3;
        out.extend_from_slice(&rgb[row..row + len]);
    }
    Ok(out)
}

fn composite_pixel(dst: &mut [u8], src: u8, alpha: u8) {
    // XFixes cursor pixels are premultiplied ARGB.
    let a = alpha as u32;
    for c in dst.iter_mut().take(3) {
        let s = src as u32;
        let d = *c as u32;
        *c = (s + (d * (255 - a) + 127) / 255).min(255) as u8;
    }
}

fn composite_cursor(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    origin: (i32, i32),
    cursor: &CursorBitmap,
) {
    if cursor.width == 0 || cursor.height == 0 {
        return;
    }
    let left = cursor.x - cursor.xhot as i32;
    let top = cursor.y - cursor.yhot as i32;
    for cy in 0..cursor.height {
        for cx in 0..cursor.width {
            let idx = (cy * cursor.width + cx) as usize;
            let Some(argb) = cursor.pixels_argb.get(idx).copied() else {
                return;
            };
            let alpha = ((argb >> 24) & 0xff) as u8;
            if alpha == 0 {
                continue;
            }
            let sx = left + cx as i32;
            let sy = top + cy as i32;
            let dx = sx - origin.0;
            let dy = sy - origin.1;
            if dx < 0 || dy < 0 || dx >= width as i32 || dy >= height as i32 {
                continue;
            }
            let offset = ((dy as u32 * width + dx as u32) * 3) as usize;
            if let Some(pixel) = rgb.get_mut(offset..offset + 3) {
                let r = ((argb >> 16) & 0xff) as u8;
                let g = ((argb >> 8) & 0xff) as u8;
                let b = (argb & 0xff) as u8;
                composite_pixel(&mut pixel[0..1], r, alpha);
                composite_pixel(&mut pixel[1..2], g, alpha);
                composite_pixel(&mut pixel[2..3], b, alpha);
            }
        }
    }
}

/// Crop `raw` to the requested region and composite the cursor when asked.
///
/// The capture's `x`/`y` stay in **root coordinates** (which for the union of
/// a multi-monitor layout may be negative), so cursor placement and click
/// mapping use one origin. The `RawImage.x/y` is the root coordinate of the
/// raw buffer's top-left pixel.
pub fn compose_capture(
    raw: &RawImage,
    cursor: Option<&CursorBitmap>,
    request: &CaptureRequest,
) -> Result<CapturedImage, String> {
    let full_rgb = raw_to_rgb(raw)?;
    let rgb = crop_rgb(&full_rgb, (raw.x, raw.y), raw.width, raw.height, request.region)?;
    let x0 = request.region.x.max(raw.x);
    let y0 = request.region.y.max(raw.y);
    let x1 = (request.region.x as i64 + request.region.width as i64)
        .min(raw.x as i64 + raw.width as i64) as i32;
    let y1 = (request.region.y as i64 + request.region.height as i64)
        .min(raw.y as i64 + raw.height as i64) as i32;
    let width = (x1 - x0) as u32;
    let height = (y1 - y0) as u32;
    let mut rgb = rgb;
    let mut cursor_composited = false;
    if request.include_cursor {
        if let Some(cursor) = cursor {
            composite_cursor(&mut rgb, width, height, (x0, y0), cursor);
            cursor_composited = true;
        }
    }
    Ok(CapturedImage {
        x: x0,
        y: y0,
        width,
        height,
        rgb,
        backend: request.backend.clone(),
        cursor_composited,
    })
}

/// Encode a captured RGB image to base64 PNG.
#[cfg(target_os = "linux")]
pub fn encode_png(image: &CapturedImage) -> Result<String, String> {
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, image.width, image.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(&image.rgb)
            .map_err(|e| format!("png encode: {e}"))?;
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(&png_bytes))
}

/// Tests and non-Linux hosts have no PNG encoder dependency; encode PPM
/// bytes base64 as a clearly-labelled stand-in is not acceptable for a real
/// screenshot, so this reports the platform limitation.
#[cfg(not(target_os = "linux"))]
pub fn encode_png(_image: &CapturedImage) -> Result<String, String> {
    Err("native X11 PNG encoding is only available on Linux".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_2x2() -> RawImage {
        // BGRX pixels: red, green / blue, white.
        let pixels: [[u8; 4]; 4] = [
            [0, 0, 255, 0],
            [0, 255, 0, 0],
            [255, 0, 0, 0],
            [255, 255, 255, 0],
        ];
        RawImage {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            depth: 24,
            bytes: pixels.iter().flatten().copied().collect(),
        }
    }

    #[test]
    fn raw_to_rgb_decodes_bgrx() {
        let rgb = raw_to_rgb(&raw_2x2()).unwrap();
        assert_eq!(rgb, vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
    }

    #[test]
    fn raw_to_rgb_rejects_unsupported_depth_and_short_buffer() {
        let mut raw = raw_2x2();
        raw.depth = 16;
        assert!(raw_to_rgb(&raw).unwrap_err().contains("depth"));
        let mut raw = raw_2x2();
        raw.bytes.pop();
        assert!(raw_to_rgb(&raw).is_err());
    }

    #[test]
    fn crop_uses_region_offsets_and_keeps_root_origin() {
        let raw = RawImage {
            x: -10,
            y: 5,
            width: 2,
            height: 2,
            depth: 24,
            bytes: raw_2x2().bytes,
        };
        let request = CaptureRequest {
            region: Rect::new(-10, 5, 1, 1),
            include_cursor: false,
            backend: BACKEND_X11_NATIVE.into(),
        };
        let out = compose_capture(&raw, None, &request).unwrap();
        assert_eq!((out.x, out.y), (-10, 5));
        assert_eq!(out.rgb, vec![255, 0, 0]);
        // Region partly outside the raw buffer clamps to the buffer but
        // preserves the root origin.
        let request = CaptureRequest {
            region: Rect::new(-11, 5, 2, 1),
            include_cursor: false,
            backend: BACKEND_X11_NATIVE.into(),
        };
        let out = compose_capture(&raw, None, &request).unwrap();
        assert_eq!((out.x, out.y, out.width, out.height), (-10, 5, 1, 1));
    }

    #[test]
    fn cursor_composites_premultiplied_argb_with_hotspot() {
        let raw = RawImage {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            depth: 24,
            bytes: raw_2x2().bytes,
        };
        let cursor = CursorBitmap {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            xhot: 0,
            yhot: 0,
            // Fully opaque black at the top-left pixel.
            pixels_argb: vec![0xFF00_0000],
        };
        let request = CaptureRequest {
            region: Rect::new(0, 0, 2, 2),
            include_cursor: true,
            backend: BACKEND_X11_NATIVE.into(),
        };
        let out = compose_capture(&raw, Some(&cursor), &request).unwrap();
        assert!(out.cursor_composited);
        assert_eq!(&out.rgb[0..3], &[0, 0, 0]);
        assert_eq!(&out.rgb[3..6], &[0, 255, 0]);
    }

    #[test]
    fn cursor_outside_region_is_clipped_without_error() {
        let raw = raw_2x2();
        let cursor = CursorBitmap {
            x: 100,
            y: 100,
            width: 1,
            height: 1,
            xhot: 0,
            yhot: 0,
            pixels_argb: vec![0xFFFF_FFFF],
        };
        let request = CaptureRequest {
            region: Rect::new(0, 0, 2, 2),
            include_cursor: true,
            backend: BACKEND_X11_NATIVE.into(),
        };
        let out = compose_capture(&raw, Some(&cursor), &request).unwrap();
        assert!(out.cursor_composited);
        assert_eq!(out.rgb, raw_to_rgb(&raw).unwrap());
    }

    #[test]
    fn cursor_omitted_when_include_cursor_false() {
        let raw = raw_2x2();
        let cursor = CursorBitmap {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            xhot: 0,
            yhot: 0,
            pixels_argb: vec![0xFF00_0000],
        };
        let request = CaptureRequest {
            region: Rect::new(0, 0, 2, 2),
            include_cursor: false,
            backend: BACKEND_X11_NATIVE.into(),
        };
        let out = compose_capture(&raw, Some(&cursor), &request).unwrap();
        assert!(!out.cursor_composited);
        assert_eq!(&out.rgb[0..3], &[255, 0, 0]);
    }

    #[test]
    fn legacy_backend_choice_is_explicit() {
        assert_eq!(choose_capture_backend(true, None, false).unwrap(), BACKEND_X11_NATIVE);
        let plan = choose_capture_backend(true, None, true).unwrap_err();
        assert_eq!(plan.backend, BACKEND_X11_LEGACY_CLI);
        assert_eq!(plan.tool, "maim");
        let plan = choose_capture_backend(false, Some("no DISPLAY"), false).unwrap_err();
        assert_eq!(plan.fallback_reason.as_deref(), Some("no DISPLAY"));
        assert_eq!(plan.backend, BACKEND_X11_LEGACY_CLI);
    }
}
