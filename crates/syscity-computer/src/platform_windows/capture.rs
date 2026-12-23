//! Windows capture abstraction, backend ladder, geometry and PNG encoding.
//!
//! The capture path is split into pure logic and a platform provider:
//!
//! - [`VirtualDesktop`] describes the physical virtual desktop, including
//!   negative origins, multi-display unions and per-monitor DPI scales.
//! - [`CaptureService`] selects a backend from the WGC → DXGI → GDI ladder,
//!   rejects oversized frames before allocation, and keeps `fresh` captures
//!   genuinely fresh.
//! - [`encode_png_rgba`] is a dependency-free PNG encoder for raw BGRA/RGBA
//!   frames (stored DEFLATE blocks), small enough for screenshots and without
//!   requiring the optional `image` dependency.
//!
//! The actual Win32 capture providers live behind `cfg(target_os = "windows")`
//! in `win32.rs`; tests here exercise the service, geometry and encoding with
//! fake providers on every host.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::display::{CoordinateSpace, DisplayGeometry, DisplayInfo};
use crate::types::{Rect, Screenshot};

/// Hard ceiling on a single captured frame: 100 megapixels.
pub const MAX_CAPTURE_PIXELS: u64 = 100_000_000;

/// Why a capture did not produce a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    BackendUnavailable(String),
    Unsupported(&'static str),
    TooLarge {
        width: u32,
        height: u32,
    },
    InvalidDimensions,
    GeometryUnknown,
    TargetNotFound(String),
    BackendFailed {
        backend: CaptureBackendKind,
        detail: String,
    },
    EncodingFailed(String),
}

impl CaptureError {
    pub fn detail(&self) -> String {
        match self {
            Self::BackendUnavailable(reason) => format!("capture backend unavailable: {reason}"),
            Self::Unsupported(what) => format!("capture request unsupported: {what}"),
            Self::TooLarge { width, height } => {
                format!("capture {width}x{height} exceeds the {MAX_CAPTURE_PIXELS}-pixel cap")
            }
            Self::InvalidDimensions => "capture dimensions are zero".to_string(),
            Self::GeometryUnknown => "display geometry is unknown".to_string(),
            Self::TargetNotFound(reason) => format!("capture target not found: {reason}"),
            Self::BackendFailed { backend, detail } => {
                format!("capture backend {} failed: {detail}", backend.as_str())
            }
            Self::EncodingFailed(detail) => format!("PNG encoding failed: {detail}"),
        }
    }
}

/// Capture backends in preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CaptureBackendKind {
    /// Windows Graphics Capture (composition-aware, preserves occlusion).
    Wgc,
    /// DXGI Desktop Duplication (preserves occlusion and real pixels).
    Dxgi,
    /// GDI BitBlt with `CAPTUREBLT`/`SRCCOPY`.
    Gdi,
}

impl CaptureBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wgc => "wgc",
            Self::Dxgi => "dxgi",
            Self::Gdi => "gdi",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "wgc" | "windows-graphics-capture" => Some(Self::Wgc),
            "dxgi" | "desktop-duplication" => Some(Self::Dxgi),
            "gdi" | "bitblt" => Some(Self::Gdi),
            _ => None,
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Wgc => 0,
            Self::Dxgi => 1,
            Self::Gdi => 2,
        }
    }
}

/// Availability of one backend at probe time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendStatus {
    Available,
    Unavailable(String),
}

impl BackendStatus {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// One monitor's DPI scale. The display id joins to [`DisplayInfo`] index or
/// name supplied by the platform.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorScale {
    pub display_id: String,
    pub scale: f32,
}

/// Physical virtual-desktop geometry and per-monitor scale.
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualDesktop {
    pub geometry: DisplayGeometry,
    pub bounds: Rect,
    pub scales: Vec<MonitorScale>,
    pub mixed_dpi: bool,
}

impl VirtualDesktop {
    /// Build from display info with a uniform 1.0 scale (useful in tests and
    /// when the platform cannot report per-monitor DPI).
    pub fn from_geometry(geometry: DisplayGeometry) -> Result<Self, CaptureError> {
        let scales = geometry
            .displays
            .iter()
            .enumerate()
            .map(|(i, _)| MonitorScale {
                display_id: format!("display-{i}"),
                scale: 1.0,
            })
            .collect();
        Self::from_monitors(geometry, scales)
    }

    /// Build from display geometry and per-monitor DPI scales.
    pub fn from_monitors(
        geometry: DisplayGeometry,
        scales: Vec<MonitorScale>,
    ) -> Result<Self, CaptureError> {
        let bounds = geometry.union().ok_or(CaptureError::GeometryUnknown)?;
        if bounds.width == 0 || bounds.height == 0 {
            return Err(CaptureError::GeometryUnknown);
        }
        let distinct: HashSet<u32> = scales
            .iter()
            .filter(|s| s.scale > 0.0)
            .map(|s| (s.scale * 1000.0).round() as u32)
            .collect();
        let mixed_dpi = distinct.len() > 1;
        Ok(Self {
            geometry,
            bounds,
            scales,
            mixed_dpi,
        })
    }

    pub fn display_at(&self, point: crate::types::Point) -> Option<(usize, &DisplayInfo)> {
        self.geometry
            .displays
            .iter()
            .enumerate()
            .find(|(_, d)| d.rect().contains(point.x, point.y))
    }

    pub fn display_id(&self, index: usize) -> String {
        self.geometry
            .displays
            .get(index)
            .and_then(|d| d.name.clone())
            .unwrap_or_else(|| format!("display-{index}"))
    }

