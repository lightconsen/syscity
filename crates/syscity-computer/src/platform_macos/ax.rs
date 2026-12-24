//! Native macOS Accessibility (`AXUIElement`) wrapper, tree walk and actions.
//!
//! The legacy adapter drives System Events through `osascript`, spawning a
//! script for every tree read and every element action. This module talks to
//! the Accessibility API directly inside a bounded worker thread, converts
//! the tree to the crate's canonical [`UiElement`], and performs `AXPress`,
//! value and focus actions on the same elements.
//!
//! # Safety and lifecycle
//!
//! `AXUIElementRef` is a Core Foundation object that is not known to be
//! `Send`/`Sync`. No raw pointer crosses an `.await` or a thread boundary by
//! itself: a blocking worker owns a [`NativeAxSource`], walks the tree, and
//! returns plain Rust [`UiElement`] values. The source releases every retained
//! object in its `Drop`. Each call is bounded twice: by
//! `AXUIElementSetMessagingTimeout` on the application element and by an
//! outer detach-thread deadline, so a hung application cannot hold a tokio
//! worker or the runtime teardown.
//!
//! FFI is isolated here (and keeps the crate's `#![allow(unsafe_code)]`
//! convention for macOS bindings). It mirrors stable ABI declarations from
//! `AXUIElement.h`, `AXValue.h` and `CFString.h`.

#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CString};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::{AxAction, Point, Rect, Tri, UiElement};
use crate::ComputerError;

// ── FFI declarations ────────────────────────────────────────────────────

type CFTypeRef = *const c_void;
type AXUIElementRef = *const c_void;

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const AX_VALUE_CG_POINT: u32 = 1;
const AX_VALUE_CG_SIZE: u32 = 2;
const AX_ERROR_ACTION_UNSUPPORTED: i32 = -25206;
const AX_ERROR_COULD_NOT_COMPLETE: i32 = -25204;
const AX_ERROR_TIMEOUT: i32 = -25215;
const AX_ERROR_API_DISABLED: i32 = -25211;
const AX_ERROR_INVALID_ELEMENT: i32 = -25202;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFTypeRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementCopyActionNames(element: AXUIElementRef, names: *mut CFTypeRef) -> i32;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFTypeRef) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFTypeRef,
        settable: *mut u8,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFTypeRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout: f32) -> i32;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
    ) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: CFTypeRef);
    fn CFRetain(value: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(value: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> CFTypeRef;
    fn CFStringGetLength(string: CFTypeRef) -> isize;
    fn CFStringGetCString(
        string: CFTypeRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: i32, value: *mut c_void) -> u8;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> u8;
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

fn check_ax_status(status: i32) -> Result<(), AxError> {
    match status {
        0 => Ok(()),
        AX_ERROR_API_DISABLED => Err(AxError::PermissionDenied),
        AX_ERROR_TIMEOUT | AX_ERROR_COULD_NOT_COMPLETE => Err(AxError::Timeout),
        AX_ERROR_INVALID_ELEMENT => Err(AxError::InvalidElement),
        -25205 | -25212 => Err(AxError::AttributeUnavailable),
        -25208 => Err(AxError::Unsupported),
        other => Err(AxError::Api(other)),
    }
}

/// Make a `CFString` from a Rust string. The caller owns the returned object.
unsafe fn make_cfstring(text: &str) -> Result<CFTypeRef, AxError> {
    let c = CString::new(text).map_err(|_| AxError::Api(-25201))?;
    let cf = CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), CF_STRING_ENCODING_UTF8);
    if cf.is_null() {
        Err(AxError::Unsupported)
    } else {
        Ok(cf)
    }
}

/// Convert an owned `CFString` to Rust text. The value is not released here.
unsafe fn cf_string_to_rust(value: CFTypeRef) -> Option<String> {
    if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
        return None;
    }
    let length = CFStringGetLength(value);
    if length < 0 {
        return None;
    }
    if length == 0 {
        return Some(String::new());
    }
    let capacity = (length as usize).saturating_mul(4).saturating_add(1);
    let mut buffer = vec![0u8; capacity];
    let wrote = CFStringGetCString(
        value,
        buffer.as_mut_ptr() as *mut c_char,
        capacity as isize,
        CF_STRING_ENCODING_UTF8,
    );
    if wrote == 0 {
        return None;
    }
    let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
    buffer.truncate(end);
    String::from_utf8(buffer).ok()
}

/// Copy one attribute. The returned object is owned (+1 retain).
///
/// Missing / unsupported attributes are `Ok(None)`. An accessibility refusal
/// or timeout is an `Err`, so a caller cannot mistake "the app did not answer"
/// for "the element has no such attribute".
unsafe fn copy_attr_raw(element: AXUIElementRef, name: &str) -> Result<Option<CFTypeRef>, AxError> {
    let attr = make_cfstring(name)?;
    let mut value: CFTypeRef = std::ptr::null();
    let status = AXUIElementCopyAttributeValue(element, attr, &mut value);
    CFRelease(attr);
    match status {
        0 => {
            if value.is_null() {
                Ok(None)
            } else {
                Ok(Some(value))
            }
        }
        -25205 | -25212 => Ok(None),
        AX_ERROR_API_DISABLED => Err(AxError::PermissionDenied),
        AX_ERROR_TIMEOUT | AX_ERROR_COULD_NOT_COMPLETE => Err(AxError::Timeout),
        AX_ERROR_INVALID_ELEMENT => Err(AxError::InvalidElement),
        -25208 => Err(AxError::Unsupported),
        other => Err(AxError::Api(other)),
    }
}

unsafe fn string_attr(element: AXUIElementRef, name: &str) -> Result<Option<String>, AxError> {
    let Some(value) = copy_attr_raw(element, name)? else {
        return Ok(None);
    };
    let result = cf_string_to_rust(value);
    CFRelease(value);
    Ok(result.filter(|s| !s.is_empty()))
}

unsafe fn bool_attr(element: AXUIElementRef, name: &str) -> Result<Option<bool>, AxError> {
    let Some(value) = copy_attr_raw(element, name)? else {
        return Ok(None);
    };
    let result = if CFGetTypeID(value) == CFBooleanGetTypeID() {
        Some(CFBooleanGetValue(value) != 0)
    } else {
        None
    };
    CFRelease(value);
    Ok(result)
}

unsafe fn number_attr(element: AXUIElementRef, name: &str) -> Result<Option<i64>, AxError> {
    let Some(value) = copy_attr_raw(element, name)? else {
        return Ok(None);
    };
    let mut number = 0i64;
    let result = if CFGetTypeID(value) == CFNumberGetTypeID() {
        // kCFNumberSInt64Type == 4.
        let ok = CFNumberGetValue(value, 4, &mut number as *mut i64 as *mut c_void);
        ok != 0
    } else {
        false
    };
    CFRelease(value);
    Ok(result.then_some(number))
}

unsafe fn point_attr(element: AXUIElementRef, name: &str) -> Option<Point> {
    let value = copy_attr_raw(element, name).ok().flatten()?;
    let mut point = CGPoint::default();
    let result = if CFGetTypeID(value) == AXValueGetTypeID() {
        AXValueGetValue(value, AX_VALUE_CG_POINT, &mut point as *mut CGPoint as *mut c_void) != 0
    } else {
        false
    };
    CFRelease(value);
    result.then(|| Point::new(point.x.round() as i32, point.y.round() as i32))
}

unsafe fn size_attr(element: AXUIElementRef, name: &str) -> Option<(u32, u32)> {
    let value = copy_attr_raw(element, name).ok().flatten()?;
    let mut size = CGSize::default();
    let result = if CFGetTypeID(value) == AXValueGetTypeID() {
        AXValueGetValue(value, AX_VALUE_CG_SIZE, &mut size as *mut CGSize as *mut c_void) != 0
    } else {
        false
    };
    CFRelease(value);
    result.then(|| {
        (
            size.width.max(0.0).round().min(u32::MAX as f64) as u32,
            size.height.max(0.0).round().min(u32::MAX as f64) as u32,
        )
    })
}

unsafe fn bounds_attr(element: AXUIElementRef) -> Option<Rect> {
    let point = point_attr(element, "AXPosition")?;
    let (width, height) = size_attr(element, "AXSize")?;
    Some(Rect::new(point.x, point.y, width, height))
}

unsafe fn actions_attr(element: AXUIElementRef) -> Result<Option<Vec<String>>, AxError> {
    let mut names: CFTypeRef = std::ptr::null();
    let status = AXUIElementCopyActionNames(element, &mut names);
    match status {
        0 => {
            if names.is_null() {
                return Ok(None);
            }
            if CFGetTypeID(names) != CFArrayGetTypeID() {
                CFRelease(names);
                return Ok(None);
            }
            let count = CFArrayGetCount(names);
            let mut out = Vec::with_capacity(count.max(0) as usize);
            for index in 0..count {
                let item = CFArrayGetValueAtIndex(names, index);
                if let Some(name) = cf_string_to_rust(item) {
                    if !name.is_empty() {
                        out.push(name);
                    }
                }
            }
            CFRelease(names);
            Ok(Some(out))
        }
        -25205 | -25206 | -25208 | -25212 => Ok(None),
        AX_ERROR_API_DISABLED => Err(AxError::PermissionDenied),
        AX_ERROR_TIMEOUT | AX_ERROR_COULD_NOT_COMPLETE => Err(AxError::Timeout),
        AX_ERROR_INVALID_ELEMENT => Err(AxError::InvalidElement),
        other => Err(AxError::Api(other)),
    }
}

