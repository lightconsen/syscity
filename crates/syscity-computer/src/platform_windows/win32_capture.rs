//! Native Windows capture providers: Windows.Graphics.Capture (WGC) and DXGI
//! Desktop Duplication, with GDI BitBlt retained as the final ladder rung.
//!
//! Both native providers capture each physical monitor touched by the
//! requested region, read the compositor surface back through a staging
//! D3D11 texture, and compose the region with the pure [`plan_capture_tiles`]
//! and [`composite_capture_tiles`] helpers from `capture.rs`. A provider
//! reports `BackendUnavailable` only from static capability checks; runtime
//! failures are `BackendFailed`, so the unforced WGC → DXGI → GDI ladder can
//! fall through while a forced backend remains a hard failure.

#![allow(unsafe_code)]

use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
    DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

use crate::platform_windows::capture::{
    bgra_to_rgba, composite_capture_tiles, encode_png_rgba, now_unix_ms, plan_capture_tiles,
    BackendStatus, CaptureBackendKind, CaptureError, CaptureProvider, CaptureRequest,
    CaptureTilePlan, CursorCapture, RawCapture, VirtualDesktop, MAX_CAPTURE_PIXELS,
};
use crate::platform_windows::win32::{
    display_for_region, monitor_handle_for_rect, probe_cursor, GdiCaptureProvider,
};
use crate::types::Screenshot;

/// How long WGC waits for a first frame from a freshly started session.
const WGC_FRAME_DEADLINE: Duration = Duration::from_millis(1500);
/// How long DXGI waits across `AcquireNextFrame` retries for one monitor.
const DXGI_FRAME_DEADLINE: Duration = Duration::from_millis(1500);
/// Per-call DXGI acquire timeout (well under the total deadline).
const DXGI_ACQUIRE_SLICE_MS: u32 = 250;

fn backend_failed(backend: CaptureBackendKind, detail: impl Into<String>) -> CaptureError {
    CaptureError::BackendFailed { backend, detail: detail.into() }
}

fn win_error(context: &str, error: windows::core::Error) -> String {
    format!("{context}: {error}")
}

// ── Cursor metadata ─────────────────────────────────────────────────────────

fn cursor_for_wgc(include_cursor: bool, capture_cursor_enabled: bool) -> CursorCapture {
    if !include_cursor {
        return CursorCapture::not_included();
    }
    let cursor = probe_cursor();
    CursorCapture {
        included: capture_cursor_enabled && cursor.visible,
        position_known: cursor.position.is_some(),
        x: cursor.position.map(|point| point.x),
        y: cursor.position.map(|point| point.y),
        visible: cursor.visible,
    }
}

fn cursor_for_dxgi(include_cursor: bool) -> CursorCapture {
    if !include_cursor {
        return CursorCapture::not_included();
    }
    // Desktop Duplication returns the desktop image without the composited
    // software cursor. Report position/visibility truthfully while leaving
    // `included` false; WGC and GDI are the cursor-compositing rungs.
    let cursor = probe_cursor();
    CursorCapture {
        included: false,
        position_known: cursor.position.is_some(),
        x: cursor.position.map(|point| point.x),
        y: cursor.position.map(|point| point.y),
        visible: cursor.visible,
    }
}

// ── D3D11 helpers ───────────────────────────────────────────────────────────

fn create_d3d_device(
    adapter: Option<&IDXGIAdapter>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut level = D3D_FEATURE_LEVEL::default();
    // SAFETY: all out pointers are valid for the call; an absent adapter
    // selects the default hardware adapter.
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
    }
    .map_err(|error| win_error("D3D11CreateDevice failed", error))?;
    let device = device.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())?;
    let context =
        context.ok_or_else(|| "D3D11CreateDevice returned no immediate context".to_string())?;
    Ok((device, context))
}