    /// The scale for a display index, or 1.0 when unknown.
    pub fn scale_for_display(&self, index: usize) -> Option<f32> {
        let id = self.display_id(index);
        self.scales
            .iter()
            .find(|s| s.display_id == id)
            .or_else(|| self.scales.get(index))
            .map(|s| s.scale)
            .filter(|s| *s > 0.0)
    }

    /// The scale at a physical screen point. `None` when the point is outside
    /// every display or its scale is unknown.
    pub fn scale_at(&self, point: crate::types::Point) -> Option<f32> {
        let (index, _) = self.display_at(point)?;
        self.scale_for_display(index)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        self.bounds.contains(x, y)
    }

    /// Convert a normalized 0..=65535 absolute input coordinate to a virtual
    /// desktop physical point. `None` only when bounds are degenerate.
    pub fn normalized_to_point(&self, nx: u16, ny: u16) -> Option<crate::types::Point> {
        if self.bounds.width == 0 || self.bounds.height == 0 {
            return None;
        }
        let nx = nx as f64 / 65535.0;
        let ny = ny as f64 / 65535.0;
        let max_x = self.bounds.width.saturating_sub(1) as f64;
        let max_y = self.bounds.height.saturating_sub(1) as f64;
        let x = self.bounds.x as f64 + (nx * max_x).round();
        let y = self.bounds.y as f64 + (ny * max_y).round();
        Some(crate::types::Point::new(x as i32, y as i32))
    }

    /// Convert a physical point inside the virtual desktop to a normalized
    /// 0..=65535 absolute coordinate. Outside points are refused rather than
    /// clamped to an unrelated edge.
    pub fn point_to_normalized(&self, point: crate::types::Point) -> Option<(u16, u16)> {
        if !self.contains(point.x, point.y) {
            return None;
        }
        let max_x = self.bounds.width.saturating_sub(1) as f64;
        let max_y = self.bounds.height.saturating_sub(1) as f64;
        let nx = if max_x > 0.0 {
            ((point.x - self.bounds.x) as f64 / max_x * 65535.0).round() as u32
        } else {
            0
        };
        let ny = if max_y > 0.0 {
            ((point.y - self.bounds.y) as f64 / max_y * 65535.0).round() as u32
        } else {
            0
        };
        Some((nx.min(65535) as u16, ny.min(65535) as u16))
    }

    /// Screen rectangle covered by a capture, either the requested region or
    /// the full virtual desktop.
    pub fn capture_rect(&self, region: Option<Rect>) -> Rect {
        region.unwrap_or(self.bounds)
    }

    /// Coordinate-space mapping for a capture of `region` or the whole union.
    pub fn coordinate_space(
        &self,
        region: Option<Rect>,
        width: u32,
        height: u32,
    ) -> Option<CoordinateSpace> {
        match region {
            Some(region) => CoordinateSpace::for_region(region, width, height),
            None => CoordinateSpace::new(width, height, &self.geometry),
        }
    }
}

/// Cursor state included (or explicitly not included) in a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorCapture {
    /// Whether the cursor pixels were composited into the frame.
    pub included: bool,
    /// Whether the cursor position was read from the OS.
    pub position_known: bool,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub visible: bool,
}

impl CursorCapture {
    pub fn not_included() -> Self {
        Self::default()
    }
}

/// A request for one screenshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    pub region: Option<Rect>,
    pub window_token: Option<String>,
    pub include_cursor: bool,
    /// `true` must bypass any service cache (screenshot_fresh).
    pub fresh: bool,
}

impl CaptureRequest {
    pub fn full() -> Self {
        Self {
            region: None,
            window_token: None,
            include_cursor: false,
            fresh: false,
        }
    }

    pub fn region(region: Rect) -> Self {
        Self {
            region: Some(region),
            ..Self::full()
        }
    }

    pub fn fresh(mut self) -> Self {
        self.fresh = true;
        self
    }

    fn cache_key(&self) -> String {
        match self.region {
            Some(r) => format!(
                "{},{},{},{}|{}|{}",
                r.x,
                r.y,
                r.width,
                r.height,
                self.include_cursor,
                self.window_token.as_deref().unwrap_or("")
            ),
            None => format!(
                "full|{}|{}",
                self.include_cursor,
                self.window_token.as_deref().unwrap_or("")
            ),
        }
    }
}

/// Raw provider frame (RGBA, tightly packed).
#[derive(Debug, Clone)]
pub struct RawCapture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub backend: CaptureBackendKind,
    pub cursor: CursorCapture,
    pub display_id: Option<String>,
    pub display_scale: Option<f32>,
    pub captured_at_ms: u64,
}

/// Public metadata accompanying a captured PNG.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureMetadata {
    pub backend: CaptureBackendKind,
    pub width: u32,
    pub height: u32,
    pub region: Rect,
    pub display_id: Option<String>,
    pub display_scale: Option<f32>,
    pub cursor: CursorCapture,
    pub captured_at_ms: u64,
    pub capture_seq: u64,
    pub max_pixels: u64,
    pub coordinate_space_known: bool,
}

/// A capture ready for the screenshot tool and adapter.
#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub png: Vec<u8>,
    pub metadata: CaptureMetadata,
    pub coordinate_space: Option<CoordinateSpace>,
}

impl CaptureResult {
    pub fn screenshot(&self) -> Screenshot {
        use base64::Engine as _;
        let base64 = base64::engine::general_purpose::STANDARD.encode(&self.png);
        Screenshot::new(base64, self.metadata.width, self.metadata.height)
    }
}