/// The process name for a pid, via sysinfo (no shelling out).
fn process_name_for_pid(pid: i32) -> Option<String> {
    let system = sysinfo::System::new_with_specifics(sysinfo::RefreshKind::everything()).ok()?;
    system
        .process(sysinfo::Pid::from_u32(pid.max(0) as u32))
        .map(|p| p.name().to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
}

fn find_pid_by_name_live(name: &str) -> Option<i32> {
    let system = sysinfo::System::new_with_specifics(sysinfo::RefreshKind::everything()).ok()?;
    let lowered = name.trim().to_ascii_lowercase();
    let mut best: Option<(u32, i32)> = None;
    for (pid, proc_info) in system.processes() {
        let proc_name = proc_info.name().to_string_lossy();
        let proc_lower = proc_name.to_ascii_lowercase();
        if proc_lower == lowered || proc_lower == format!("{lowered}.app") {
            let raw = pid.as_u32();
            if best.is_none_or(|(best_pid, _)| raw < best_pid) {
                best = Some((raw, raw as i32));
            }
        }
    }
    best.map(|(_, pid)| pid)
}

// ── Errors ──────────────────────────────────────────────────────────────

/// A native Accessibility failure with enough structure to map to a
/// [`ComputerError`] without string matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxError {
    /// `kAXErrorAPIDisabled` — Accessibility is not granted.
    PermissionDenied,
    /// The application did not answer within the messaging timeout.
    Timeout,
    /// The element is gone (invalid or replaced).
    InvalidElement,
    /// A fresh lookup of a snapshot element found a different node.
    StaleElement,
    /// The API / action is not available on this system.
    Unsupported,
    /// The element does not publish the requested attribute.
    AttributeUnavailable,
    /// The named application is not running.
    ApplicationNotFound(String),
    /// Any other `AXError` code.
    Api(i32),
}

impl AxError {
    /// Whether a *top-level* failure means "use the legacy path".
    ///
    /// Only a missing API capability / old OS does. Permission denials,
    /// timeouts and invalid elements are real answers and are never hidden by
    /// silently running `osascript` instead.
    pub fn falls_back_to_legacy(&self) -> bool {
        matches!(self, Self::Unsupported | Self::Api(-25208))
    }

    /// Map to the driver's structured error vocabulary.
    pub fn into_computer_error(self) -> ComputerError {
        match self {
            Self::PermissionDenied => ComputerError::PermissionMissing {
                kind: crate::MacosPermissionKind::Accessibility,
            },
            Self::Timeout => ComputerError::Timeout,
            Self::InvalidElement | Self::StaleElement => ComputerError::StaleElement(
                "the accessibility element is no longer valid".to_string(),
            ),
            Self::Unsupported => ComputerError::UnsupportedPlatform(
                "native macOS Accessibility API is unavailable".to_string(),
            ),
            Self::AttributeUnavailable => ComputerError::ElementNotFound(
                "the element does not publish the requested accessibility attribute".to_string(),
            ),
            Self::ApplicationNotFound(name) => {
                ComputerError::ProcessNotFound(format!("application {name:?} is not running"))
            }
            Self::Api(code) => {
                ComputerError::ToolFailed(format!("accessibility API failed with AXError {code}"))
            }
        }
    }
}

impl std::fmt::Display for AxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PermissionDenied => write!(f, "accessibility permission denied"),
            Self::Timeout => write!(f, "accessibility request timed out"),
            Self::InvalidElement => write!(f, "accessibility element is invalid"),
            Self::StaleElement => write!(f, "accessibility element changed since the snapshot"),
            Self::Unsupported => write!(f, "accessibility API is unavailable"),
            Self::AttributeUnavailable => write!(f, "accessibility attribute is unavailable"),
            Self::ApplicationNotFound(name) => write!(f, "application {name} is not running"),
            Self::Api(code) => write!(f, "accessibility API error {code}"),
        }
    }
}

impl std::error::Error for AxError {}

// ── Abstract source (real + fake in tests) ──────────────────────────────

/// One element's children and the count the system reported.
#[derive(Debug, Clone, Default)]
pub struct AxChildren {
    pub elements: Vec<u64>,
    /// The full child count, when known; may exceed `elements.len()`.
    pub count: Option<u32>,
}

impl AxChildren {
    pub fn empty() -> Self {
        Self::default()
    }
}

/// The operations the tree walk / action layer needs from an AX source.
///
/// The real implementation is [`NativeAxSource`]; tests implement this with
/// an in-memory tree, so traversal, budgets, cycle protection, action mapping
/// and error propagation are testable without TCC.
pub trait AxSource {
    fn focused_application(&mut self) -> Result<u64, AxError>;
    fn application(&mut self, pid: i32) -> Result<u64, AxError>;
    fn find_pid_by_name(&mut self, name: &str) -> Option<i32>;
    fn pid(&mut self, element: u64) -> Result<i32, AxError>;
    fn name_of_pid(&mut self, pid: i32) -> Option<String>;
    fn role(&mut self, element: u64) -> Result<Option<String>, AxError>;
    fn label(&mut self, element: u64) -> Result<Option<String>, AxError>;
    fn value(&mut self, element: u64) -> Result<Option<String>, AxError>;
    fn bounds(&mut self, element: u64) -> Result<Option<Rect>, AxError>;
    fn enabled(&mut self, element: u64) -> Result<Option<bool>, AxError>;
    fn focused(&mut self, element: u64) -> Result<Option<bool>, AxError>;
    fn identifier(&mut self, element: u64) -> Result<Option<String>, AxError>;
    fn actions(&mut self, element: u64) -> Result<Option<Vec<String>>, AxError>;
    fn windows(&mut self, app: u64) -> Result<AxChildren, AxError>;
    fn children(&mut self, element: u64) -> Result<AxChildren, AxError> {
        let _ = element;
        Ok(AxChildren::empty())
    }
    fn focused_window(&mut self, app: u64) -> Result<Option<u64>, AxError> {
        let _ = app;
        Ok(None)
    }
    fn window_number(&mut self, element: u64) -> Result<Option<u64>, AxError> {
        let _ = element;
        Ok(None)
    }
    fn perform_action(&mut self, element: u64, action: &str) -> Result<(), AxError>;
    fn is_settable(&mut self, element: u64, attribute: &str) -> Result<bool, AxError>;
    fn set_value(&mut self, element: u64, value: &str) -> Result<(), AxError>;
    fn set_focused(&mut self, element: u64) -> Result<(), AxError>;
    fn set_bool_attribute(
        &mut self,
        element: u64,
        attribute: &str,
        value: bool,
    ) -> Result<(), AxError> {
        let _ = (element, attribute, value);
        Err(AxError::Unsupported)
    }
}

const MAX_CHILDREN_COLLECTED: usize = 2048;
const MAX_WINDOWS_COLLECTED: usize = 256;

/// Real AX source holding every retained element until the blocking call
/// returns.
struct NativeAxSource {
    elements: Vec<CFTypeRef>,
    pid_names: HashMap<i32, Option<String>>,
}

impl NativeAxSource {
    fn new() -> Self {
        Self {
            elements: Vec::new(),
            pid_names: HashMap::new(),
        }
    }

    fn store(&mut self, ptr: CFTypeRef) -> u64 {
        self.elements.push(ptr);
        (self.elements.len() - 1) as u64
    }

    fn ptr(&self, element: u64) -> Result<AXUIElementRef, AxError> {
        self.elements
            .get(element as usize)
            .copied()
            .ok_or(AxError::InvalidElement)
    }

    fn app_ptr(&mut self, pid: i32) -> Result<AXUIElementRef, AxError> {
        // SAFETY: AXUIElementCreateApplication returns a +1 owned element or
        // null; the timeout call only configures that live object.
        unsafe {
            let element = AXUIElementCreateApplication(pid);
            if element.is_null() {
                return Err(AxError::InvalidElement);
            }
            let _ = AXUIElementSetMessagingTimeout(element, 2.0);
            Ok(element)
        }
    }

    fn collect_array(
        &mut self,
        array: CFTypeRef,
        max_collect: usize,
    ) -> Result<AxChildren, AxError> {
        // SAFETY: array is a live CFArray owned by the caller; CFRetain gives
        // each stored AX element its own +1 reference so it survives the
        // array's release.
        unsafe {
            if array.is_null() || CFGetTypeID(array) != CFArrayGetTypeID() {
                return Ok(AxChildren::empty());
            }
            let count = CFArrayGetCount(array).max(0) as usize;
            let mut elements = Vec::new();
            for index in 0..count.min(max_collect) {
                let item = CFArrayGetValueAtIndex(array, index as isize);
                if item.is_null() || CFGetTypeID(item) != AXUIElementGetTypeID() {
                    continue;
                }
                let retained = CFRetain(item);
                elements.push(self.store(retained));
            }
            Ok(AxChildren {
                elements,
                count: Some(count.min(u32::MAX as usize) as u32),
            })
        }
    }

    fn children_from_attr(
        &mut self,
        element: u64,
        name: &str,
        max_collect: usize,
    ) -> Result<AxChildren, AxError> {
        let ptr = self.ptr(element)?;
        let attr = unsafe { copy_attr_raw(ptr, name)? };
        let Some(array) = attr else {
            return Ok(AxChildren::empty());
        };
        let children = self.collect_array(array, max_collect);
        unsafe { CFRelease(array) };
        children
    }

    /// Walk `AXParent` to the owning application and return its display name.
    fn app_name_for_element(&mut self, element: u64) -> Result<Option<String>, AxError> {
        let mut current = element;
        for _ in 0..16 {
            let role = self.role(current).ok().flatten();
            if role.as_deref() == Some("AXApplication") {
                let label = self.label(current).ok().flatten();
                return Ok(
                    label.or_else(|| self.pid(current).ok().and_then(|pid| self.name_of_pid(pid)))
                );
            }
            let ptr = self.ptr(current)?;
            // SAFETY: ptr is live; AXParent returns an owned element that is
            // retained by the source until drop.
            let Some(parent) = (unsafe { copy_attr_raw(ptr, "AXParent")? }) else {
                return Ok(None);
            };
            // SAFETY: type-id check before storing as an AX element.
            unsafe {
                if CFGetTypeID(parent) != AXUIElementGetTypeID() {
                    CFRelease(parent);
                    return Ok(None);
                }
            }
            current = self.store(parent);
        }
        Ok(None)
    }