/// Copy one BGRA D3D11 texture into tightly packed opaque RGBA.
fn read_texture_rgba(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> Result<(u32, u32, Vec<u8>), String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: desc is a valid out pointer for this texture.
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Err("captured texture has zero dimensions".to_string());
    }
    if desc.Width as u64 * desc.Height as u64 > MAX_CAPTURE_PIXELS {
        return Err(format!(
            "captured texture {}x{} exceeds the {MAX_CAPTURE_PIXELS}-pixel cap",
            desc.Width, desc.Height
        ));
    }
    let mut staging_desc = desc;
    staging_desc.Usage = D3D11_USAGE_STAGING;
    staging_desc.BindFlags = 0;
    staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    staging_desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: staging_desc is a valid description and staging is an out ptr.
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|error| win_error("CreateTexture2D(staging) failed", error))?;
    let staging = staging.ok_or_else(|| "CreateTexture2D returned no texture".to_string())?;
    // SAFETY: both textures belong to this device and are live.
    unsafe { context.CopyResource(&staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging is a staging texture and mapped is a valid out ptr.
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|error| win_error("Map(staging) failed", error))?;
    let result = if mapped.pData.is_null() {
        Err("Map(staging) returned a null pointer".to_string())
    } else {
        let width = desc.Width as usize;
        let height = desc.Height as usize;
        let row_bytes = width * 4;
        let pitch = mapped.RowPitch as usize;
        if pitch < row_bytes {
            Err(format!("staging row pitch {pitch} is smaller than {row_bytes} bytes"))
        } else {
            let mut bgra = Vec::with_capacity(row_bytes * height);
            for row in 0..height {
                // SAFETY: each row lies within the mapped texture allocation
                // according to its reported RowPitch and height.
                let source = unsafe { (mapped.pData as *const u8).add(row * pitch) };
                let slice = unsafe { std::slice::from_raw_parts(source, row_bytes) };
                bgra.extend_from_slice(slice);
            }
            bgra_to_rgba(&bgra)
                .map(|mut rgba| {
                    // GPU surface alpha is not a screenshot opacity signal;
                    // frames are opaque like the GDI path.
                    for pixel in rgba.chunks_exact_mut(4) {
                        pixel[3] = 255;
                    }
                    (desc.Width, desc.Height, rgba)
                })
                .map_err(|error| error.detail())
        }
    };
    // SAFETY: paired with the successful Map above.
    unsafe { context.Unmap(&staging, 0) };
    result
}

fn texture_from_window_capture_frame(
    frame: &Direct3D11CaptureFrame,
) -> Result<ID3D11Texture2D, String> {
    let surface = frame
        .Surface()
        .map_err(|error| win_error("Direct3D11CaptureFrame::Surface failed", error))?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|error| {
        win_error("surface does not expose IDirect3DDxgiInterfaceAccess", error)
    })?;
    // SAFETY: the access interface is live; the requested IID is a D3D11
    // texture interface implemented by the frame surface.
    unsafe { access.GetInterface() }
        .map_err(|error| win_error("GetInterface<ID3D11Texture2D> failed", error))
}

// ── WGC ─────────────────────────────────────────────────────────────────────

struct RoInitGuard;

impl Drop for RoInitGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the successful RoInitialize in `init_winrt`.
        unsafe { RoUninitialize() };
    }
}

fn init_winrt() -> Result<RoInitGuard, String> {
    // SAFETY: the capture thread is fresh, so initializing it as MTA is
    // paired with RoUninitialize when the guard drops.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
        .map_err(|error| win_error("RoInitialize(MTA) failed", error))?;
    Ok(RoInitGuard)
}

struct WgcSessionGuard(GraphicsCaptureSession);
impl Drop for WgcSessionGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.Close() {
            tracing::debug!("[computer] closing WGC capture session failed: {error}");
        }
    }
}

struct WgcPoolGuard(Direct3D11CaptureFramePool);
impl Drop for WgcPoolGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.Close() {
            tracing::debug!("[computer] closing WGC frame pool failed: {error}");
        }
    }
}

struct WgcFrameGuard(Direct3D11CaptureFrame);
impl Drop for WgcFrameGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.Close() {
            tracing::debug!("[computer] closing WGC frame failed: {error}");
        }
    }
}

fn wgc_support_check() -> Result<bool, String> {
    static SUPPORT: OnceLock<Result<bool, String>> = OnceLock::new();
    SUPPORT
        .get_or_init(|| {
            let handle = thread::Builder::new()
                .name("wgc-support-probe".to_string())
                .spawn(|| -> Result<bool, String> {
                    let _ro = init_winrt()?;
                    GraphicsCaptureSession::IsSupported().map_err(|error| {
                        win_error("GraphicsCaptureSession::IsSupported failed", error)
                    })
                })
                .map_err(|error| format!("failed to spawn WGC probe thread: {error}"))?;
            handle
                .join()
                .map_err(|_| "WGC probe thread panicked".to_string())?
        })
        .clone()
}

