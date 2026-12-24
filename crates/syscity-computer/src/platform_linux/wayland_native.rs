//! Native Wayland backends for wlroots-compatible compositors.
//!
//! Two wlroots protocols are implemented directly over the Wayland wire
//! protocol (through `wayland-client`):
//!
//! - `zwlr_screencopy_manager_v1` captures a compositor output into a
//!   `wl_shm` buffer, so screenshots do not require the external `grim`
//!   binary when the protocol is advertised.
//! - `zwlr_virtual_pointer_manager_v1` injects pointer motion, buttons and
//!   scroll events without `/dev/uinput` or `ydotool`.
//!
//! Generic Wayland (GNOME/KDE portals, XWayland-only) advertises neither
//! protocol; callers keep the explicit capability refusal and CLI fallback.

use base64::Engine as _;
use std::fs::{remove_file, File, OpenOptions};
use std::os::fd::{AsFd, AsRawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wayland_client::protocol::wl_buffer;
use wayland_client::protocol::wl_output;
use wayland_client::protocol::wl_pointer::{Axis, ButtonState};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_shm_pool;
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

const SCREENCOPY_MANAGER: &str = "zwlr_screencopy_manager_v1";
const VIRTUAL_POINTER_MANAGER: &str = "zwlr_virtual_pointer_manager_v1";

#[derive(Debug, Default)]
struct OutputInfo {
    name: Option<String>,
    scale: i32,
    width: i32,
    height: i32,
    done: bool,
}

#[derive(Debug, Clone, Copy)]
struct ShmBuffer {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Debug, Default)]
struct FrameState {
    buffer: Option<ShmBuffer>,
    ready: bool,
    failed: bool,
}