    fn windows_for(&mut self, app: u64) -> Result<AxChildren, AxError> {
        let direct = self.children_from_attr(app, "AXWindows", MAX_WINDOWS_COLLECTED)?;
        if !direct.elements.is_empty() || direct.count.unwrap_or(0) > 0 {
            return Ok(direct);
        }
        // Some processes publish AXChildren but not AXWindows. Filter the
        // children to windows so root paths stay windows either way.
        let all = self.children_from_attr(app, "AXChildren", MAX_CHILDREN_COLLECTED)?;
        let mut elements = Vec::new();
        for child in all.elements {
            let ptr = self.ptr(child)?;
            let role = unsafe { string_attr(ptr, "AXRole")? };
            if role.as_deref() == Some("AXWindow") {
                elements.push(child);
            }
        }
        Ok(AxChildren {
            elements,
            count: Some(all.count.unwrap_or(0)),
        })
    }
}

impl Drop for NativeAxSource {
    fn drop(&mut self) {
        // SAFETY: every pointer was obtained with a +1 retain and is released
        // exactly once; no pointer is used after this Drop.
        unsafe {
            for ptr in self.elements.drain(..) {
                CFRelease(ptr);
            }
        }
    }
}

impl AxSource for NativeAxSource {
    fn focused_application(&mut self) -> Result<u64, AxError> {
        // SAFETY: system-wide element and focused-application copy; both
        // pointers are checked and released/owned correctly.
        unsafe {
            let system = AXUIElementCreateSystemWide();
            if system.is_null() {
                return Err(AxError::Unsupported);
            }
            let _ = AXUIElementSetMessagingTimeout(system, 2.0);
            let mut focused: CFTypeRef = std::ptr::null();
            let attr = make_cfstring("AXFocusedApplication")?;
            let status = AXUIElementCopyAttributeValue(system, attr, &mut focused);
            CFRelease(attr);
            CFRelease(system);
            if status != 0 {
                return match status {
                    AX_ERROR_API_DISABLED => Err(AxError::PermissionDenied),
                    AX_ERROR_TIMEOUT | AX_ERROR_COULD_NOT_COMPLETE => Err(AxError::Timeout),
                    AX_ERROR_INVALID_ELEMENT => Err(AxError::InvalidElement),
                    -25208 => Err(AxError::Unsupported),
                    other => Err(AxError::Api(other)),
                };
            }
            if focused.is_null() || CFGetTypeID(focused) != AXUIElementGetTypeID() {
                if !focused.is_null() {
                    CFRelease(focused);
                }
                return Err(AxError::Api(-25204));
            }
            let _ = AXUIElementSetMessagingTimeout(focused, 2.0);
            Ok(self.store(focused))
        }
    }

    fn application(&mut self, pid: i32) -> Result<u64, AxError> {
        let element = self.app_ptr(pid)?;
        Ok(self.store(element))
    }

    fn find_pid_by_name(&mut self, name: &str) -> Option<i32> {
        find_pid_by_name_live(name)
    }

    fn pid(&mut self, element: u64) -> Result<i32, AxError> {
        let ptr = self.ptr(element)?;
        let mut pid = 0i32;
        // SAFETY: element is live and pid is a valid out-pointer.
        let status = unsafe { AXUIElementGetPid(ptr, &mut pid) };
        check_ax_status(status)?;
        Ok(pid)
    }

    fn name_of_pid(&mut self, pid: i32) -> Option<String> {
        self.pid_names
            .entry(pid)
            .or_insert_with(|| process_name_for_pid(pid))
            .clone()
    }

    fn role(&mut self, element: u64) -> Result<Option<String>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { string_attr(ptr, "AXRole") }
    }

    fn label(&mut self, element: u64) -> Result<Option<String>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe {
            if let Some(title) = string_attr(ptr, "AXTitle")? {
                return Ok(Some(title));
            }
            if let Some(description) = string_attr(ptr, "AXDescription")? {
                return Ok(Some(description));
            }
            let role = string_attr(ptr, "AXRole")?;
            if matches!(role.as_deref(), Some("AXStaticText") | Some("AXTextField")) {
                return string_attr(ptr, "AXValue");
            }
            Ok(None)
        }
    }

    fn value(&mut self, element: u64) -> Result<Option<String>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { string_attr(ptr, "AXValue") }
    }

    fn bounds(&mut self, element: u64) -> Result<Option<Rect>, AxError> {
        let ptr = self.ptr(element)?;
        Ok(unsafe { bounds_attr(ptr) })
    }

    fn enabled(&mut self, element: u64) -> Result<Option<bool>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { bool_attr(ptr, "AXEnabled") }
    }

    fn focused(&mut self, element: u64) -> Result<Option<bool>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { bool_attr(ptr, "AXFocused") }
    }

    fn identifier(&mut self, element: u64) -> Result<Option<String>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { string_attr(ptr, "AXIdentifier") }
    }

    fn actions(&mut self, element: u64) -> Result<Option<Vec<String>>, AxError> {
        let ptr = self.ptr(element)?;
        unsafe { actions_attr(ptr) }
    }

    fn windows(&mut self, app: u64) -> Result<AxChildren, AxError> {
        self.windows_for(app)
    }

    fn children(&mut self, element: u64) -> Result<AxChildren, AxError> {
        let ptr = self.ptr(element)?;
        let attr = unsafe { copy_attr_raw(ptr, "AXChildren")? };
        let Some(array) = attr else {
            return Ok(AxChildren::empty());
        };
        let children = self.collect_array(array, MAX_CHILDREN_COLLECTED);
        unsafe { CFRelease(array) };
        children
    }

    fn focused_window(&mut self, app: u64) -> Result<Option<u64>, AxError> {
        let ptr = self.ptr(app)?;
        let Some(value) = (unsafe { copy_attr_raw(ptr, "AXFocusedWindow")? }) else {
            return Ok(None);
        };
        // SAFETY: value is an owned AX element; it is stored (and released on
        // Drop) when it is an element, otherwise released here.
        unsafe {
            if CFGetTypeID(value) == AXUIElementGetTypeID() {
                Ok(Some(self.store(value)))
            } else {
                CFRelease(value);
                Ok(None)
            }
        }
    }

    fn window_number(&mut self, element: u64) -> Result<Option<u64>, AxError> {
        let ptr = self.ptr(element)?;
        let value = unsafe { number_attr(ptr, "AXWindowNumber")? };
        Ok(value.filter(|n| *n > 0).map(|n| n as u64))
    }

    fn perform_action(&mut self, element: u64, action: &str) -> Result<(), AxError> {
        let ptr = self.ptr(element)?;
        // SAFETY: ptr is live; action is an owned CFString released after the
        // call.
        unsafe {
            let name = make_cfstring(action)?;
            let status = AXUIElementPerformAction(ptr, name);
            CFRelease(name);
            check_ax_status(status)
        }
    }

    fn is_settable(&mut self, element: u64, attribute: &str) -> Result<bool, AxError> {
        let ptr = self.ptr(element)?;
        // SAFETY: ptr and attribute are live; out-param is owned.
        unsafe {
            let attr = make_cfstring(attribute)?;
            let mut settable = 0u8;
            let status = AXUIElementIsAttributeSettable(ptr, attr, &mut settable);
            CFRelease(attr);
            check_ax_status(status)?;
            Ok(settable != 0)
        }
    }

    fn set_value(&mut self, element: u64, value: &str) -> Result<(), AxError> {
        let ptr = self.ptr(element)?;
        // SAFETY: ptr, attribute and value are live CF objects; both created
        // strings are released after the call.
        unsafe {
            let attr = make_cfstring("AXValue")?;
            let cf_value = make_cfstring(value)?;
            let status = AXUIElementSetAttributeValue(ptr, attr, cf_value);
            CFRelease(attr);
            CFRelease(cf_value);
            check_ax_status(status)
        }
    }

    fn set_focused(&mut self, element: u64) -> Result<(), AxError> {
        let ptr = self.ptr(element)?;
        // SAFETY: kCFBooleanTrue is a constant CF object; it is not released.
        unsafe {
            let attr = make_cfstring("AXFocused")?;
            let status = AXUIElementSetAttributeValue(ptr, attr, kCFBooleanTrue);
            CFRelease(attr);
            check_ax_status(status)
        }
    }

    fn set_bool_attribute(
        &mut self,
        element: u64,
        attribute: &str,
        value: bool,
    ) -> Result<(), AxError> {
        let ptr = self.ptr(element)?;
        // SAFETY: ptr, attribute and the constant CFBoolean are live; attr is
        // released after the call and the boolean is not owned.
        unsafe {
            let attr = make_cfstring(attribute)?;
            let cf_value = if value {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            let status = AXUIElementSetAttributeValue(ptr, attr, cf_value);
            CFRelease(attr);
            check_ax_status(status)
        }
    }
}

// ── Tree walk ───────────────────────────────────────────────────────────

/// Limits for one native tree read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeLimits {
    /// Deepest level that is expanded (roots are level 1).
    pub max_depth: u32,
    /// Maximum number of elements materialized.
    pub max_nodes: usize,
    /// Maximum approximate characters of role/label/value read.
    pub max_chars: usize,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            // Matches the legacy accessibility tool's default depth while the
            // node and character budgets bound wide trees.
            max_depth: 3,
            max_nodes: 1200,
            max_chars: 200_000,
        }
    }
}

/// The application a read or action resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAxApp {
    pub element: u64,
    pub pid: Option<i32>,
    pub name: Option<String>,
}