fn monitor_handle(rect: crate::types::Rect) -> Result<HMONITOR, String> {
    monitor_handle_for_rect(rect)
        .map(|raw| HMONITOR(raw as *mut std::ffi::c_void))
        .ok_or_else(|| format!("no live HMONITOR matches display rect {rect:?}"))
}

fn wgc_monitor_frame(
    interop: &IGraphicsCaptureItemInterop,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    winrt_device: &IDirect3DDevice,
    tile: &CaptureTilePlan,
    include_cursor: bool,
) -> Result<(u32, u32, Vec<u8>, bool), String> {
    let hmonitor = monitor_handle(tile.display_rect)?;
    // SAFETY: interop is a live WinRT interop factory and hmonitor came from
    // EnumDisplayMonitors.
    let item: GraphicsCaptureItem =
        unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|error| {
            win_error("IGraphicsCaptureItemInterop::CreateForMonitor failed", error)
        })?;
    let size = item
        .Size()
        .map_err(|error| win_error("GraphicsCaptureItem::Size failed", error))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(format!("WGC item reported non-positive size {}x{}", size.Width, size.Height));
    }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        SizeInt32 {
            Width: size.Width,
            Height: size.Height,
        },
    )
    .map_err(|error| win_error("Direct3D11CaptureFramePool::CreateFreeThreaded failed", error))?;
    let pool_guard = WgcPoolGuard(pool.clone());
    let session = pool.CreateCaptureSession(&item).map_err(|error| {
        win_error("Direct3D11CaptureFramePool::CreateCaptureSession failed", error)
    })?;
    let session_guard = WgcSessionGuard(session.clone());
    let mut cursor_enabled = false;
    match session.SetIsCursorCaptureEnabled(include_cursor) {
        Ok(()) => {
            cursor_enabled = session.IsCursorCaptureEnabled().unwrap_or(include_cursor);
        }
        Err(error) => {
            tracing::debug!(
                "[computer] WGC cursor capture toggle unavailable ({}); cursor will not be composited",
                error
            );
        }
    }
    session
        .StartCapture()
        .map_err(|error| win_error("GraphicsCaptureSession::StartCapture failed", error))?;

    let deadline = Instant::now() + WGC_FRAME_DEADLINE;
    let frame = loop {
        match pool.TryGetNextFrame() {
            Ok(frame) => break frame,
            Err(error) if Instant::now() < deadline => {
                tracing::trace!("[computer] WGC frame not ready yet: {error}");
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!(
                    "WGC produced no frame within {} ms: {error}",
                    WGC_FRAME_DEADLINE.as_millis()
                ));
            }
        }
    };
    let frame_guard = WgcFrameGuard(frame.clone());
    let content = frame
        .ContentSize()
        .map_err(|error| win_error("Direct3D11CaptureFrame::ContentSize failed", error))?;
    if content.Width <= 0 || content.Height <= 0 {
        return Err(format!(
            "WGC frame reported non-positive content size {}x{}",
            content.Width, content.Height
        ));
    }
    let texture = texture_from_window_capture_frame(&frame)?;
    let (width, height, rgba) = read_texture_rgba(device, context, &texture)?;
    drop(frame_guard);
    drop(session_guard);
    drop(pool_guard);
    Ok((width, height, rgba, cursor_enabled))
}