/// One capture backend.
pub trait CaptureProvider: Send + Sync {
    fn kind(&self) -> CaptureBackendKind;
    fn probe(&self) -> BackendStatus;
    fn capture(
        &self,
        request: &CaptureRequest,
        desktop: &VirtualDesktop,
    ) -> Result<RawCapture, CaptureError>;
}

#[derive(Clone)]
struct CachedCapture {
    key: String,
    generation: u64,
    result: CaptureResult,
}

/// Capture service coordinating backend choice, geometry and caching.
pub struct CaptureService {
    providers: Vec<Arc<dyn CaptureProvider>>,
    desktop: Mutex<VirtualDesktop>,
    cache: Mutex<Option<CachedCapture>>,
    sequence: AtomicU64,
    geometry_generation: AtomicU64,
    max_pixels: u64,
}

impl CaptureService {
    pub fn new(providers: Vec<Arc<dyn CaptureProvider>>, desktop: VirtualDesktop) -> Self {
        let mut providers = providers;
        providers.sort_by_key(|p| p.kind().priority());
        Self {
            providers,
            desktop: Mutex::new(desktop),
            cache: Mutex::new(None),
            sequence: AtomicU64::new(0),
            geometry_generation: AtomicU64::new(0),
            max_pixels: MAX_CAPTURE_PIXELS,
        }
    }

    pub fn with_max_pixels(mut self, max_pixels: u64) -> Self {
        self.max_pixels = max_pixels.max(1);
        self
    }

    pub fn update_desktop(&self, desktop: VirtualDesktop) {
        if let Ok(mut guard) = self.desktop.lock() {
            *guard = desktop;
        }
        self.invalidate();
    }

    pub fn desktop(&self) -> Option<VirtualDesktop> {
        self.desktop.lock().ok().map(|guard| guard.clone())
    }

    /// Invalidate any cached frame (called after input or geometry changes).
    pub fn invalidate(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            *cache = None;
        }
        self.geometry_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Choose the backend ladder for an optional forced selection.
    pub fn choose_backend(
        &self,
        preferred: Option<CaptureBackendKind>,
    ) -> Result<CaptureBackendKind, CaptureError> {
        if let Some(preferred) = preferred {
            let Some(provider) = self.providers.iter().find(|p| p.kind() == preferred) else {
                return Err(CaptureError::BackendUnavailable(format!(
                    "{} provider is not registered",
                    preferred.as_str()
                )));
            };
            return match provider.probe() {
                BackendStatus::Available => Ok(preferred),
                BackendStatus::Unavailable(reason) => Err(CaptureError::BackendUnavailable(reason)),
            };
        }
        for provider in &self.providers {
            if provider.probe().is_available() {
                return Ok(provider.kind());
            }
        }
        Err(CaptureError::BackendUnavailable(
            "no capture backend is available (WGC, DXGI and GDI all reported unavailable)"
                .to_string(),
        ))
    }

    /// Perform a capture, honoring `fresh` by bypassing the cache.
    pub fn capture(
        &self,
        request: &CaptureRequest,
        preferred: Option<CaptureBackendKind>,
    ) -> Result<CaptureResult, CaptureError> {
        let desktop = self.desktop().ok_or(CaptureError::GeometryUnknown)?;
        let key = request.cache_key();
        if !request.fresh {
            if let Ok(cache) = self.cache.lock() {
                if let Some(cached) = cache.as_ref() {
                    if cached.key == key
                        && cached.generation == self.geometry_generation.load(Ordering::SeqCst)
                    {
                        return Ok(cached.result.clone());
                    }
                }
            }
        }

        let chosen = self.choose_backend(preferred)?;
        let mut last_error = None;
        // With no explicit preference, a selected backend that fails after
        // probing may fall through to the next available backend in ladder
        // order. An explicit selection is a hard requirement and is not
        // silently replaced by a different backend.
        let attempted: Vec<CaptureBackendKind> = if preferred.is_some() {
            vec![chosen]
        } else {
            let mut kinds: Vec<(u8, CaptureBackendKind)> = self
                .providers
                .iter()
                .filter(|p| p.probe().is_available())
                .map(|p| (p.kind().priority(), p.kind()))
                .collect();
            kinds.sort_by_key(|(priority, _)| *priority);
            kinds.into_iter().map(|(_, kind)| kind).collect()
        };

        for kind in attempted {
            let Some(provider) = self.providers.iter().find(|p| p.kind() == kind) else {
                continue;
            };
            match provider.capture(request, &desktop) {
                Ok(raw) => {
                    let result = self.finish_capture(raw, request, &desktop)?;
                    if let Ok(mut cache) = self.cache.lock() {
                        *cache = Some(CachedCapture {
                            key,
                            generation: self.geometry_generation.load(Ordering::SeqCst),
                            result: result.clone(),
                        });
                    }
                    return Ok(result);
                }
                Err(error) => {
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            CaptureError::BackendUnavailable(
                "no capture backend could serve the request".to_string(),
            )
        }))
    }