/// Resolve the target application element.
fn resolve_app(
    source: &mut dyn AxSource,
    app_name: Option<&str>,
    app_pid: Option<i32>,
) -> Result<ResolvedAxApp, AxError> {
    if let Some(pid) = app_pid {
        let element = source.application(pid)?;
        let name = source.label(element)?.or_else(|| source.name_of_pid(pid));
        return Ok(ResolvedAxApp { element, pid: Some(pid), name });
    }

    let focused = source.focused_application();

    if let Some(name) = app_name {
        if let Ok(focused_element) = focused {
            let focused_pid = source.pid(focused_element).ok();
            let focused_name = source
                .label(focused_element)
                .ok()
                .flatten()
                .or_else(|| focused_pid.and_then(|pid| source.name_of_pid(pid)));
            let matches = focused_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(name));
            if matches {
                return Ok(ResolvedAxApp {
                    element: focused_element,
                    pid: focused_pid,
                    name: focused_name,
                });
            }
        }
        let pid = source
            .find_pid_by_name(name)
            .ok_or_else(|| AxError::ApplicationNotFound(name.to_string()))?;
        let element = source.application(pid)?;
        return Ok(ResolvedAxApp {
            element,
            pid: Some(pid),
            name: Some(name.to_string()),
        });
    }

    let element = focused?;
    let pid = source.pid(element).ok();
    let name = source
        .label(element)
        .ok()
        .flatten()
        .or_else(|| pid.and_then(|p| source.name_of_pid(p)));
    Ok(ResolvedAxApp { element, pid, name })
}

struct WalkState<'a> {
    source: &'a mut dyn AxSource,
    limits: TreeLimits,
    visited: HashSet<u64>,
    nodes: usize,
    chars: usize,
    exhausted: bool,
}

impl WalkState<'_> {
    fn walk_node(&mut self, id: u64, depth: u32) -> Result<Option<UiElement>, AxError> {
        if self.exhausted || self.nodes >= self.limits.max_nodes {
            self.exhausted = true;
            return Ok(None);
        }
        if !self.visited.insert(id) {
            return Ok(None);
        }
        self.nodes += 1;

        let Some(role) = self.source.role(id)? else {
            return Ok(None);
        };
        let label = self.source.label(id)?;
        let value = self.source.value(id)?;
        let bounds = self.source.bounds(id)?;
        let enabled = self.source.enabled(id)?;
        let focused = self.source.focused(id)?;
        let actions = self.source.actions(id)?;
        let identifier = self.source.identifier(id)?;

        self.chars = self
            .chars
            .saturating_add(role.len())
            .saturating_add(label.as_deref().map(str::len).unwrap_or(0))
            .saturating_add(value.as_deref().map(str::len).unwrap_or(0));

        let mut node = UiElement {
            id: identifier.unwrap_or_default(),
            role,
            label,
            value,
            bounds,
            enabled: Tri::from(enabled),
            focused: Tri::from(focused),
            actions,
            children: Vec::new(),
            children_count: None,
            truncated: false,
            protected: false,
        };

        let depth_cut = depth > self.limits.max_depth;
        let char_cut = self.chars > self.limits.max_chars;
        if depth_cut || char_cut {
            let kids = self.source.children(id)?;
            node.children_count = kids
                .count
                .or_else(|| Some(kids.elements.len().min(u32::MAX as usize) as u32));
            node.truncated = true;
            if char_cut {
                self.exhausted = true;
            }
            return Ok(Some(node));
        }

        let kids = self.source.children(id)?;
        let declared = kids.count;
        let available = kids.elements.len();
        let mut cut = declared.is_some_and(|count| count as usize > available);

        for child_id in kids.elements {
            if self.exhausted {
                cut = true;
                break;
            }
            if self.visited.contains(&child_id) {
                // A cycle or repeated child: do not revisit, and say the
                // subtree was cut rather than claiming it was complete.
                cut = true;
                continue;
            }
            match self.walk_node(child_id, depth + 1)? {
                Some(child) => {
                    if child.truncated {
                        cut = true;
                    }
                    node.children.push(child);
                }
                None => {
                    cut = true;
                    if self.exhausted {
                        break;
                    }
                }
            }
        }

        if cut || self.exhausted || self.chars > self.limits.max_chars {
            node.truncated = true;
        }
        node.children_count = declared;
        Ok(Some(node))
    }
}

/// Result of a native tree read, including metadata for observation binding.
#[derive(Debug, Clone)]
pub struct AxTreeRead {
    pub elements: Vec<UiElement>,
    pub app_name: Option<String>,
    pub app_pid: Option<i32>,
    pub window_number: Option<u64>,
    pub focused_window_number: Option<u64>,
}

/// Walk the application's windows and return canonical elements.
pub fn read_tree_from_source(
    source: &mut dyn AxSource,
    app_name: Option<&str>,
    limits: TreeLimits,
) -> Result<AxTreeRead, AxError> {
    let app = resolve_app(source, app_name, None)?;
    let windows = source.windows(app.element)?;
    let declared_windows = windows.count;
    let mut state = WalkState {
        source,
        limits,
        visited: HashSet::new(),
        nodes: 0,
        chars: 0,
        exhausted: false,
    };

    let mut elements = Vec::new();
    let mut skipped = false;
    for window in windows.elements {
        if state.exhausted {
            skipped = true;
            break;
        }
        match state.walk_node(window, 1)? {
            Some(node) => elements.push(node),
            None => skipped = true,
        }
    }
    if skipped || declared_windows.is_some_and(|c| c as usize > elements.len()) {
        if let Some(last) = elements.last_mut() {
            last.truncated = true;
        }
    }

    let focused_window = source.focused_window(app.element).ok().flatten();
    let mut window_number = None;
    if let Some(win) = focused_window {
        if let Ok(Some(number)) = source.window_number(win) {
            window_number = Some(number);
        }
    }
    if window_number.is_none() {
        // Fall back to the first window root's number when the application
        // does not publish AXFocusedWindow.
        if let Some(first) = source
            .windows(app.element)
            .ok()
            .and_then(|w| w.elements.first().copied())
        {
            window_number = source.window_number(first).ok().flatten();
        }
    }

    // Focused window's number is also used when an explicit app had no
    // focused-window attribute: try the first walk's root number next time.
    let focused_window_number = window_number;

    Ok(AxTreeRead {
        elements,
        app_name: app_name.map(String::from).or_else(|| app.name.clone()),
        app_pid: app.pid,
        window_number,
        focused_window_number,
    })
}

/// Result of validating a fresh native lookup against a snapshot's look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathTarget {
    pub element: u64,
    pub app_pid: Option<i32>,
    pub app_name: Option<String>,
    pub window_number: Option<u64>,
    pub path: Vec<usize>,
}

fn resolve_path(
    source: &mut dyn AxSource,
    app: u64,
    path: &[usize],
) -> Result<(u64, Option<u64>), AxError> {
    let (&root_index, rest) = path.split_first().ok_or(AxError::StaleElement)?;
    let windows = source.windows(app)?;
    let root = *windows
        .elements
        .get(root_index)
        .ok_or(AxError::StaleElement)?;
    let root_number = source.window_number(root).ok().flatten();
    let mut current = root;
    for &index in rest {
        let children = source.children(current)?;
        current = *children.elements.get(index).ok_or(AxError::StaleElement)?;
    }
    Ok((current, root_number))
}

/// A snapshot element's identifying facts, validated before a native action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeLook {
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub window_number: Option<u64>,
    pub role: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub bounds: Option<Rect>,
}