fn wgc_capture_sync(
    request: &CaptureRequest,
    desktop: &VirtualDesktop,
) -> Result<RawCapture, CaptureError> {
    let backend = CaptureBackendKind::Wgc;
    let region = desktop.capture_rect(request.region);
    let plans = plan_capture_tiles(desktop, region)?;
    if !wgc_support_check().map_err(|detail| backend_failed(backend, detail))? {
        return Err(CaptureError::BackendUnavailable(
            "Windows.Graphics.Capture is not supported on this Windows build".to_string(),
        ));
    }
    let _ro = init_winrt().map_err(|detail| backend_failed(backend, detail))?;
    let (device, context) =
        create_d3d_device(None).map_err(|detail| backend_failed(backend, detail))?;
    let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice =
        device.cast().map_err(|error| {
            backend_failed(backend, win_error("ID3D11Device->IDXGIDevice failed", error))
        })?;
    // SAFETY: both interfaces belong to the live device above.
    let inspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|error| {
            backend_failed(backend, win_error("CreateDirect3D11DeviceFromDXGIDevice failed", error))
        })?;
    let winrt_device: IDirect3DDevice = inspectable.cast().map_err(|error| {
        backend_failed(backend, win_error("IInspectable->IDirect3DDevice failed", error))
    })?;
    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(
            |error| backend_failed(backend, win_error("WGC interop factory unavailable", error)),
        )?;

    let mut tiles: Vec<(CaptureTilePlan, u32, u32, Vec<u8>)> = Vec::with_capacity(plans.len());
    let mut cursor_enabled = false;
    for plan in plans {
        let (width, height, rgba, enabled) = wgc_monitor_frame(
            &interop,
            &device,
            &context,
            &winrt_device,
            &plan,
            request.include_cursor,
        )
        .map_err(|detail| backend_failed(backend, detail))?;
        cursor_enabled = cursor_enabled || enabled;
        tiles.push((plan, width, height, rgba));
    }
    let rgba = composite_capture_tiles(region, &tiles)?;
    let (display_id, display_scale) = display_for_region(desktop, region);
    Ok(RawCapture {
        width: region.width,
        height: region.height,
        rgba,
        backend,
        cursor: cursor_for_wgc(request.include_cursor, cursor_enabled),
        display_id,
        display_scale,
        captured_at_ms: now_unix_ms(),
    })
}

/// Windows.Graphics.Capture provider (composition-aware, preserves occlusion).
#[derive(Debug, Default)]
pub struct WgcCaptureProvider;

impl CaptureProvider for WgcCaptureProvider {
    fn kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::Wgc
    }

    fn probe(&self) -> BackendStatus {
        match wgc_support_check() {
            Ok(true) => BackendStatus::Available,
            Ok(false) => BackendStatus::Unavailable(
                "Windows.Graphics.Capture is not supported on this Windows build".to_string(),
            ),
            Err(reason) => BackendStatus::Unavailable(reason),
        }
    }

    fn capture(
        &self,
        request: &CaptureRequest,
        desktop: &VirtualDesktop,
    ) -> Result<RawCapture, CaptureError> {
        let request = request.clone();
        let desktop = desktop.clone();
        let handle = thread::Builder::new()
            .name("wgc-capture".to_string())
            .spawn(move || wgc_capture_sync(&request, &desktop))
            .map_err(|error| {
                backend_failed(
                    CaptureBackendKind::Wgc,
                    format!("failed to spawn WGC capture thread: {error}"),
                )
            })?;
        handle
            .join()
            .map_err(|_| backend_failed(CaptureBackendKind::Wgc, "WGC capture thread panicked"))?
    }
}

// ── DXGI Desktop Duplication ────────────────────────────────────────────────

/// One desktop-attached DXGI output and the adapter that owns it.
struct DxgiOutputEntry {
    monitor: isize,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
}

fn dxgi_enumerate_outputs() -> Result<Vec<DxgiOutputEntry>, String> {
    // SAFETY: no arguments; returns a live factory on success.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
        .map_err(|error| win_error("CreateDXGIFactory1 failed", error))?;
    let mut outputs = Vec::new();
    for adapter_index in 0.. {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(_) => break,
        };
        for output_index in 0.. {
            let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(_) => break,
            };
            // SAFETY: output is a live IDXGIOutput from this adapter.
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if desc.AttachedToDesktop == false {
                continue;
            }
            let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                continue;
            };
            outputs.push(DxgiOutputEntry {
                monitor: desc.Monitor.0 as isize,
                adapter: adapter.clone(),
                output: output1,
            });
        }
    }
    Ok(outputs)
}

/// D3D11 devices are tied to the adapter owning the output; cache one per
/// adapter so every `DuplicateOutput` is called with a compatible device.
struct DxgiDevices {
    cache: Vec<(isize, ID3D11Device, ID3D11DeviceContext)>,
}

impl DxgiDevices {
    fn new() -> Self {
        Self { cache: Vec::new() }
    }

    fn for_adapter(
        &mut self,
        adapter: &IDXGIAdapter1,
    ) -> Result<(&ID3D11Device, &ID3D11DeviceContext), String> {
        let key = adapter.as_raw() as isize;
        if let Some(position) = self.cache.iter().position(|(k, _, _)| *k == key) {
            let (_, device, context) = &self.cache[position];
            return Ok((device, context));
        }
        let base: &IDXGIAdapter = adapter;
        let (device, context) = create_d3d_device(Some(base))?;
        self.cache.push((key, device, context));
        let (_, device, context) = self.cache.last().expect("just pushed");
        Ok((device, context))
    }
}