struct CaptureState {
    shm: Option<wl_shm::WlShm>,
    manager: Option<ZwlrScreencopyManagerV1>,
    outputs: Vec<(wl_output::WlOutput, Arc<Mutex<OutputInfo>>)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for CaptureState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_shm" if state.shm.is_none() => {
                    let shm = registry.bind::<wl_shm::WlShm, _, _>(name, 1.min(version), qh, ());
                    state.shm = Some(shm);
                }
                SCREENCOPY_MANAGER if state.manager.is_none() => {
                    let manager = registry.bind::<ZwlrScreencopyManagerV1, _, _>(
                        name,
                        3.min(version),
                        qh,
                        (),
                    );
                    state.manager = Some(manager);
                }
                "wl_output" => {
                    let info = Arc::new(Mutex::new(OutputInfo { scale: 1, ..Default::default() }));
                    let output = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        4.min(version),
                        qh,
                        info.clone(),
                    );
                    state.outputs.push((output, info));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, Arc<Mutex<OutputInfo>>> for CaptureState {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &Arc<Mutex<OutputInfo>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut info = data.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            wl_output::Event::Name { name } => info.name = Some(name),
            wl_output::Event::Scale { factor } => info.scale = factor.max(1),
            wl_output::Event::Mode { width, height, .. } => {
                info.width = width;
                info.height = height;
            }
            wl_output::Event::Done => info.done = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, Arc<Mutex<FrameState>>> for CaptureState {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        data: &Arc<Mutex<FrameState>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut frame = data.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer { format, width, height, stride } => {
                let raw = match format {
                    WEnum::Value(wl_shm::Format::Xrgb8888) => 1,
                    WEnum::Value(wl_shm::Format::Argb8888) => 0,
                    WEnum::Unknown(value) => value,
                    _ => return,
                };
                if raw == 0 || raw == 1 {
                    frame.buffer = Some(ShmBuffer {
                        format: raw,
                        width,
                        height,
                        stride,
                    });
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => frame.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => frame.failed = true,
            _ => {}
        }
    }
}

delegate_noop!(CaptureState: ignore wl_shm::WlShm);
delegate_noop!(CaptureState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(CaptureState: ignore wl_buffer::WlBuffer);
delegate_noop!(CaptureState: ignore ZwlrScreencopyManagerV1);

fn tmp_shm_file(size: usize) -> Result<(File, String), String> {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = format!("{dir}/syscity-shm-{}-{nanos}", std::process::id());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("failed to create Wayland shm file: {e}"))?;
    file.set_len(size as u64)
        .map_err(|e| format!("failed to size Wayland shm file: {e}"))?;
    Ok((file, path))
}

fn xrgb_to_rgba(bytes: &[u8], width: u32, height: u32, stride: u32, format: u32) -> Vec<u8> {
    let mut out = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height as usize {
        let src_row = y * stride as usize;
        let dst_row = y * width as usize * 4;
        for x in 0..width as usize {
            let src = src_row + x * 4;
            let dst = dst_row + x * 4;
            if src + 3 < bytes.len() {
                out[dst] = bytes[src + 2];
                out[dst + 1] = bytes[src + 1];
                out[dst + 2] = bytes[src];
                out[dst + 3] = if format == 0 { bytes[src + 3] } else { 255 };
            }
        }
    }
    out
}

/// Capture one compositor output through `zwlr_screencopy_manager_v1`.
///
/// Returns tightly packed RGBA pixels. Fails with a descriptive error when
/// the compositor does not advertise the protocol or the capture fails.
pub fn capture_output_rgba() -> Result<(u32, u32, Vec<u8>), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let display = conn.display();
    display.get_registry(&qh, ());
    let frame = Arc::new(Mutex::new(FrameState::default()));
    let mut state = CaptureState {
        shm: None,
        manager: None,
        outputs: Vec::new(),
    };
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland registry roundtrip failed: {e}"))?;
    // Flush the binds queued while dispatching the registry events and
    // collect the initial wl_output events (name/scale/mode/done).
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland registry bind roundtrip failed: {e}"))?;
    let Some(manager) = state.manager.clone() else {
        return Err("compositor does not advertise zwlr_screencopy_manager_v1".to_string());
    };
    let Some(shm) = state.shm.clone() else {
        return Err("compositor does not advertise wl_shm".to_string());
    };
    let Some((output, _)) = state
        .outputs
        .iter()
        .find(|(_, info)| info.lock().map(|i| i.done).unwrap_or(true))
        .or_else(|| state.outputs.first())
    else {
        return Err("no wl_output advertised by the compositor".to_string());
    };
    let output = output.clone();
    let capture_frame = manager.capture_output(0, &output, &qh, frame.clone());
    queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland screencopy buffer roundtrip failed: {e}"))?;
    let buffer = {
        let frame = frame.lock().unwrap_or_else(|e| e.into_inner());
        if frame.failed {
            return Err("compositor reported screencopy failure".to_string());
        }
        frame
            .buffer
            .ok_or_else(|| "compositor sent no wl_shm buffer format".to_string())?
    };
    let size = buffer.stride as usize * buffer.height as usize;
    if size == 0 || buffer.width == 0 || buffer.height == 0 {
        return Err("compositor announced an empty screencopy buffer".to_string());
    }
    let (file, path) = tmp_shm_file(size)?;
    let pool = shm.create_pool(file.as_fd(), size as i32, &qh, ());
    let wl_format = if buffer.format == 0 {
        wl_shm::Format::Argb8888
    } else {
        wl_shm::Format::Xrgb8888
    };
    let wl_buffer = pool.create_buffer(
        0,
        buffer.width as i32,
        buffer.height as i32,
        buffer.stride as i32,
        wl_format,
        &qh,
        (),
    );
    capture_frame.copy(&wl_buffer);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut ready = false;
    loop {
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland screencopy roundtrip failed: {e}"))?;
        let frame = frame.lock().unwrap_or_else(|e| e.into_inner());
        if frame.failed {
            if let Err(error) = remove_file(&path) {
                tracing::debug!("[computer] failed to remove Wayland shm file: {error}");
            }
            return Err("compositor reported screencopy failure".to_string());
        }
        if frame.ready {
            ready = true;
            break;
        }
        drop(frame);
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if !ready {
        if let Err(error) = remove_file(&path) {
            tracing::debug!("[computer] failed to remove Wayland shm file: {error}");
        }
        return Err("compositor did not finish screencopy".to_string());
    }
    // SAFETY: mmap maps the open shm file of `size` bytes; the mapping is
    // read and unmapped before the file is dropped.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        if let Err(error) = remove_file(&path) {
            tracing::debug!("[computer] failed to remove Wayland shm file: {error}");
        }
        return Err("failed to mmap Wayland shm buffer".to_string());
    }
    // SAFETY: mapped is valid for `size` bytes from the successful mmap.
    let bytes = unsafe { std::slice::from_raw_parts(mapped as *const u8, size) }.to_vec();
    // SAFETY: paired with the successful mmap above.
    unsafe {
        libc::munmap(mapped, size);
    }
    if let Err(error) = remove_file(&path) {
        tracing::debug!("[computer] failed to remove Wayland shm file: {error}");
    }
    capture_frame.destroy();
    wl_buffer.destroy();
    pool.destroy();
    manager.destroy();
    let rgba = xrgb_to_rgba(&bytes, buffer.width, buffer.height, buffer.stride, buffer.format);
    Ok((buffer.width, buffer.height, rgba))
}