impl NativeLook {
    pub fn matches_source(&self, source: &mut dyn AxSource, element: u64) -> Result<bool, AxError> {
        let role = source.role(element)?.unwrap_or_default();
        if !role.eq_ignore_ascii_case(&self.role) {
            return Ok(false);
        }
        if source.label(element)? != self.label {
            return Ok(false);
        }
        if let Some(expected_bounds) = self.bounds {
            if source.bounds(element)? != Some(expected_bounds) {
                return Ok(false);
            }
        }
        if let Some(expected_pid) = self.pid {
            if source.pid(element)? != expected_pid {
                return Ok(false);
            }
        }
        if let Some(expected_window) = self.window_number {
            // Window number is only published by some elements; compare when
            // the platform answers rather than refusing on silence.
            if let Some(actual) = source.window_number(element)? {
                if actual != expected_window {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Resolve a snapshot path and validate its native look.
///
/// Never searches by similarity: the path is the exact snapshot address, and
/// if the fresh tree no longer has that node with the same role, label,
/// bounds and pid it is [`AxError::StaleElement`].
pub fn resolve_and_validate(
    source: &mut dyn AxSource,
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: Option<&NativeLook>,
) -> Result<(ResolvedAxApp, u64, Option<u64>), AxError> {
    let app = resolve_app(source, app_name, app_pid)?;
    let (element, root_window_number) = resolve_path(source, app.element, path)?;
    if let Some(look) = expected {
        let mut probe = look.clone();
        if probe.pid.is_none() {
            probe.pid = app.pid;
        }
        if !probe.matches_source(source, element)? {
            return Err(AxError::StaleElement);
        }
    }
    Ok((app, element, root_window_number))
}

/// Perform a native AX action at a snapshot path, with optional look check.
/// Call a named AX action only when the element's advertised action list
/// either includes it or was unavailable. A present list that omits the
/// action is a refusal before any native call starts.
fn perform_declared_action(
    source: &mut dyn AxSource,
    element: u64,
    action_name: &str,
) -> Result<(), AxError> {
    if let Some(actions) = source.actions(element)? {
        if !actions
            .iter()
            .any(|declared| declared.eq_ignore_ascii_case(action_name))
        {
            return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
        }
    }
    source.perform_action(element, action_name)
}

pub fn perform_action_from_source(
    source: &mut dyn AxSource,
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: Option<&NativeLook>,
    action: &AxAction,
) -> Result<(String, ResolvedAxApp), AxError> {
    let (app, element, _) = resolve_and_validate(source, app_name, app_pid, path, expected)?;
    let message = match action {
        AxAction::Press | AxAction::Invoke | AxAction::Toggle => {
            perform_declared_action(source, element, "AXPress")?;
            "pressed the accessibility element".to_string()
        }
        AxAction::Increment => {
            perform_declared_action(source, element, "AXIncrement")?;
            "incremented the accessibility element".to_string()
        }
        AxAction::Decrement => {
            perform_declared_action(source, element, "AXDecrement")?;
            "decremented the accessibility element".to_string()
        }
        AxAction::ShowMenu => {
            perform_declared_action(source, element, "AXShowMenu")?;
            "opened the accessibility element's menu".to_string()
        }
        AxAction::SetValue { value } => {
            let settable = source.is_settable(element, "AXValue")?;
            if !settable {
                return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
            }
            source.set_value(element, value)?;
            "set the accessibility element's value".to_string()
        }
        AxAction::Focus => {
            source.set_focused(element)?;
            "focused the accessibility element".to_string()
        }
        AxAction::Select | AxAction::AddToSelection => {
            if !source.is_settable(element, "AXSelected")? {
                return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
            }
            source.set_bool_attribute(element, "AXSelected", true)?;
            "selected the accessibility element".to_string()
        }
        AxAction::RemoveFromSelection => {
            if !source.is_settable(element, "AXSelected")? {
                return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
            }
            source.set_bool_attribute(element, "AXSelected", false)?;
            "removed the accessibility element from the selection".to_string()
        }
        AxAction::Expand => {
            if !source.is_settable(element, "AXExpanded")? {
                return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
            }
            source.set_bool_attribute(element, "AXExpanded", true)?;
            "expanded the accessibility element".to_string()
        }
        AxAction::Collapse => {
            if !source.is_settable(element, "AXExpanded")? {
                return Err(AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
            }
            source.set_bool_attribute(element, "AXExpanded", false)?;
            "collapsed the accessibility element".to_string()
        }
        AxAction::Scroll { direction } => {
            let action_name = match direction {
                crate::types::ScrollDirection::Up => "AXScrollUpByPage",
                crate::types::ScrollDirection::Down => "AXScrollDownByPage",
                crate::types::ScrollDirection::Left => "AXScrollLeftByPage",
                crate::types::ScrollDirection::Right => "AXScrollRightByPage",
            };
            perform_declared_action(source, element, action_name)?;
            format!("scrolled the accessibility element {direction:?}")
        }
    };
    Ok((message, app))
}

/// One read from a fresh native source. Used inside a blocking worker.
fn read_native_blocking(app_name: Option<&str>, limits: TreeLimits) -> Result<AxTreeRead, AxError> {
    let mut source = NativeAxSource::new();
    read_tree_from_source(&mut source, app_name, limits)
}

fn perform_action_blocking(
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: Option<&NativeLook>,
    action: &AxAction,
) -> Result<(String, ResolvedAxApp), AxError> {
    let mut source = NativeAxSource::new();
    perform_action_from_source(&mut source, app_name, app_pid, path, expected, action)
}

pub(crate) fn validate_target_blocking(
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: &NativeLook,
) -> Result<PathTarget, AxError> {
    let mut source = NativeAxSource::new();
    let (app, element, root_window_number) =
        resolve_and_validate(&mut source, app_name, app_pid, path, Some(expected))?;
    if let Some(expected_window) = expected.window_number {
        if let Some(actual) = root_window_number {
            if actual != expected_window {
                return Err(AxError::StaleElement);
            }
        }
    }
    Ok(PathTarget {
        element,
        app_pid: app.pid,
        app_name: app.name,
        window_number: expected.window_number.or(root_window_number),
        path: path.to_vec(),
    })
}

/// Run a blocking closure on a detached worker with a deadline.
///
/// A timed-out blocking worker cannot be killed; it is detached so runtime
/// teardown never waits on it, and the inner AX messaging timeout bounds how
/// long the worker can stay inside the system call.
fn run_blocking<T, F>(timeout: Duration, label: &'static str, work: F) -> Result<T, AxError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AxError> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name(format!("macos-ax-{label}"))
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|_| AxError::Unsupported)?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(AxError::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(AxError::Api(-25204)),
    }
}

/// Async wrapper around a bounded native tree read.
pub async fn read_tree(
    app_name: Option<&str>,
    limits: TreeLimits,
    timeout: Duration,
) -> Result<AxTreeRead, AxError> {
    let app = app_name.map(String::from);
    run_blocking(timeout, "tree", move || read_native_blocking(app.as_deref(), limits))
}

/// Async wrapper around a bounded native AX action.
pub async fn perform_action(
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: Option<NativeLook>,
    action: AxAction,
    timeout: Duration,
) -> Result<(String, ResolvedAxApp), AxError> {
    let app = app_name.map(String::from);
    let path = path.to_vec();
    run_blocking(timeout, "action", move || {
        perform_action_blocking(app.as_deref(), app_pid, &path, expected.as_ref(), &action)
    })
}

/// Async wrapper validating a snapshot target against the fresh native tree.
pub async fn validate_target(
    app_name: Option<&str>,
    app_pid: Option<i32>,
    path: &[usize],
    expected: NativeLook,
    timeout: Duration,
) -> Result<PathTarget, AxError> {
    let app = app_name.map(String::from);
    let path = path.to_vec();
    run_blocking(timeout, "look", move || {
        validate_target_blocking(app.as_deref(), app_pid, &path, &expected)
    })
}

/// A point-level Accessibility hit: the element the system would route an
/// event to, with the answer for "which application owns it".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxPointElement {
    pub role: String,
    pub label: Option<String>,
    pub bounds: Option<Rect>,
    pub pid: Option<i32>,
    pub app_name: Option<String>,
}

/// Ask the system which element receives an event at a screen point.
///
/// This is the same query `hit_test` performs, but structured: a missing
/// Accessibility grant returns [`AxError::PermissionDenied`] so P3 preflight
/// can name the missing permission instead of folding it into "unknown".
pub(crate) fn element_at_position(point: Point) -> Result<Option<AxPointElement>, AxError> {
    let mut source = NativeAxSource::new();
    // SAFETY: system-wide element is created and released here; the element
    // copied out is stored in `source` (owned +1) and released on drop.
    unsafe {
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return Err(AxError::Unsupported);
        }
        let _ = AXUIElementSetMessagingTimeout(system, 1.5);
        let mut element: AXUIElementRef = std::ptr::null();
        let status =
            AXUIElementCopyElementAtPosition(system, point.x as f32, point.y as f32, &mut element);
        CFRelease(system);
        match status {
            0 => {}
            AX_ERROR_API_DISABLED => return Err(AxError::PermissionDenied),
            AX_ERROR_TIMEOUT | AX_ERROR_COULD_NOT_COMPLETE => return Err(AxError::Timeout),
            AX_ERROR_INVALID_ELEMENT => return Ok(None),
            -25208 => return Err(AxError::Unsupported),
            other => return Err(AxError::Api(other)),
        }
        if element.is_null() {
            return Ok(None);
        }
        let id = source.store(element);
        let role = source.role(id)?.unwrap_or_default();
        if role.is_empty() {
            return Ok(None);
        }
        let label = source.label(id)?;
        let bounds = source.bounds(id)?;
        let pid = source.pid(id).ok();
        let app_name = source.app_name_for_element(id)?;
        Ok(Some(AxPointElement {
            role,
            label,
            bounds,
            pid,
            app_name,
        }))
    }
}

/// The owning application name at a point (native positional query).
pub(crate) fn application_at_position(point: Point) -> Result<Option<String>, AxError> {
    Ok(element_at_position(point)?.and_then(|info| info.app_name))
}

/// The application currently holding AX focus, as ownership facts (no
/// pointers): pid, display name and the focused window's number when the
/// application publishes one.
///
/// Used to record the frontmost app on a screenshot observation binding and
/// to check that focus has not moved before a foreground action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedApp {
    pub pid: Option<i32>,
    pub name: Option<String>,
    pub window_number: Option<u64>,
    pub process_generation: Option<u64>,
}

/// Blocking focused-application lookup, suitable for preflight's own worker.
///
/// The system-wide `AXFocusedApplication` attribute is the primary source.
/// Some hosts (observed on macOS when the focused app is a terminal) answer
/// it with `kAXErrorCannotComplete` even though application-level AX queries
/// work; fall back to `NSWorkspace.frontmostApplication` for the app identity
/// and use that PID's AX element for the focused window number.
pub(crate) fn focused_application_sync() -> Result<Option<FocusedApp>, AxError> {
    let mut source = NativeAxSource::new();
    match source.focused_application() {
        Ok(app) => {
            let pid = source.pid(app).ok();
            let name = source
                .label(app)
                .ok()
                .flatten()
                .or_else(|| pid.and_then(|p| source.name_of_pid(p)));
            let window_number = match source.focused_window(app) {
                Ok(Some(window)) => source.window_number(window).ok().flatten(),
                _ => None,
            };
            Ok(Some(FocusedApp {
                process_generation: pid.and_then(super::window_list::process_generation),
                pid,
                name: name.filter(|name| !name.trim().is_empty()),
                window_number,
            }))
        }
        Err(AxError::PermissionDenied) => Err(AxError::PermissionDenied),
        Err(_) => frontmost_application_fallback(),
    }
}

/// AppKit fallback for the focused app identity when the system-wide AX
/// attribute cannot complete.
fn frontmost_application_fallback() -> Result<Option<FocusedApp>, AxError> {
    let Some(frontmost) = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()
    else {
        return Ok(None);
    };
    let pid = frontmost.processIdentifier();
    if pid <= 0 {
        return Ok(None);
    }
    let name = frontmost
        .localizedName()
        .map(|name| name.to_string())
        .filter(|name| !name.trim().is_empty());
    let mut source = NativeAxSource::new();
    let window_number = source
        .application(pid)
        .ok()
        .and_then(|app| source.focused_window(app).ok().flatten())
        .and_then(|window| source.window_number(window).ok().flatten());
    Ok(Some(FocusedApp {
        process_generation: super::window_list::process_generation(pid),
        pid: Some(pid),
        name,
        window_number,
    }))
}

/// Async wrapper around the focused-application lookup.
///
/// Used when recording a screenshot's observation binding; a failure here is
/// best-effort and must not fail the screenshot.
pub async fn focused_application(timeout: Duration) -> Result<Option<FocusedApp>, AxError> {
    run_blocking(timeout, "focused-app", focused_application_sync)
}

/// Focused application's display name from native AX (used by `active_app`
/// and permission diagnostics).
pub fn focused_application_name() -> Result<Option<String>, AxError> {
    Ok(focused_application_sync()?.and_then(|app| app.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug, Clone, Default)]
    struct FakeNode {
        role: String,
        label: Option<String>,
        value: Option<String>,
        bounds: Option<Rect>,
        enabled: Option<bool>,
        focused: Option<bool>,
        identifier: Option<String>,
        actions: Option<Vec<String>>,
        children: Vec<u64>,
        declared_children: Option<u32>,
        window_number: Option<u64>,
        settable: bool,
    }

    #[derive(Default)]
    struct FakeAx {
        nodes: BTreeMap<u64, FakeNode>,
        apps: HashMap<i32, u64>,
        names: HashMap<i32, String>,
        focused_app: Option<u64>,
        focused_windows: HashMap<u64, u64>,
        pids: HashMap<u64, i32>,
        performed: Vec<(u64, String)>,
        set_values: Vec<(u64, String)>,
        focused_set: Vec<u64>,
        bool_attributes: Vec<(u64, String, bool)>,
        fail_role_for: HashSet<u64>,
        timeout_on_children_for: HashSet<u64>,
        fail_action_for: HashMap<u64, AxError>,
        fail_set_value_for: HashMap<u64, AxError>,
        fail_bool_for: HashMap<u64, AxError>,
    }

    impl FakeAx {
        fn new() -> Self {
            Self::default()
        }

        fn node(&mut self, id: u64, role: &str, label: Option<&str>) -> &mut FakeNode {
            self.nodes.insert(
                id,
                FakeNode {
                    role: role.to_string(),
                    label: label.map(String::from),
                    bounds: Some(Rect::new(0, 0, 100, 40)),
                    enabled: Some(true),
                    focused: Some(false),
                    ..Default::default()
                },
            );
            self.nodes.get_mut(&id).unwrap()
        }

        fn get(&self, id: u64) -> &FakeNode {
            self.nodes.get(&id).expect("missing fake node")
        }
    }

    impl AxSource for FakeAx {
        fn focused_application(&mut self) -> Result<u64, AxError> {
            self.focused_app.ok_or(AxError::InvalidElement)
        }
        fn application(&mut self, pid: i32) -> Result<u64, AxError> {
            self.apps
                .get(&pid)
                .copied()
                .ok_or(AxError::ApplicationNotFound(pid.to_string()))
        }
        fn find_pid_by_name(&mut self, name: &str) -> Option<i32> {
            self.names
                .iter()
                .find(|(_, n)| n.eq_ignore_ascii_case(name))
                .map(|(pid, _)| *pid)
        }
        fn pid(&mut self, element: u64) -> Result<i32, AxError> {
            self.pids
                .get(&element)
                .copied()
                .or_else(|| {
                    self.apps
                        .iter()
                        .find(|(_, e)| **e == element)
                        .map(|(p, _)| *p)
                })
                .ok_or(AxError::InvalidElement)
        }
        fn name_of_pid(&mut self, pid: i32) -> Option<String> {
            self.names.get(&pid).cloned()
        }
        fn role(&mut self, element: u64) -> Result<Option<String>, AxError> {
            if self.fail_role_for.contains(&element) {
                return Err(AxError::PermissionDenied);
            }
            let _ = self.get(element);
            Ok(Some(self.get(element).role.clone()))
        }
        fn label(&mut self, element: u64) -> Result<Option<String>, AxError> {
            Ok(self.get(element).label.clone())
        }
        fn value(&mut self, element: u64) -> Result<Option<String>, AxError> {
            Ok(self.get(element).value.clone())
        }
        fn bounds(&mut self, element: u64) -> Result<Option<Rect>, AxError> {
            Ok(self.get(element).bounds)
        }
        fn enabled(&mut self, element: u64) -> Result<Option<bool>, AxError> {
            Ok(self.get(element).enabled)
        }
        fn focused(&mut self, element: u64) -> Result<Option<bool>, AxError> {
            Ok(self.get(element).focused)
        }
        fn identifier(&mut self, element: u64) -> Result<Option<String>, AxError> {
            Ok(self.get(element).identifier.clone())
        }
        fn actions(&mut self, element: u64) -> Result<Option<Vec<String>>, AxError> {
            Ok(self.get(element).actions.clone())
        }
        fn windows(&mut self, app: u64) -> Result<AxChildren, AxError> {
            let node = self.get(app).clone();
            Ok(AxChildren {
                elements: node.children.clone(),
                count: node.declared_children.or(Some(node.children.len() as u32)),
            })
        }
        fn children(&mut self, element: u64) -> Result<AxChildren, AxError> {
            if self.timeout_on_children_for.contains(&element) {
                return Err(AxError::Timeout);
            }
            let node = self.get(element).clone();
            Ok(AxChildren {
                elements: node.children.clone(),
                count: node.declared_children.or(Some(node.children.len() as u32)),
            })
        }
        fn focused_window(&mut self, app: u64) -> Result<Option<u64>, AxError> {
            Ok(self.focused_windows.get(&app).copied())
        }
        fn window_number(&mut self, element: u64) -> Result<Option<u64>, AxError> {
            Ok(self.get(element).window_number)
        }
        fn perform_action(&mut self, element: u64, action: &str) -> Result<(), AxError> {
            if let Some(error) = self.fail_action_for.get(&element).cloned() {
                return Err(error);
            }
            self.performed.push((element, action.to_string()));
            Ok(())
        }
        fn is_settable(&mut self, element: u64, _attribute: &str) -> Result<bool, AxError> {
            Ok(self.get(element).settable)
        }
        fn set_value(&mut self, element: u64, value: &str) -> Result<(), AxError> {
            if let Some(error) = self.fail_set_value_for.get(&element).cloned() {
                return Err(error);
            }
            self.set_values.push((element, value.to_string()));
            Ok(())
        }
        fn set_focused(&mut self, element: u64) -> Result<(), AxError> {
            self.focused_set.push(element);
            Ok(())
        }
        fn set_bool_attribute(
            &mut self,
            element: u64,
            attribute: &str,
            value: bool,
        ) -> Result<(), AxError> {
            if let Some(error) = self.fail_bool_for.get(&element).cloned() {
                return Err(error);
            }
            self.bool_attributes
                .push((element, attribute.to_string(), value));
            Ok(())
        }
    }

    /// A small app: window 10 → group 11 → button 12, text field 13.
    fn sample_app() -> FakeAx {
        let mut fake = FakeAx::new();
        fake.apps.insert(100, 1);
        fake.names.insert(100, "Notes".to_string());
        fake.focused_app = Some(1);
        for element in [1u64, 10, 11, 12, 13] {
            fake.pids.insert(element, 100);
        }
        fake.node(1, "AXApplication", Some("Notes"));
        {
            let app = fake.node(1, "AXApplication", Some("Notes"));
            app.children = vec![10];
        }
        {
            let win = fake.node(10, "AXWindow", Some("Notes Window"));
            win.children = vec![11];
            win.window_number = Some(4242);
        }
        fake.focused_windows.insert(1, 10);
        {
            let group = fake.node(11, "AXGroup", None);
            group.children = vec![12, 13];
        }
        {
            let button = fake.node(12, "AXButton", Some("Save"));
            button.identifier = Some("save-button".to_string());
            button.actions = Some(vec!["AXPress".to_string()]);
            button.bounds = Some(Rect::new(10, 20, 80, 30));
        }
        {
            let field = fake.node(13, "AXTextField", Some("Title"));
            field.actions = Some(vec!["AXValueChanged".to_string()]);
            field.settable = true;
            field.bounds = Some(Rect::new(10, 60, 300, 24));
        }
        fake
    }

    #[test]
    fn tree_walk_maps_roles_labels_bounds_actions_and_identifiers() {
        let mut fake = sample_app();
        let read = read_tree_from_source(&mut fake, None, TreeLimits::default()).unwrap();
        assert_eq!(read.app_name.as_deref(), Some("Notes"));
        assert_eq!(read.app_pid, Some(100));
        assert_eq!(read.window_number, Some(4242));
        assert_eq!(read.elements.len(), 1);
        let window = &read.elements[0];
        assert_eq!(window.role, "AXWindow");
        assert_eq!(window.children.len(), 1);
        let group = &window.children[0];
        let button = &group.children[0];
        assert_eq!(button.role, "AXButton");
        assert_eq!(button.label.as_deref(), Some("Save"));
        assert_eq!(button.id, "save-button");
        assert_eq!(button.bounds, Some(Rect::new(10, 20, 80, 30)));
        assert_eq!(button.enabled, Tri::Known(true));
        assert_eq!(button.actions, Some(vec!["AXPress".to_string()]));
        assert!(!window.truncated);
    }

    #[test]
    fn tree_walk_marks_depth_cut_instead_of_claiming_complete() {
        let mut fake = sample_app();
        let limits = TreeLimits {
            max_depth: 1,
            ..TreeLimits::default()
        };
        let read = read_tree_from_source(&mut fake, None, limits).unwrap();
        let group = &read.elements[0].children[0];
        assert!(group.truncated, "depth cut must be marked");
        assert_eq!(group.children.len(), 0);
        assert_eq!(group.children_count, Some(2));
        assert!(read.elements[0].truncated, "the root inherits cut state");
        assert!(!UiElement::tree_is_complete(&read.elements));
    }

    #[test]
    fn tree_walk_respects_node_budget_and_marks_truncated() {
        let mut fake = sample_app();
        let limits = TreeLimits {
            max_depth: 8,
            max_nodes: 2,
            ..TreeLimits::default()
        };
        let read = read_tree_from_source(&mut fake, None, limits).unwrap();
        assert!(!read.elements.is_empty());
        assert!(read.elements[0].truncated, "a budget cut must be visible on the tree");
        assert!(!UiElement::tree_is_complete(&read.elements));
    }

    #[test]
    fn tree_walk_protects_against_child_cycles() {
        let mut fake = sample_app();
        // Window 10 -> group 11 -> window 10 (cycle back to the root).
        let group = fake.node(11, "AXGroup", None);
        group.children = vec![12, 13, 10];
        let read = read_tree_from_source(&mut fake, None, TreeLimits::default()).unwrap();
        let group = &read.elements[0].children[0];
        assert!(group.truncated, "the repeated child must mark the subtree cut: {group:?}");
        assert!(read.elements[0].truncated);
    }

    #[test]
    fn declared_children_greater_than_readable_marks_tree_incomplete() {
        let mut fake = sample_app();
        fake.node(11, "AXGroup", None).declared_children = Some(5);
        let read = read_tree_from_source(&mut fake, None, TreeLimits::default()).unwrap();
        assert!(read.elements[0].children[0].truncated);
        assert!(!UiElement::tree_is_complete(&read.elements));
    }

    #[test]
    fn permission_denial_and_timeout_are_not_hidden_as_empty_trees() {
        let mut fake = sample_app();
        fake.fail_role_for.insert(11);
        let err = read_tree_from_source(&mut fake, None, TreeLimits::default()).unwrap_err();
        assert_eq!(err, AxError::PermissionDenied);
        assert!(!err.falls_back_to_legacy());

        let mut fake = sample_app();
        fake.timeout_on_children_for.insert(11);
        let err = read_tree_from_source(&mut fake, None, TreeLimits::default()).unwrap_err();
        assert_eq!(err, AxError::Timeout);
        assert!(!err.falls_back_to_legacy());
        assert!(matches!(err.into_computer_error(), ComputerError::Timeout));
    }

    #[test]
    fn explicit_app_resolves_by_name_and_unknown_app_fails_clearly() {
        let mut fake = sample_app();
        let read = read_tree_from_source(&mut fake, Some("Notes"), TreeLimits::default()).unwrap();
        assert_eq!(read.app_pid, Some(100));
        let err =
            read_tree_from_source(&mut fake, Some("NoSuchApp"), TreeLimits::default()).unwrap_err();
        assert_eq!(err, AxError::ApplicationNotFound("NoSuchApp".to_string()));
        assert!(!err.falls_back_to_legacy());
    }

    #[test]
    fn native_action_press_set_value_and_focus() {
        let mut fake = sample_app();
        let path = [0usize, 0, 0];
        let (message, _) =
            perform_action_from_source(&mut fake, None, None, &path, None, &AxAction::Press)
                .unwrap();
        assert!(message.contains("pressed"));
        assert_eq!(fake.performed, vec![(12, "AXPress".to_string())]);

        let (_, _) = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 1],
            None,
            &AxAction::SetValue { value: "hello".to_string() },
        )
        .unwrap();
        assert_eq!(fake.set_values, vec![(13, "hello".to_string())]);

        let (_, _) =
            perform_action_from_source(&mut fake, None, None, &[0, 0, 0], None, &AxAction::Focus)
                .unwrap();
        assert_eq!(fake.focused_set, vec![12]);
    }