fn dxgi_capture_sync(
    request: &CaptureRequest,
    desktop: &VirtualDesktop,
) -> Result<RawCapture, CaptureError> {
    let backend = CaptureBackendKind::Dxgi;
    let region = desktop.capture_rect(request.region);
    let plans = plan_capture_tiles(desktop, region)?;
    let available = dxgi_enumerate_outputs().map_err(|detail| backend_failed(backend, detail))?;
    if available.is_empty() {
        return Err(CaptureError::BackendUnavailable(
            "no desktop-attached DXGI outputs are available".to_string(),
        ));
    }
    let mut devices = DxgiDevices::new();
    let mut tiles: Vec<(CaptureTilePlan, u32, u32, Vec<u8>)> = Vec::with_capacity(plans.len());
    for plan in plans {
        let handle = monitor_handle_for_rect(plan.display_rect).ok_or_else(|| {
            backend_failed(
                backend,
                format!("no live HMONITOR matches display rect {:?}", plan.display_rect),
            )
        })?;
        let Some(entry) = available.iter().find(|entry| entry.monitor == handle) else {
            return Err(backend_failed(
                backend,
                format!(
                    "no DXGI output matches monitor 0x{handle:x} for display {}",
                    plan.display_id
                ),
            ));
        };
        let (device, context) = devices
            .for_adapter(&entry.adapter)
            .map_err(|detail| backend_failed(backend, detail))?;
        // SAFETY: device was created on the adapter that owns this output.
        let duplication: IDXGIOutputDuplication = unsafe { entry.output.DuplicateOutput(device) }
            .map_err(|error| {
            backend_failed(
                backend,
                win_error(
                    &format!("IDXGIOutput1::DuplicateOutput failed for {}", plan.display_id),
                    error,
                ),
            )
        })?;
        // SAFETY: duplication is live.
        let duplication_desc = unsafe { duplication.GetDesc() };
        let rotation_degrees = match duplication_desc.Rotation {
            DXGI_MODE_ROTATION_IDENTITY => 0u16,
            DXGI_MODE_ROTATION_ROTATE90 => 90,
            DXGI_MODE_ROTATION_ROTATE180 => 180,
            DXGI_MODE_ROTATION_ROTATE270 => 270,
            other => {
                return Err(backend_failed(
                    backend,
                    format!("DXGI output {} has unknown rotation {other:?}", plan.display_id),
                ))
            }
        };
        let frame_result = acquire_dxgi_frame(&duplication, device, context);
        // Always release the acquired frame before returning, including on
        // copy/map failures.
        let release = unsafe { duplication.ReleaseFrame() };
        let (width, height, rgba) =
            frame_result.map_err(|detail| backend_failed(backend, detail))?;
        release.map_err(|error| {
            backend_failed(backend, win_error("IDXGIOutputDuplication::ReleaseFrame failed", error))
        })?;
        let (width, height, rgba) =
            super::capture::rotate_rgba_clockwise(width, height, &rgba, rotation_degrees)
                .map_err(|detail| backend_failed(backend, detail))?;
        tiles.push((plan, width, height, rgba));
    }
    let rgba = composite_capture_tiles(region, &tiles)?;
    let (display_id, display_scale) = display_for_region(desktop, region);
    Ok(RawCapture {
        width: region.width,
        height: region.height,
        rgba,
        backend,
        cursor: cursor_for_dxgi(request.include_cursor),
        display_id,
        display_scale,
        captured_at_ms: now_unix_ms(),
    })
}