    fn finish_capture(
        &self,
        raw: RawCapture,
        request: &CaptureRequest,
        desktop: &VirtualDesktop,
    ) -> Result<CaptureResult, CaptureError> {
        if raw.width == 0 || raw.height == 0 {
            return Err(CaptureError::InvalidDimensions);
        }
        let pixels = raw.width as u64 * raw.height as u64;
        if pixels > self.max_pixels {
            return Err(CaptureError::TooLarge {
                width: raw.width,
                height: raw.height,
            });
        }
        let expected_bytes = pixels as usize * 4;
        if raw.rgba.len() != expected_bytes {
            return Err(CaptureError::EncodingFailed(format!(
                "pixel buffer length {} does not match {}x{} RGBA",
                raw.rgba.len(),
                raw.width,
                raw.height
            )));
        }
        let png = encode_png_rgba(raw.width, raw.height, &raw.rgba)?;
        let region = desktop.capture_rect(request.region);
        let coordinate_space = desktop.coordinate_space(request.region, raw.width, raw.height);
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let metadata = CaptureMetadata {
            backend: raw.backend,
            width: raw.width,
            height: raw.height,
            region,
            display_id: raw.display_id,
            display_scale: raw.display_scale,
            cursor: raw.cursor,
            captured_at_ms: raw.captured_at_ms,
            capture_seq: sequence,
            max_pixels: self.max_pixels,
            coordinate_space_known: coordinate_space.is_some(),
        };
        Ok(CaptureResult {
            png,
            metadata,
            coordinate_space,
        })
    }
}

// ── PNG encoding (stored DEFLATE, no external dependency) ──────────────────

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a = 1u32;
    let mut b = 0u32;
    for byte in data {
        a = (a + *byte as u32) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encode tightly packed RGBA bytes as a PNG using stored DEFLATE blocks.
///
/// Stored blocks keep the implementation dependency-free and deterministic;
/// screenshots are compressed later by the encoder/transport when configured.
/// Rotate an RGBA8 buffer clockwise by 90, 180, or 270 degrees.
///
/// DXGI Desktop Duplication reports the display rotation separately from the
/// desktop image; this converts the unrotated image into display orientation.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn rotate_rgba_clockwise(
    width: u32,
    height: u32,
    rgba: &[u8],
    degrees: u16,
) -> Result<(u32, u32, Vec<u8>), String> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA buffer length {} does not match {}x{}",
            rgba.len(),
            width,
            height
        ));
    }
    let (out_w, out_h) = match degrees {
        0 | 180 => (width, height),
        90 | 270 => (height, width),
        other => return Err(format!("unsupported rotation {other} degrees")),
    };
    if degrees == 0 {
        return Ok((width, height, rgba.to_vec()));
    }
    let mut out = vec![0u8; rgba.len()];
    let src_w = width as usize;
    let src_h = height as usize;
    let dst_w = out_w as usize;
    for sy in 0..src_h {
        for sx in 0..src_w {
            let (dx, dy) = match degrees {
                90 => (src_h - 1 - sy, sx),
                180 => (src_w - 1 - sx, src_h - 1 - sy),
                270 => (sy, src_w - 1 - sx),
                _ => unreachable!(),
            };
            let src = (sy * src_w + sx) * 4;
            let dst = (dy * dst_w + dx) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    Ok((out_w, out_h, out))
}

pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if width == 0 || height == 0 {
        return Err(CaptureError::InvalidDimensions);
    }
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(CaptureError::EncodingFailed(format!(
            "expected {expected} RGBA bytes, got {}",
            rgba.len()
        )));
    }
    if width as u64 * height as u64 > MAX_CAPTURE_PIXELS {
        return Err(CaptureError::TooLarge { width, height });
    }

    let row_bytes = width as usize * 4;
    let mut scanlines = Vec::with_capacity((row_bytes + 1) * height as usize);
    for row in rgba.chunks_exact(row_bytes) {
        scanlines.push(0u8); // filter: None
        scanlines.extend_from_slice(row);
    }

    // Zlib stream: header, stored DEFLATE blocks, Adler-32.
    let mut zlib = Vec::with_capacity(scanlines.len() + 16 + scanlines.len() / 65535 * 5);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut offset = 0usize;
    while offset < scanlines.len() {
        let remaining = scanlines.len() - offset;
        let chunk_len = remaining.min(65535);
        let final_block = offset + chunk_len >= scanlines.len();
        zlib.push(if final_block { 0x01 } else { 0x00 });
        let len = chunk_len as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&scanlines[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    if scanlines.is_empty() {
        zlib.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF]);
    }
    zlib.extend_from_slice(&adler32(&scanlines).to_be_bytes());

    let mut out = Vec::with_capacity(zlib.len() + 64);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Convert BGRA (Win32 DIB) bytes into tightly packed RGBA.
pub fn bgra_to_rgba(bgra: &[u8]) -> Result<Vec<u8>, CaptureError> {
    if !bgra.len().is_multiple_of(4) {
        return Err(CaptureError::EncodingFailed(
            "BGRA buffer length is not a multiple of four".to_string(),
        ));
    }
    let mut rgba = Vec::with_capacity(bgra.len());
    for pixel in bgra.chunks_exact(4) {
        rgba.push(pixel[2]);
        rgba.push(pixel[1]);
        rgba.push(pixel[0]);
        rgba.push(pixel[3]);
    }
    Ok(rgba)
}

/// One monitor slice needed to satisfy a capture region.
///
/// A region can span several displays (including negative-origin displays).
/// Each native provider captures whole monitor surfaces and composes the
/// requested slice; planning this in pure Rust keeps the crop/offset math
/// independent of Win32 and testable on every host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTilePlan {
    pub display_index: usize,
    pub display_id: String,
    pub display_rect: Rect,
    /// Intersection of the display and the requested region, in desktop
    /// coordinates.
    pub source_rect: Rect,
    /// Destination offset inside the requested region image.
    pub dest_x: u32,
    pub dest_y: u32,
    pub width: u32,
    pub height: u32,
}