    #[test]
    fn native_extended_semantic_actions_map_or_refuse() {
        let mut fake = sample_app();
        fake.node(12, "AXButton", Some("Save")).actions = Some(vec![
            "AXIncrement".to_string(),
            "AXDecrement".to_string(),
            "AXShowMenu".to_string(),
            "AXScrollUpByPage".to_string(),
            "AXScrollDownByPage".to_string(),
            "AXScrollLeftByPage".to_string(),
            "AXScrollRightByPage".to_string(),
        ]);
        let path = [0usize, 0, 0];
        for (action, expected) in [
            (AxAction::Increment, "AXIncrement"),
            (AxAction::Decrement, "AXDecrement"),
            (AxAction::ShowMenu, "AXShowMenu"),
        ] {
            let (_, _) =
                perform_action_from_source(&mut fake, None, None, &path, None, &action).unwrap();
            assert_eq!(fake.performed.last(), Some(&(12, expected.to_string())));
        }
        fake.node(12, "AXButton", Some("Save")).settable = true;
        for (action, attr, expected) in [
            (AxAction::Select, "AXSelected", true),
            (AxAction::AddToSelection, "AXSelected", true),
            (AxAction::RemoveFromSelection, "AXSelected", false),
            (AxAction::Expand, "AXExpanded", true),
            (AxAction::Collapse, "AXExpanded", false),
        ] {
            let (_, _) =
                perform_action_from_source(&mut fake, None, None, &path, None, &action).unwrap();
            assert_eq!(
                fake.bool_attributes.last(),
                Some(&(12, attr.to_string(), expected)),
                "{action:?}"
            );
        }
        for (direction, expected) in [
            (crate::types::ScrollDirection::Up, "AXScrollUpByPage"),
            (crate::types::ScrollDirection::Down, "AXScrollDownByPage"),
            (crate::types::ScrollDirection::Left, "AXScrollLeftByPage"),
            (crate::types::ScrollDirection::Right, "AXScrollRightByPage"),
        ] {
            let (_, _) = perform_action_from_source(
                &mut fake,
                None,
                None,
                &path,
                None,
                &AxAction::Scroll { direction },
            )
            .unwrap();
            assert_eq!(fake.performed.last(), Some(&(12, expected.to_string())));
        }
        fake.node(12, "AXButton", Some("Save")).settable = false;
        for action in [AxAction::Select, AxAction::Expand] {
            let err = perform_action_from_source(&mut fake, None, None, &path, None, &action)
                .unwrap_err();
            assert_eq!(err, AxError::Api(AX_ERROR_ACTION_UNSUPPORTED), "{action:?}");
        }
    }