fn acquire_dxgi_frame(
    duplication: &IDXGIOutputDuplication,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
) -> Result<(u32, u32, Vec<u8>), String> {
    let deadline = Instant::now() + DXGI_FRAME_DEADLINE;
    let resource: Option<IDXGIResource> = loop {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut acquired: Option<IDXGIResource> = None;
        // SAFETY: info and acquired are valid out pointers for the live
        // duplication interface.
        match unsafe {
            duplication.AcquireNextFrame(DXGI_ACQUIRE_SLICE_MS, &mut info, &mut acquired)
        } {
            Ok(()) => break acquired,
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "DXGI produced no frame within {} ms",
                        DXGI_FRAME_DEADLINE.as_millis()
                    ));
                }
            }
            Err(error)
                if error.code() == DXGI_ERROR_ACCESS_LOST
                    || error.code() == DXGI_ERROR_SESSION_DISCONNECTED =>
            {
                return Err(win_error("AcquireNextFrame lost desktop access", error));
            }
            Err(error) => return Err(win_error("AcquireNextFrame failed", error)),
        }
    };
    let Some(resource) = resource else {
        // The desktop image is in system memory; map it instead of copying
        // through a GPU texture.
        // SAFETY: duplication is live and the frame has been acquired.
        let mapped = unsafe { duplication.MapDesktopSurface() }
            .map_err(|error| win_error("MapDesktopSurface failed", error))?;
        let copy = {
            // SAFETY: duplication is live.
            let desc = unsafe { duplication.GetDesc() };
            map_desktop_surface(&mapped, desc.ModeDesc.Width, desc.ModeDesc.Height)
        };
        // SAFETY: paired with the successful MapDesktopSurface above.
        let unmap = unsafe { duplication.UnMapDesktopSurface() };
        let frame = copy?;
        unmap.map_err(|error| win_error("UnMapDesktopSurface failed", error))?;
        return Ok(frame);
    };
    let texture: ID3D11Texture2D = resource
        .cast()
        .map_err(|error| win_error("IDXGIResource->ID3D11Texture2D failed", error))?;
    read_texture_rgba(device, context, &texture)
}

fn try_acquire_dxgi_frame(
    duplication: &IDXGIOutputDuplication,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    timeout_ms: u32,
) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut acquired: Option<IDXGIResource> = None;
    // SAFETY: info and acquired are valid out pointers for the live
    // duplication interface.
    match unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut acquired) } {
        Ok(()) => {}
        Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
        Err(error)
            if error.code() == DXGI_ERROR_ACCESS_LOST
                || error.code() == DXGI_ERROR_SESSION_DISCONNECTED =>
        {
            return Err(win_error("AcquireNextFrame lost desktop access", error));
        }
        Err(error) => return Err(win_error("AcquireNextFrame failed", error)),
    }
    let frame_result = (|| -> Result<(u32, u32, Vec<u8>), String> {
        let Some(resource) = acquired else {
            // SAFETY: duplication is live and the frame has been acquired.
            let mapped = unsafe { duplication.MapDesktopSurface() }
                .map_err(|error| win_error("MapDesktopSurface failed", error))?;
            let copy = {
                // SAFETY: duplication is live.
                let desc = unsafe { duplication.GetDesc() };
                map_desktop_surface(&mapped, desc.ModeDesc.Width, desc.ModeDesc.Height)
            };
            // SAFETY: paired with the successful MapDesktopSurface above.
            let unmap = unsafe { duplication.UnMapDesktopSurface() };
            let frame = copy?;
            unmap.map_err(|error| win_error("UnMapDesktopSurface failed", error))?;
            return Ok(frame);
        };
        resource
            .cast::<ID3D11Texture2D>()
            .map_err(|error| win_error("IDXGIResource->ID3D11Texture2D failed", error))
            .and_then(|texture| read_texture_rgba(device, context, &texture))
    })();
    // SAFETY: duplication is live and the frame was acquired above.
    let release = unsafe { duplication.ReleaseFrame() };
    release.map_err(|error| win_error("IDXGIOutputDuplication::ReleaseFrame failed", error))?;
    frame_result.map(Some)
}

struct DxgiStreamTile {
    plan: CaptureTilePlan,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    rotation_degrees: u16,
    last: Option<(u32, u32, Vec<u8>)>,
}