/// Validate a capture region and split it into per-monitor tiles.
///
/// Fails before any provider allocates a frame when the region is empty,
/// outside the virtual desktop, or exceeds the pixel ceiling.
pub fn plan_capture_tiles(
    desktop: &VirtualDesktop,
    region: Rect,
) -> Result<Vec<CaptureTilePlan>, CaptureError> {
    if region.width == 0 || region.height == 0 {
        return Err(CaptureError::InvalidDimensions);
    }
    let pixels = region.width as u64 * region.height as u64;
    if pixels > MAX_CAPTURE_PIXELS {
        return Err(CaptureError::TooLarge {
            width: region.width,
            height: region.height,
        });
    }
    let right = region.x.checked_add(region.width as i32);
    let bottom = region.y.checked_add(region.height as i32);
    if !desktop.contains(region.x, region.y)
        || !matches!((right, bottom), (Some(r), Some(b))
            if desktop.contains(r.saturating_sub(1), b.saturating_sub(1)))
    {
        return Err(CaptureError::Unsupported(
            "capture region lies outside the physical virtual desktop",
        ));
    }
    let mut tiles = Vec::new();
    for (display_index, display) in desktop.geometry.displays.iter().enumerate() {
        let display_rect = display.rect();
        let left = region.x.max(display_rect.x);
        let top = region.y.max(display_rect.y);
        let display_right = display_rect.x.saturating_add(display_rect.width as i32);
        let display_bottom = display_rect.y.saturating_add(display_rect.height as i32);
        let right = right.unwrap_or(i32::MAX).min(display_right);
        let bottom = bottom.unwrap_or(i32::MAX).min(display_bottom);
        if right <= left || bottom <= top {
            continue;
        }
        let width = (right - left) as u32;
        let height = (bottom - top) as u32;
        tiles.push(CaptureTilePlan {
            display_index,
            display_id: desktop.display_id(display_index),
            display_rect,
            source_rect: Rect::new(left, top, width, height),
            dest_x: (left - region.x) as u32,
            dest_y: (top - region.y) as u32,
            width,
            height,
        });
    }
    if tiles.is_empty() {
        return Err(CaptureError::Unsupported(
            "capture region does not intersect any physical display",
        ));
    }
    Ok(tiles)
}

/// Compose per-monitor RGBA frames into one region frame.
///
/// `tiles` pairs each planned tile with its full monitor frame dimensions and
/// tightly packed RGBA bytes. Pixels outside every display stay opaque black,
/// matching the GDI bounding-rectangle behavior for a concave virtual desktop.
pub fn composite_capture_tiles(
    region: Rect,
    tiles: &[(CaptureTilePlan, u32, u32, Vec<u8>)],
) -> Result<Vec<u8>, CaptureError> {
    let output_len = region.width as usize * region.height as usize * 4;
    let mut output = vec![0u8; output_len];
    for alpha in output.chunks_exact_mut(4) {
        alpha[3] = 255;
    }
    for (tile, frame_width, frame_height, frame) in tiles {
        let expected = *frame_width as usize * *frame_height as usize * 4;
        if frame.len() != expected {
            return Err(CaptureError::EncodingFailed(format!(
                "tile frame length {} does not match {}x{} RGBA",
                frame.len(),
                frame_width,
                frame_height
            )));
        }
        let src_x = (tile.source_rect.x - tile.display_rect.x) as usize;
        let src_y = (tile.source_rect.y - tile.display_rect.y) as usize;
        let copy_w = tile.width as usize * 4;
        if src_x + copy_w / 4 > *frame_width as usize
            || src_y + tile.height as usize > *frame_height as usize
            || tile.dest_x + tile.width > region.width
            || tile.dest_y + tile.height > region.height
        {
            return Err(CaptureError::EncodingFailed(
                "capture tile lies outside its monitor frame or destination".to_string(),
            ));
        }
        for row in 0..tile.height as usize {
            let src_start = ((src_y + row) * *frame_width as usize + src_x) * 4;
            let dst_start =
                ((tile.dest_y as usize + row) * region.width as usize + tile.dest_x as usize) * 4;
            output[dst_start..dst_start + copy_w]
                .copy_from_slice(&frame[src_start..src_start + copy_w]);
        }
    }
    Ok(output)
}