    #[test]
    fn native_action_source_faults_are_structured_and_never_fallback() {
        let mut fake = sample_app();
        fake.node(12, "AXButton", Some("Save")).settable = true;
        fake.node(13, "AXTextField", Some("Title")).settable = true;

        fake.fail_action_for.insert(12, AxError::Api(-25204));
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            None,
            &AxAction::Increment,
        )
        .unwrap_err();
        assert_eq!(err, AxError::Api(-25204));
        assert!(!err.falls_back_to_legacy());
        assert!(fake.performed.is_empty(), "a failed action must not be recorded");

        fake.fail_action_for.clear();
        fake.fail_action_for.insert(12, AxError::Timeout);
        let err =
            perform_action_from_source(&mut fake, None, None, &[0, 0, 0], None, &AxAction::Press)
                .unwrap_err();
        assert_eq!(err, AxError::Timeout);
        assert!(matches!(err.into_computer_error(), ComputerError::Timeout));

        fake.fail_bool_for.insert(12, AxError::PermissionDenied);
        let err =
            perform_action_from_source(&mut fake, None, None, &[0, 0, 0], None, &AxAction::Select)
                .unwrap_err();
        assert_eq!(err, AxError::PermissionDenied);
        assert!(matches!(err.into_computer_error(), ComputerError::PermissionMissing { .. }));
        assert!(fake.bool_attributes.is_empty());