struct RegistryNames {
    names: Vec<String>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryNames {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            state.names.push(interface);
        }
    }
}

/// Enumerate the global interface names advertised by the compositor over
/// the native Wayland connection, without spawning `wayland-info`.
pub fn advertised_protocols() -> Option<Vec<String>> {
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = RegistryNames { names: Vec::new() };
    queue.roundtrip(&mut state).ok()?;
    Some(state.names)
}

// ── Virtual pointer ────────────────────────────────────────────────────────

struct PointerState {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<ZwlrVirtualPointerManagerV1>,
    outputs: Vec<(wl_output::WlOutput, Arc<Mutex<OutputInfo>>)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for PointerState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                VIRTUAL_POINTER_MANAGER if state.manager.is_none() => {
                    state.manager = Some(registry.bind::<ZwlrVirtualPointerManagerV1, _, _>(
                        name,
                        1.min(version),
                        qh,
                        (),
                    ));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, 1.min(version), qh, ()));
                }
                "wl_output" => {
                    let info = Arc::new(Mutex::new(OutputInfo { scale: 1, ..Default::default() }));
                    let output = registry.bind::<wl_output::WlOutput, _, _>(
                        name,
                        4.min(version),
                        qh,
                        info.clone(),
                    );
                    state.outputs.push((output, info));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, Arc<Mutex<OutputInfo>>> for PointerState {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &Arc<Mutex<OutputInfo>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut info = data.lock().unwrap_or_else(|e| e.into_inner());
        match event {
            wl_output::Event::Scale { factor } => info.scale = factor.max(1),
            wl_output::Event::Mode { width, height, .. } => {
                info.width = width;
                info.height = height;
            }
            wl_output::Event::Done => info.done = true,
            _ => {}
        }
    }
}

delegate_noop!(PointerState: ignore wl_seat::WlSeat);
delegate_noop!(PointerState: ignore ZwlrVirtualPointerManagerV1);
delegate_noop!(PointerState: ignore ZwlrVirtualPointerV1);

/// A virtual pointer connection backed by `zwlr_virtual_pointer_manager_v1`.
pub struct VirtualPointer {
    conn: Connection,
    pointer: ZwlrVirtualPointerV1,
    extent_x: u32,
    extent_y: u32,
}

impl VirtualPointer {
    /// Connect and create a virtual pointer. The absolute coordinate extents
    /// come from the compositor's first `wl_output` (physical mode divided by
    /// its scale), because Wayland exposes no global logical coordinate space.
    pub fn connect() -> Result<Self, String> {
        let conn =
            Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = PointerState {
            seat: None,
            manager: None,
            outputs: Vec::new(),
        };
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland registry roundtrip failed: {e}"))?;
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland registry bind roundtrip failed: {e}"))?;
        let Some(manager) = state.manager.take() else {
            return Err("compositor does not advertise zwlr_virtual_pointer_manager_v1".to_string());
        };
        let (extent_x, extent_y) = state
            .outputs
            .iter()
            .find_map(|(_, info)| {
                let info = info.lock().unwrap_or_else(|e| e.into_inner());
                (info.width > 0 && info.height > 0).then(|| {
                    let scale = info.scale.max(1);
                    ((info.width / scale).max(1) as u32, (info.height / scale).max(1) as u32)
                })
            })
            .ok_or_else(|| "no wl_output dimensions advertised by the compositor".to_string())?;
        let seat = state.seat.take();
        let pointer = manager.create_virtual_pointer(seat.as_ref(), &qh, ());
        conn.flush()
            .map_err(|e| format!("Wayland flush failed: {e}"))?;
        // Flush creation and let clients process the resulting
        // wl_seat.capabilities pointer event and bind wl_pointer. Without this
        // settle window the first absolute motion/button can be delivered
        // before any client has a wl_pointer object and is silently dropped.
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland virtual pointer create roundtrip failed: {e}"))?;
        std::thread::sleep(Duration::from_millis(50));
        Ok(Self {
            conn,
            pointer,
            extent_x,
            extent_y,
        })
    }