fn dxgi_stream_setup(
    desktop: VirtualDesktop,
) -> Result<(crate::types::Rect, Vec<DxgiStreamTile>), String> {
    let region = desktop.capture_rect(None);
    let plans = plan_capture_tiles(&desktop, region).map_err(|error| error.detail())?;
    let available = dxgi_enumerate_outputs()?;
    if available.is_empty() {
        return Err("no desktop-attached DXGI outputs are available".to_string());
    }
    let mut devices = DxgiDevices::new();
    let mut tiles = Vec::with_capacity(plans.len());
    for plan in plans {
        let handle = monitor_handle_for_rect(plan.display_rect).ok_or_else(|| {
            format!("no live HMONITOR matches display rect {:?}", plan.display_rect)
        })?;
        let entry = available
            .iter()
            .find(|entry| entry.monitor == handle)
            .ok_or_else(|| format!("no DXGI output matches monitor 0x{handle:x}"))?;
        let (device, context) = devices.for_adapter(&entry.adapter)?;
        // SAFETY: device was created on the adapter that owns this output.
        let duplication: IDXGIOutputDuplication =
            unsafe { entry.output.DuplicateOutput(device) }
                .map_err(|error| win_error("IDXGIOutput1::DuplicateOutput failed", error))?;
        // SAFETY: duplication is live.
        let desc = unsafe { duplication.GetDesc() };
        let rotation_degrees = match desc.Rotation {
            DXGI_MODE_ROTATION_IDENTITY => 0u16,
            DXGI_MODE_ROTATION_ROTATE90 => 90,
            DXGI_MODE_ROTATION_ROTATE180 => 180,
            DXGI_MODE_ROTATION_ROTATE270 => 270,
            other => return Err(format!("unknown DXGI rotation {other:?}")),
        };
        let initial = try_acquire_dxgi_frame(&duplication, device, context, 500)?;
        let last = initial
            .map(|(width, height, rgba)| {
                super::capture::rotate_rgba_clockwise(width, height, &rgba, rotation_degrees)
                    .map(|(w, h, rotated)| (w, h, rotated))
            })
            .transpose()?;
        tiles.push(DxgiStreamTile {
            plan,
            device: device.clone(),
            context: context.clone(),
            duplication,
            rotation_degrees,
            last,
        });
    }
    Ok((region, tiles))
}

fn dxgi_stream_run(
    region: crate::types::Rect,
    tiles: &mut [DxgiStreamTile],
    tx: &tokio::sync::mpsc::Sender<Screenshot>,
) -> Result<(), String> {
    let interval = Duration::from_millis(120);
    let mut last_emit = Instant::now() - interval;
    let mut changed = true;
    loop {
        if tx.is_closed() {
            break;
        }
        for tile in tiles.iter_mut() {
            match try_acquire_dxgi_frame(&tile.duplication, &tile.device, &tile.context, 0)? {
                Some((width, height, rgba)) => {
                    let (width, height, rgba) = super::capture::rotate_rgba_clockwise(
                        width,
                        height,
                        &rgba,
                        tile.rotation_degrees,
                    )?;
                    tile.last = Some((width, height, rgba));
                    changed = true;
                }
                None => {}
            }
        }
        let now = Instant::now();
        if changed || now.duration_since(last_emit) >= interval {
            let frame_tiles: Vec<(CaptureTilePlan, u32, u32, Vec<u8>)> = tiles
                .iter()
                .filter_map(|tile| {
                    tile.last
                        .as_ref()
                        .map(|(w, h, rgba)| (tile.plan.clone(), *w, *h, rgba.clone()))
                })
                .collect();
            if !frame_tiles.is_empty() {
                let rgba = composite_capture_tiles(region, &frame_tiles)
                    .map_err(|error| error.detail())?;
                let png = encode_png_rgba(region.width, region.height, &rgba)
                    .map_err(|error| error.detail())?;
                use base64::Engine as _;
                let shot = Screenshot::new(
                    base64::engine::general_purpose::STANDARD.encode(png),
                    region.width,
                    region.height,
                );
                if let Err(error) = tx.try_send(shot) {
                    if !matches!(error, tokio::sync::mpsc::error::TrySendError::Closed(_)) {
                        tracing::trace!("[computer] DXGI frame stream dropped a frame");
                    }
                }
            }
            last_emit = now;
            changed = false;
        }
        thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}

/// Start a continuous DXGI Desktop Duplication frame stream for the full
/// virtual desktop. The receiver yields a new PNG frame when the desktop
/// changes and at least every ~120 ms while idle.
pub fn start_dxgi_frame_stream(
    desktop: VirtualDesktop,
) -> Result<tokio::sync::mpsc::Receiver<Screenshot>, String> {
    let (tx, rx) = tokio::sync::mpsc::channel(2);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let handle = thread::Builder::new()
        .name("dxgi-frame-stream".to_string())
        .spawn(move || match dxgi_stream_setup(desktop) {
            Ok((region, mut tiles)) => {
                if let Err(error) = ready_tx.send(Ok(())) {
                    tracing::debug!("[computer] DXGI frame stream init receiver closed: {error}");
                    return;
                }
                if let Err(error) = dxgi_stream_run(region, &mut tiles, &tx) {
                    tracing::debug!("[computer] DXGI frame stream stopped: {error}");
                }
            }
            Err(error) => {
                tracing::debug!("[computer] DXGI frame stream setup failed: {error}");
                if let Err(send_error) = ready_tx.send(Err(error)) {
                    tracing::debug!(
                        "[computer] DXGI frame stream error receiver closed: {send_error}"
                    );
                }
            }
        })
        .map_err(|error| format!("failed to spawn DXGI frame stream thread: {error}"))?;
    match ready_rx.recv() {
        Ok(Ok(())) => {
            drop(handle);
            Ok(rx)
        }
        Ok(Err(error)) => {
            if let Err(join_error) = handle.join() {
                tracing::debug!(
                    "[computer] DXGI frame stream setup thread panicked: {join_error:?}"
                );
            }
            Err(error)
        }
        Err(error) => {
            tracing::debug!("[computer] DXGI frame stream exited before setup: {error}");
            Err("DXGI frame stream thread exited before initialization".to_string())
        }
    }
}

fn map_desktop_surface(
    mapped: &windows::Win32::Graphics::Dxgi::DXGI_MAPPED_RECT,
    width: u32,
    height: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    if mapped.pBits.is_null() || mapped.Pitch <= 0 {
        return Err("MapDesktopSurface returned an invalid mapping".to_string());
    }
    if width == 0 || height == 0 {
        return Err("MapDesktopSurface reported zero dimensions".to_string());
    }
    if width as u64 * height as u64 > MAX_CAPTURE_PIXELS {
        return Err(format!(
            "DXGI surface {width}x{height} exceeds the {MAX_CAPTURE_PIXELS}-pixel cap"
        ));
    }
    let pitch = mapped.Pitch as usize;
    let row_bytes = width as usize * 4;
    if pitch < row_bytes {
        return Err(format!("DXGI mapped pitch {pitch} is smaller than {row_bytes} bytes"));
    }
    let mut bgra = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        // SAFETY: row lies inside the mapped desktop surface per its reported
        // pitch and mode dimensions.
        let source = unsafe { mapped.pBits.add(row * pitch) };
        let slice = unsafe { std::slice::from_raw_parts(source, row_bytes) };
        bgra.extend_from_slice(slice);
    }
    bgra_to_rgba(&bgra)
        .map(|mut rgba| {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            (width, height, rgba)
        })
        .map_err(|error| error.detail())
}