        fake.fail_set_value_for
            .insert(13, AxError::AttributeUnavailable);
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 1],
            None,
            &AxAction::SetValue { value: "value".to_string() },
        )
        .unwrap_err();
        assert_eq!(err, AxError::AttributeUnavailable);
        assert!(matches!(err.into_computer_error(), ComputerError::ElementNotFound(_)));
        assert!(fake.set_values.is_empty());
    }

    #[test]
    fn native_look_readback_rejects_changed_bounds_and_role() {
        let mut fake = sample_app();
        let look = NativeLook {
            pid: Some(100),
            window_number: Some(4242),
            role: "AXButton".to_string(),
            label: Some("Save".to_string()),
            bounds: Some(Rect::new(10, 20, 80, 30)),
        };
        fake.node(12, "AXButton", Some("Save")).bounds = Some(Rect::new(11, 20, 80, 30));
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .unwrap_err();
        assert_eq!(err, AxError::StaleElement);

        fake.node(12, "AXImage", Some("Save")).bounds = Some(Rect::new(10, 20, 80, 30));
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .unwrap_err();
        assert_eq!(err, AxError::StaleElement);
        assert!(fake.performed.is_empty());
    }

    #[test]
    fn set_value_refuses_a_non_settable_element() {
        let mut fake = sample_app();
        fake.node(13, "AXTextField", Some("Title")).settable = false;
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 1],
            None,
            &AxAction::SetValue { value: "hello".to_string() },
        )
        .unwrap_err();
        assert_eq!(err, AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
        assert!(fake.set_values.is_empty());
    }

    #[test]
    fn native_action_not_in_advertised_ax_actions_is_refused_before_dispatch() {
        let mut fake = sample_app();
        let path = [0usize, 0, 0];
        let err =
            perform_action_from_source(&mut fake, None, None, &path, None, &AxAction::Increment)
                .unwrap_err();
        assert_eq!(err, AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
        assert!(fake.performed.is_empty());

        fake.node(12, "AXButton", Some("Save")).actions =
            Some(vec!["AXScrollUpByPage".to_string()]);
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &path,
            None,
            &AxAction::Scroll {
                direction: crate::types::ScrollDirection::Down,
            },
        )
        .unwrap_err();
        assert_eq!(err, AxError::Api(AX_ERROR_ACTION_UNSUPPORTED));
        assert!(fake.performed.is_empty());
    }

    #[test]
    fn native_look_validation_rejects_a_changed_node_without_fuzzy_matching() {
        let mut fake = sample_app();
        let look = NativeLook {
            pid: Some(100),
            window_number: Some(4242),
            role: "AXButton".to_string(),
            label: Some("Save".to_string()),
            bounds: Some(Rect::new(10, 20, 80, 30)),
        };
        assert_eq!(
            perform_action_from_source(
                &mut fake,
                None,
                None,
                &[0, 0, 0],
                Some(&look),
                &AxAction::Press
            )
            .map(|_| ()),
            Ok(())
        );

        // The label changed; the same path must not be treated as the button.
        fake.node(12, "AXButton", Some("Delete"));
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .unwrap_err();
        assert_eq!(err, AxError::StaleElement);
        assert!(matches!(err.into_computer_error(), ComputerError::StaleElement(_)));
    }

    #[test]
    fn native_look_validation_rejects_changed_pid_and_window_number() {
        let mut fake = sample_app();
        {
            let node = fake.node(12, "AXButton", Some("Save"));
            node.window_number = Some(4242);
            node.bounds = Some(Rect::new(10, 20, 80, 30));
        }
        let mut look = NativeLook {
            pid: Some(100),
            window_number: Some(4242),
            role: "AXButton".to_string(),
            label: Some("Save".to_string()),
            bounds: Some(Rect::new(10, 20, 80, 30)),
        };
        perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .expect("matching pid and window number passes lookup");
        fake.performed.clear();

        look.pid = Some(101);
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .unwrap_err();
        assert_eq!(err, AxError::StaleElement);

        look.pid = Some(100);
        {
            let node = fake.node(12, "AXButton", Some("Save"));
            node.window_number = Some(9999);
            node.bounds = Some(Rect::new(10, 20, 80, 30));
        }
        look.window_number = Some(4242);
        let err = perform_action_from_source(
            &mut fake,
            None,
            None,
            &[0, 0, 0],
            Some(&look),
            &AxAction::Press,
        )
        .unwrap_err();
        assert_eq!(err, AxError::StaleElement);
        assert!(fake.performed.is_empty());
    }

    #[test]
    fn native_unsupported_api_fault_is_marked_for_fallback_without_side_effects() {
        let mut fake = sample_app();
        fake.fail_action_for.insert(12, AxError::Unsupported);
        let err =
            perform_action_from_source(&mut fake, None, None, &[0, 0, 0], None, &AxAction::Press)
                .unwrap_err();
        assert_eq!(err, AxError::Unsupported);
        assert!(err.falls_back_to_legacy());
        assert!(fake.performed.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn live_macos_ax_permission_refusal_is_structured() {
        use crate::platform_macos::permissions;

        let status = permissions::permission_status();
        if status.accessibility {
            println!("[LIVE MACOS] AX permission granted; checking unknown-app refusal");
            let err = read_tree(
                Some("__syscity_missing_ax_app__"),
                TreeLimits::default(),
                Duration::from_secs(2),
            )
            .await
            .expect_err("missing application must be refused");
            assert!(
                matches!(err, AxError::ApplicationNotFound(_) | AxError::Unsupported),
                "unexpected missing-app error: {err:?}"
            );
            return;
        }
        let err = read_tree(None, TreeLimits::default(), Duration::from_secs(2))
            .await
            .expect_err("ungranted AX tree read must be refused, never an empty tree");
        assert_eq!(
            err,
            AxError::PermissionDenied,
            "ungranted AX read must map to PermissionDenied"
        );
        let err =
            perform_action(None, None, &[0, 0], None, AxAction::Press, Duration::from_secs(2))
                .await
                .expect_err("ungranted AX action must be refused");
        assert_eq!(
            err,
            AxError::PermissionDenied,
            "ungranted AX action must map to PermissionDenied"
        );
        let hit = element_at_position(Point::new(1, 1));
        assert!(
            matches!(hit, Err(AxError::PermissionDenied)),
            "ungranted AX hit test must name PermissionDenied: {hit:?}"
        );
        println!("[LIVE MACOS] ungranted AX permission refusal is structured");
    }

    #[test]
    fn unsupported_api_is_the_only_native_error_that_falls_back() {
        assert!(AxError::Unsupported.falls_back_to_legacy());
        assert!(AxError::Api(-25208).falls_back_to_legacy());
        for err in [
            AxError::PermissionDenied,
            AxError::Timeout,
            AxError::InvalidElement,
            AxError::StaleElement,
            AxError::AttributeUnavailable,
            AxError::Api(-25201),
        ] {
            assert!(!err.falls_back_to_legacy(), "{err:?} must not fallback");
        }
    }

    #[test]
    fn native_error_mapping_is_structured() {
        let denied = AxError::PermissionDenied.into_computer_error();
        match denied {
            ComputerError::PermissionMissing { kind } => {
                assert_eq!(kind, crate::MacosPermissionKind::Accessibility)
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(AxError::Timeout.into_computer_error(), ComputerError::Timeout));
        assert!(matches!(
            AxError::InvalidElement.into_computer_error(),
            ComputerError::StaleElement(_)
        ));
        assert!(matches!(
            AxError::Unsupported.into_computer_error(),
            ComputerError::UnsupportedPlatform(_)
        ));
    }

    #[test]
    fn apply_action_from_fake_source_updates_state() {
        let mut fake = sample_app();
        fake.node(12, "AXButton", Some("Save"));
        let path = [0usize, 0, 0];
        perform_action_from_source(&mut fake, None, None, &path, None, &AxAction::Press).unwrap();
        assert_eq!(fake.performed.len(), 1);
    }

    /// Live qualification of native AX reads and exact native-look validation
    /// against the current frontmost app.
    ///
    /// Read-only on purpose: it never presses a real control or changes the
    /// desktop, and loudly skips when Accessibility, Screen Recording or an
    /// interactive desktop/window is unavailable. AXPress qualification on a
    /// disposable document is described in `docs/modules/computer.md`.
    #[tokio::test]
    async fn live_native_ax_read_and_look_qualification() {
        use crate::platform_macos::{capture, permissions};

        let status = permissions::permission_status();
        eprintln!("[LIVE AX] probe permission_status={status:?} json={}", status.to_json());
        if !status.accessibility || !status.screen_recording {
            eprintln!(
                "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: Accessibility \
                 and Screen Recording must both be granted (status={status:?}). Grant them in \
                 System Settings → Privacy & Security → Accessibility and Screen Recording for \
                 the terminal/host running tests, restart it, and re-run."
            );
            return;
        }
        let geometry = match capture::display_geometry_snapshot(None) {
            Ok(geometry) => geometry,
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: no usable \
                     display ({error}); permission status={status:?}"
                );
                return;
            }
        };
        let focused = match focused_application(Duration::from_secs(2)).await {
            Ok(Some(app)) => app,
            Ok(None) => {
                eprintln!(
                    "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: no \
                     frontmost application with an interactive window; permission \
                     status={status:?}"
                );
                return;
            }
            Err(error) => {
                eprintln!(
                    "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: focused \
                     application probe failed in this environment ({error}); permission \
                     status={status:?}"
                );
                return;
            }
        };

        let started = std::time::Instant::now();
        let read =
            match read_tree(focused.name.as_deref(), TreeLimits::default(), Duration::from_secs(5))
                .await
            {
                Ok(read) => read,
                Err(error) => {
                    eprintln!(
                    "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: tree read \
                     of {:?} failed in this environment ({error}); permission status={status:?}",
                    focused.name
                );
                    return;
                }
            };
        let duration_ms = started.elapsed().as_millis();
        let node_count = read.elements.iter().map(count_nodes).sum::<usize>();
        let any_truncated = read.elements.iter().any(|root| root.truncated);
        println!(
            "[LIVE AX] backend=native duration_ms={duration_ms} permission={status:?} \
             app={:?} pid={:?} focused_window={:?} window={:?} display={} points={}x{} \
             pixels={}x{} roots={} nodes={node_count} truncated={any_truncated}",
            read.app_name,
            read.app_pid,
            focused.window_number,
            read.window_number,
            geometry.display_id,
            geometry.bounds.width,
            geometry.bounds.height,
            geometry.pixel_width,
            geometry.pixel_height,
            read.elements.len()
        );
        let Some(root) = read.elements.first() else {
            eprintln!(
                "[LIVE SKIP] live_native_ax_read_and_look_qualification skipped: the frontmost \
                 app {:?} exposes no windows; open a document window and re-run; \
                 permission status={status:?}",
                focused.name
            );
            return;
        };
        let expected = NativeLook {
            pid: read.app_pid.or(focused.pid),
            window_number: read.window_number.or(focused.window_number),
            role: root.role.clone(),
            label: root.label.clone(),
            bounds: root.bounds,
        };
        let validate_started = std::time::Instant::now();
        match validate_target(
            focused.name.as_deref(),
            focused.pid,
            &[0],
            expected,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(target) => println!(
                "[LIVE AX] backend=native target=validated duration_ms={} app={:?} pid={:?} \
                 window={:?} path={:?}",
                validate_started.elapsed().as_millis(),
                target.app_name,
                target.app_pid,
                target.window_number,
                target.path
            ),
            Err(AxError::StaleElement) => println!(
                "[LIVE AX] backend=native target=stale-refused duration_ms={} (the window \
                 changed between read and validation; no fuzzy relocation was attempted)",
                validate_started.elapsed().as_millis()
            ),
            Err(error) => panic!(
                "native target validation failed while permissions were reported granted: \
                 {error}"
            ),
        }

        // A deliberately wrong look at the same path must be refused, never
        // matched by similarity.
        let wrong = NativeLook {
            pid: focused.pid,
            window_number: read.window_number,
            role: "AXRoleThatDoesNotExist".to_string(),
            label: None,
            bounds: None,
        };
        match validate_target(
            focused.name.as_deref(),
            focused.pid,
            &[0],
            wrong,
            Duration::from_secs(5),
        )
        .await
        {
            Err(AxError::StaleElement) | Err(AxError::AttributeUnavailable) => println!(
                "[LIVE AX] backend=native stale_look=refused (exact look validation, no fuzzy \
                 relocation)"
            ),
            Ok(_) => panic!("a wrong native look must not validate"),
            Err(error) => panic!("wrong-look validation failed unexpectedly: {error}"),
        }
    }

    fn count_nodes(element: &UiElement) -> usize {
        1 + element.children.iter().map(count_nodes).sum::<usize>()
    }
}