    fn now_ms() -> u32 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u32)
            .unwrap_or(0)
    }

    pub fn motion_absolute(&self, x: i32, y: i32) -> Result<(), String> {
        let x = x.clamp(0, self.extent_x as i32 - 1) as u32;
        let y = y.clamp(0, self.extent_y as i32 - 1) as u32;
        self.pointer
            .motion_absolute(Self::now_ms(), x, y, self.extent_x, self.extent_y);
        self.pointer.frame();
        self.conn
            .flush()
            .map_err(|e| format!("Wayland flush failed: {e}"))
    }

    pub fn button(&self, button: u32, pressed: bool) -> Result<(), String> {
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.pointer.button(Self::now_ms(), button, state);
        self.pointer.frame();
        self.conn
            .flush()
            .map_err(|e| format!("Wayland flush failed: {e}"))
    }

    pub fn click(&self, x: i32, y: i32, button: u32) -> Result<(), String> {
        self.motion_absolute(x, y)?;
        self.button(button, true)?;
        self.button(button, false)
    }

    pub fn scroll(&self, x: i32, y: i32, axis: Axis, value: f64) -> Result<(), String> {
        self.motion_absolute(x, y)?;
        self.pointer.axis(Self::now_ms(), axis, value);
        self.pointer.frame();
        self.conn
            .flush()
            .map_err(|e| format!("Wayland flush failed: {e}"))
    }

    pub fn drag(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: u32,
    ) -> Result<(), String> {
        self.drag_with_options(from_x, from_y, to_x, to_y, button, None, None)
    }

    /// Drag with optional duration and intermediate steps; the button is
    /// released on every path after a successful press.
    #[allow(clippy::too_many_arguments)]
    pub fn drag_with_options(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: u32,
        duration_ms: Option<u64>,
        steps: Option<u32>,
    ) -> Result<(), String> {
        self.motion_absolute(from_x, from_y)?;
        self.button(button, true)?;
        let steps = steps.unwrap_or(8).clamp(1, crate::types::MAX_DRAG_STEPS);
        let delay = duration_ms
            .map(|ms| {
                Duration::from_millis(ms.min(crate::types::MAX_DRAG_DURATION_MS) / u64::from(steps))
            })
            .unwrap_or_default();
        let mut motion = Ok(());
        for step in 1..=steps {
            let x = from_x + (to_x - from_x) * step as i32 / steps as i32;
            let y = from_y + (to_y - from_y) * step as i32 / steps as i32;
            if let Err(error) = self.motion_absolute(x, y) {
                motion = Err(error);
                break;
            }
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        let release = self.button(button, false);
        motion.and(release)
    }
}

/// Encode tightly packed RGBA pixels as a base64 PNG.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<String, String> {
    let expected = width as usize * height as usize * 4;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA buffer length {} does not match {}x{}",
            rgba.len(),
            width,
            height
        ));
    }
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for pixel in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&pixel[..3]);
    }
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header: {e}"))?;
        writer
            .write_image_data(&rgb)
            .map_err(|e| format!("png encode: {e}"))?;
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(&png_bytes))
}

/// Crop a tightly packed RGBA image to `region`, refusing out-of-bounds
/// regions instead of padding them.
pub fn crop_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    region: crate::Rect,
) -> Result<(u32, u32, Vec<u8>), String> {
    if region.width == 0 || region.height == 0 {
        return Err("screenshot region has zero size".to_string());
    }
    if region.x < 0 || region.y < 0 {
        return Err("screenshot region origin is negative".to_string());
    }
    let x = region.x as u32;
    let y = region.y as u32;
    if x.checked_add(region.width).is_none_or(|end| end > width)
        || y.checked_add(region.height).is_none_or(|end| end > height)
    {
        return Err(format!(
            "screenshot region {}x{} at ({},{}) exceeds output {}x{}",
            region.width, region.height, region.x, region.y, width, height
        ));
    }
    let mut out = Vec::with_capacity(region.width as usize * region.height as usize * 4);
    for row in y..y + region.height {
        let start = (row as usize * width as usize + x as usize) * 4;
        let end = start + region.width as usize * 4;
        out.extend_from_slice(&rgba[start..end]);
    }
    Ok((region.width, region.height, out))
}

#[cfg(test)]
mod tests {
    use super::xrgb_to_rgba;

    #[test]
    fn xrgb_pixels_become_opaque_rgba() {
        // One 2x1 row of XRGB8888: B G R X.
        let src = [0x01, 0x02, 0x03, 0x00, 0x0a, 0x0b, 0x0c, 0xff];
        let rgba = xrgb_to_rgba(&src, 2, 1, 8, 1);
        assert_eq!(rgba, vec![0x03, 0x02, 0x01, 0xff, 0x0c, 0x0b, 0x0a, 0xff]);
    }
}