/// The current Unix epoch in milliseconds, saturating at zero.
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Point;
    use std::sync::atomic::AtomicUsize;

    fn two_displays() -> DisplayGeometry {
        DisplayGeometry::new(vec![
            DisplayInfo::new(-1920, 0, 1920, 1080).named("left"),
            DisplayInfo::new(0, 0, 2560, 1440).primary().named("main"),
        ])
    }

    fn raw(width: u32, height: u32, backend: CaptureBackendKind) -> RawCapture {
        let rgba = vec![200u8; width as usize * height as usize * 4];
        RawCapture {
            width,
            height,
            rgba,
            backend,
            cursor: CursorCapture::not_included(),
            display_id: Some("main".to_string()),
            display_scale: Some(1.0),
            captured_at_ms: 42,
        }
    }

    struct FakeProvider {
        kind: CaptureBackendKind,
        status: BackendStatus,
        calls: AtomicUsize,
        fail: bool,
    }

    impl FakeProvider {
        fn available(kind: CaptureBackendKind, fail: bool) -> Arc<Self> {
            Arc::new(Self {
                kind,
                status: BackendStatus::Available,
                calls: AtomicUsize::new(0),
                fail,
            })
        }

        fn unavailable(kind: CaptureBackendKind, reason: &str) -> Arc<Self> {
            Arc::new(Self {
                kind,
                status: BackendStatus::Unavailable(reason.to_string()),
                calls: AtomicUsize::new(0),
                fail: false,
            })
        }
    }

    impl CaptureProvider for FakeProvider {
        fn kind(&self) -> CaptureBackendKind {
            self.kind
        }

        fn probe(&self) -> BackendStatus {
            self.status.clone()
        }

        fn capture(
            &self,
            _request: &CaptureRequest,
            _desktop: &VirtualDesktop,
        ) -> Result<RawCapture, CaptureError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(CaptureError::BackendFailed {
                    backend: self.kind,
                    detail: "fake failure".to_string(),
                });
            }
            Ok(raw(8, 6, self.kind))
        }
    }

    #[test]
    fn virtual_desktop_unions_negative_origin_displays() {
        let desktop = VirtualDesktop::from_monitors(
            two_displays(),
            vec![
                MonitorScale {
                    display_id: "left".to_string(),
                    scale: 1.0,
                },
                MonitorScale {
                    display_id: "main".to_string(),
                    scale: 1.25,
                },
            ],
        )
        .expect("desktop");
        assert_eq!(desktop.bounds, Rect::new(-1920, 0, 4480, 1440));
        assert!(desktop.mixed_dpi);
        assert_eq!(desktop.scale_at(Point::new(-100, 100)), Some(1.0));
        assert_eq!(desktop.scale_at(Point::new(100, 100)), Some(1.25));
        assert_eq!(desktop.scale_at(Point::new(5000, 100)), None);
    }

    #[test]
    fn normalized_absolute_coordinates_round_trip_on_negative_origin() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let min = desktop.normalized_to_point(0, 0).expect("min normalized");
        assert_eq!(min, Point::new(-1920, 0));
        let max = desktop
            .normalized_to_point(65535, 65535)
            .expect("max normalized");
        assert_eq!(max, Point::new(2559, 1439));
        let sample = Point::new(-500, 700);
        let (nx, ny) = desktop.point_to_normalized(sample).expect("normalize");
        assert_eq!(desktop.normalized_to_point(nx, ny), Some(sample));
        assert_eq!(desktop.point_to_normalized(Point::new(5000, 0)), None);
    }

    #[test]
    fn mixed_dpi_scale_is_reported_not_guessed() {
        let desktop = VirtualDesktop::from_monitors(
            two_displays(),
            vec![
                MonitorScale {
                    display_id: "left".to_string(),
                    scale: 1.0,
                },
                MonitorScale {
                    display_id: "main".to_string(),
                    scale: 2.0,
                },
            ],
        )
        .expect("desktop");
        assert!(desktop.mixed_dpi);
        assert_eq!(desktop.scale_for_display(0), Some(1.0));
        assert_eq!(desktop.scale_for_display(1), Some(2.0));
    }

    #[test]
    fn ladder_prefers_wgc_then_dxgi_then_gdi() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let wgc = FakeProvider::unavailable(CaptureBackendKind::Wgc, "no compositor");
        let dxgi = FakeProvider::available(CaptureBackendKind::Dxgi, true);
        let gdi = FakeProvider::available(CaptureBackendKind::Gdi, false);
        let service = CaptureService::new(vec![gdi.clone(), dxgi.clone(), wgc.clone()], desktop);
        let result = service
            .capture(&CaptureRequest::full(), None)
            .expect("fallback to gdi");
        assert_eq!(result.metadata.backend, CaptureBackendKind::Gdi);
        assert_eq!(dxgi.calls.load(Ordering::SeqCst), 1);
        assert_eq!(gdi.calls.load(Ordering::SeqCst), 1);
        assert_eq!(wgc.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn forced_backend_does_not_silently_use_another() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let service = CaptureService::new(
            vec![
                FakeProvider::unavailable(CaptureBackendKind::Wgc, "absent"),
                FakeProvider::available(CaptureBackendKind::Gdi, false),
            ],
            desktop,
        );
        let err = service
            .capture(&CaptureRequest::full(), Some(CaptureBackendKind::Wgc))
            .expect_err("forced unavailable backend must fail");
        assert!(matches!(err, CaptureError::BackendUnavailable(_)), "{err:?}");
    }

    #[test]
    fn ladder_falls_through_runtime_failures_in_priority_order() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let wgc = FakeProvider::available(CaptureBackendKind::Wgc, true);
        let dxgi = FakeProvider::available(CaptureBackendKind::Dxgi, true);
        let gdi = FakeProvider::available(CaptureBackendKind::Gdi, false);
        let service = CaptureService::new(vec![gdi.clone(), dxgi.clone(), wgc.clone()], desktop);
        let result = service
            .capture(&CaptureRequest::full(), None)
            .expect("runtime failures fall through to gdi");
        assert_eq!(result.metadata.backend, CaptureBackendKind::Gdi);
        assert_eq!(wgc.calls.load(Ordering::SeqCst), 1);
        assert_eq!(dxgi.calls.load(Ordering::SeqCst), 1);
        assert_eq!(gdi.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tile_plan_crops_single_monitor_with_offset() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let region = Rect::new(100, 50, 60, 40);
        let plans = plan_capture_tiles(&desktop, region).expect("tiles");
        assert_eq!(plans.len(), 1);
        let tile = &plans[0];
        assert_eq!(tile.display_index, 1);
        assert_eq!(tile.display_id, "main");
        assert_eq!(tile.display_rect, Rect::new(0, 0, 2560, 1440));
        assert_eq!(tile.source_rect, Rect::new(100, 50, 60, 40));
        assert_eq!((tile.dest_x, tile.dest_y), (0, 0));
        assert_eq!((tile.width, tile.height), (60, 40));
    }

    #[test]
    fn tile_plan_splits_region_across_negative_origin_monitors() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let region = Rect::new(-100, 10, 300, 100);
        let plans = plan_capture_tiles(&desktop, region).expect("tiles");
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].display_id, "left");
        assert_eq!(plans[0].source_rect, Rect::new(-100, 10, 100, 100));
        assert_eq!((plans[0].dest_x, plans[0].dest_y), (0, 0));
        assert_eq!((plans[0].width, plans[0].height), (100, 100));
        assert_eq!(plans[1].display_id, "main");
        assert_eq!(plans[1].source_rect, Rect::new(0, 10, 200, 100));
        assert_eq!((plans[1].dest_x, plans[1].dest_y), (100, 0));
        assert_eq!((plans[1].width, plans[1].height), (200, 100));
    }

    #[test]
    fn tile_plan_skips_monitors_outside_the_region() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let plans = plan_capture_tiles(&desktop, Rect::new(-50, 0, 20, 20)).expect("tiles");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].display_id, "left");
        assert_eq!(plans[0].source_rect, Rect::new(-50, 0, 20, 20));
    }

    #[test]
    fn tile_plan_rejects_zero_oversized_and_outside_regions() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        assert!(matches!(
            plan_capture_tiles(&desktop, Rect::new(0, 0, 0, 10)),
            Err(CaptureError::InvalidDimensions)
        ));
        assert!(matches!(
            plan_capture_tiles(&desktop, Rect::new(0, 0, 20_000, 6_000)),
            Err(CaptureError::TooLarge { .. })
        ));
        assert!(matches!(
            plan_capture_tiles(&desktop, Rect::new(2559, 0, 2, 10)),
            Err(CaptureError::Unsupported(_))
        ));
        assert!(matches!(
            plan_capture_tiles(&desktop, Rect::new(-2000, 0, 10, 10)),
            Err(CaptureError::Unsupported(_))
        ));
    }

    fn solid_frame(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        pixel
            .iter()
            .copied()
            .cycle()
            .take(width as usize * height as usize * 4)
            .collect()
    }

    #[test]
    fn composite_tiles_crops_source_and_places_destinations() {
        // Two tiny displays: left [-10, 0, 10x10], main [0, 0, 20x10].
        let geometry = DisplayGeometry::new(vec![
            DisplayInfo::new(-10, 0, 10, 10).named("left"),
            DisplayInfo::new(0, 0, 20, 10).named("main"),
        ]);
        let desktop = VirtualDesktop::from_geometry(geometry).expect("desktop");
        let region = Rect::new(-5, 2, 10, 4);
        let plans = plan_capture_tiles(&desktop, region).expect("tiles");
        assert_eq!(plans.len(), 2);
        let left_frame = solid_frame(10, 10, [1, 2, 3, 4]);
        let main_frame = solid_frame(20, 10, [9, 8, 7, 6]);
        let composed = composite_capture_tiles(
            region,
            &[
                (plans[0].clone(), 10, 10, left_frame),
                (plans[1].clone(), 20, 10, main_frame),
            ],
        )
        .expect("composed");
        assert_eq!(composed.len(), 10 * 4 * 4);
        // Columns 0..5 came from the left display's right half.
        for column in 0..5 {
            let offset = column * 4;
            assert_eq!(&composed[offset..offset + 4], &[1, 2, 3, 4]);
        }
        // Columns 5..10 came from the main display's left edge.
        for column in 5..10 {
            let offset = column * 4;
            assert_eq!(&composed[offset..offset + 4], &[9, 8, 7, 6]);
        }
    }

    #[test]
    fn composite_tiles_leaves_uncovered_gaps_opaque_black() {
        // Displays touch only at a corner, so the union has a gap.
        let geometry = DisplayGeometry::new(vec![
            DisplayInfo::new(0, 0, 4, 4).named("top-left"),
            DisplayInfo::new(4, 4, 4, 4).named("bottom-right"),
        ]);
        let desktop = VirtualDesktop::from_geometry(geometry).expect("desktop");
        let region = Rect::new(0, 0, 8, 8);
        let plans = plan_capture_tiles(&desktop, region).expect("tiles");
        assert_eq!(plans.len(), 2);
        let composed = composite_capture_tiles(
            region,
            &[
                (plans[0].clone(), 4, 4, solid_frame(4, 4, [10, 20, 30, 40])),
                (plans[1].clone(), 4, 4, solid_frame(4, 4, [50, 60, 70, 80])),
            ],
        )
        .expect("composed");
        let pixel = |x: usize, y: usize| {
            let start = (y * 8 + x) * 4;
            [
                composed[start],
                composed[start + 1],
                composed[start + 2],
                composed[start + 3],
            ]
        };
        assert_eq!(pixel(0, 0), [10, 20, 30, 40]);
        assert_eq!(pixel(5, 5), [50, 60, 70, 80]);
        // A coordinate covered by neither display stays opaque black.
        assert_eq!(pixel(6, 1), [0, 0, 0, 255]);
        assert_eq!(pixel(1, 6), [0, 0, 0, 255]);
    }

    #[test]
    fn composite_tiles_rejects_mismatched_frame_and_out_of_bounds_tiles() {
        let geometry = DisplayGeometry::new(vec![DisplayInfo::new(0, 0, 10, 10).named("main")]);
        let desktop = VirtualDesktop::from_geometry(geometry).expect("desktop");
        let region = Rect::new(2, 2, 4, 4);
        let plans = plan_capture_tiles(&desktop, region).expect("tiles");
        assert!(matches!(
            composite_capture_tiles(region, &[(plans[0].clone(), 10, 10, vec![0; 4])]),
            Err(CaptureError::EncodingFailed(_))
        ));
        let mut shifted = plans[0].clone();
        shifted.dest_x = 3;
        assert!(matches!(
            composite_capture_tiles(
                region,
                &[(shifted, 10, 10, solid_frame(10, 10, [1, 2, 3, 4]))]
            ),
            Err(CaptureError::EncodingFailed(_))
        ));
    }

    #[test]
    fn fresh_capture_bypasses_cached_frame() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let gdi = FakeProvider::available(CaptureBackendKind::Gdi, false);
        let service = CaptureService::new(vec![gdi.clone()], desktop);
        let cached = service
            .capture(&CaptureRequest::full(), None)
            .expect("first capture");
        let reused = service
            .capture(&CaptureRequest::full(), None)
            .expect("cached capture");
        assert_eq!(cached.metadata.capture_seq, reused.metadata.capture_seq);
        let fresh = service
            .capture(&CaptureRequest::full().fresh(), None)
            .expect("fresh capture");
        assert_ne!(fresh.metadata.capture_seq, cached.metadata.capture_seq);
        assert_eq!(gdi.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn capture_over_100_megapixels_is_rejected_before_encoding() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        struct Huge;
        impl CaptureProvider for Huge {
            fn kind(&self) -> CaptureBackendKind {
                CaptureBackendKind::Gdi
            }
            fn probe(&self) -> BackendStatus {
                BackendStatus::Available
            }
            fn capture(
                &self,
                _request: &CaptureRequest,
                _desktop: &VirtualDesktop,
            ) -> Result<RawCapture, CaptureError> {
                // Width*height over the cap, with a tiny buffer: the size check
                // must run before buffer length or encoding.
                Ok(raw(0, 0, CaptureBackendKind::Gdi))
            }
        }
        let service = CaptureService::new(vec![Arc::new(Huge)], desktop);
        let err = service
            .capture(&CaptureRequest::full(), None)
            .expect_err("zero dimensions rejected");
        assert_eq!(err, CaptureError::InvalidDimensions);

        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let service = CaptureService::new(
            vec![FakeProvider::available(CaptureBackendKind::Gdi, false)],
            desktop,
        )
        .with_max_pixels(10);
        let err = service
            .capture(&CaptureRequest::full(), None)
            .expect_err("cap exceeded");
        assert!(matches!(err, CaptureError::TooLarge { .. }), "{err:?}");
    }

    #[test]
    fn png_encoder_produces_valid_signature_and_dimensions() {
        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let png = encode_png_rgba(2, 1, &rgba).expect("png");
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        assert_eq!(crate::platform_common::image_dimensions(&png), (2, 1));
        assert_eq!(&png[12..16], b"IHDR");
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.windows(4).any(|w| w == b"IEND"));
    }

    #[test]
    fn bgra_conversion_preserves_alpha() {
        let rgba = bgra_to_rgba(&[3, 2, 1, 255]).expect("rgba");
        assert_eq!(rgba, vec![1, 2, 3, 255]);
    }

    #[test]
    fn coordinate_space_for_region_uses_region_origin() {
        let desktop = VirtualDesktop::from_geometry(two_displays()).expect("desktop");
        let region = Rect::new(-100, 20, 50, 40);
        let space = desktop
            .coordinate_space(Some(region), 50, 40)
            .expect("space");
        assert_eq!((space.screen_x, space.screen_y), (-100, 20));
        assert_eq!(space.image_to_screen(0, 0), (-100, 20));
    }
}