/// DXGI Desktop Duplication provider (preserves occlusion and real pixels).
#[derive(Debug, Default)]
pub struct DxgiCaptureProvider;

impl CaptureProvider for DxgiCaptureProvider {
    fn kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::Dxgi
    }

    fn probe(&self) -> BackendStatus {
        match dxgi_enumerate_outputs() {
            Ok(outputs) if !outputs.is_empty() => BackendStatus::Available,
            Ok(_) => BackendStatus::Unavailable(
                "no desktop-attached DXGI outputs are available".to_string(),
            ),
            Err(reason) => BackendStatus::Unavailable(reason),
        }
    }

    fn capture(
        &self,
        request: &CaptureRequest,
        desktop: &VirtualDesktop,
    ) -> Result<RawCapture, CaptureError> {
        let request = request.clone();
        let desktop = desktop.clone();
        let handle = thread::Builder::new()
            .name("dxgi-capture".to_string())
            .spawn(move || dxgi_capture_sync(&request, &desktop))
            .map_err(|error| {
                backend_failed(
                    CaptureBackendKind::Dxgi,
                    format!("failed to spawn DXGI capture thread: {error}"),
                )
            })?;
        handle
            .join()
            .map_err(|_| backend_failed(CaptureBackendKind::Dxgi, "DXGI capture thread panicked"))?
    }
}

/// Native capture ladder: WGC → DXGI → GDI.
pub fn default_capture_providers() -> Vec<Arc<dyn CaptureProvider>> {
    vec![
        Arc::new(WgcCaptureProvider),
        Arc::new(DxgiCaptureProvider),
        Arc::new(GdiCaptureProvider),
    ]
}

/// Describe the provider ladder (backend + probe status) for diagnostics.
pub fn provider_diagnostics() -> Vec<(CaptureBackendKind, BackendStatus)> {
    default_capture_providers()
        .into_iter()
        .map(|provider| (provider.kind(), provider.probe()))
        .collect()
}