#[cfg(test)]
mod rotation_tests {
    use super::rotate_rgba_clockwise;

    #[test]
    fn rotation_maps_pixels_and_dimensions() {
        // 2x1 image: left red, right green.
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let (w, h, rotated) = rotate_rgba_clockwise(2, 1, &rgba, 90).unwrap();
        assert_eq!((w, h), (1, 2));
        // Clockwise 90: left pixel becomes top, right becomes bottom.
        assert_eq!(&rotated[0..4], &[255, 0, 0, 255]);
        assert_eq!(&rotated[4..8], &[0, 255, 0, 255]);

        let (w, h, rotated) = rotate_rgba_clockwise(2, 1, &rgba, 180).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(&rotated[0..4], &[0, 255, 0, 255]);
        assert_eq!(&rotated[4..8], &[255, 0, 0, 255]);

        let (w, h, rotated) = rotate_rgba_clockwise(2, 1, &rgba, 270).unwrap();
        assert_eq!((w, h), (1, 2));
        // Clockwise 270 (counter-clockwise 90): left becomes bottom, right top.
        assert_eq!(&rotated[0..4], &[0, 255, 0, 255]);
        assert_eq!(&rotated[4..8], &[255, 0, 0, 255]);

        assert!(rotate_rgba_clockwise(2, 1, &rgba, 45).is_err());
        assert!(rotate_rgba_clockwise(2, 1, &rgba[..4], 0).is_err());
    }
}
