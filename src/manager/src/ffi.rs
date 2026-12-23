//! C ownership boundary. Requests run concurrently; the manager locks per VM.
use crate::{
    Manager, Request, Resources,
    display::{Preview, Snapshot, Surface},
};
use serde_json::json;
use std::{
    ffi::{CStr, CString, c_char},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::Arc,
};
use uuid::Uuid;

pub struct Handle {
    manager: Arc<Manager>,
    agents: std::sync::Mutex<crate::agents::Agents>,
}

// Every thread calling in shares one Handle.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Handle>()
};

/// # Safety
/// handle is live. The context must remain valid until unregistering with a null
/// callback returns. The callback runs on receiver threads and must only signal
/// the frontend; it must not call the manager synchronously or block reception.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_manager_set_callbacks(
    handle: *mut Handle,
    frame_callback: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    state_callback: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    desktop_callback: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    context: *mut std::ffi::c_void,
) {
    if handle.is_null() {
        return;
    }
    let address = context as usize;
    // SAFETY: The caller keeps handle alive throughout registration.
    let manager = &unsafe { &*handle }.manager;
    let callbacks = [
        (manager.updates.frames.clone(), frame_callback),
        (manager.updates.state.clone(), state_callback),
        (manager.updates.desktop.clone(), desktop_callback),
    ];
    for (updates, callback) in callbacks {
        updates.set(callback.map(|callback| {
            Box::new(move || {
                // SAFETY: Registration's lifetime and thread-safety contract keeps
                // this callback/context live until unregistering drains it.
                unsafe { callback(address as *mut std::ffi::c_void) };
            }) as Box<dyn Fn() + Send + Sync>
        }));
    }
}

fn reply(result: Result<serde_json::Value, String>) -> *mut c_char {
    let value = match result {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(error) => json!({"ok": false, "error": error}),
    };
    CString::new(value.to_string()).unwrap().into_raw()
}

/// # Safety
/// root/resources are NUL-terminated UTF-8 strings; error is writable. The
/// returned handle has one owner and must be freed after its last call completes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_manager_open(
    root: *const c_char,
    resources: *const c_char,
    error: *mut *mut c_char,
) -> *mut Handle {
    if root.is_null() || resources.is_null() || error.is_null() {
        return std::ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<Arc<Manager>, String> {
        // SAFETY: The caller supplies live NUL-terminated strings for this call.
        let root = unsafe { CStr::from_ptr(root) }
            .to_str()
            .map_err(|e| e.to_string())?;
        // SAFETY: As above, resources is a borrowed C string.
        let resources: Resources =
            serde_json::from_slice(unsafe { CStr::from_ptr(resources) }.to_bytes())
                .map_err(|e| e.to_string())?;
        Manager::open(Path::new(root), resources)
    }))
    .unwrap_or_else(|_| Err("The manager failed to start.".into()));
    match result {
        Ok(manager) => Box::into_raw(Box::new(Handle {
            manager,
            agents: std::sync::Mutex::default(),
        })),
        Err(message) => {
            // SAFETY: The caller provided a writable output slot.
            unsafe {
                *error = CString::new(message.replace('\0', " ")).unwrap().into_raw();
            }
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// handle is live; request is a NUL-terminated JSON string. The caller
/// frees the returned response with thufur_string_free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_manager_request(
    handle: *mut Handle,
    request: *const c_char,
) -> *mut c_char {
    if handle.is_null() || request.is_null() {
        return reply(Err("Invalid manager handle or request.".into()));
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<serde_json::Value, String> {
        // SAFETY: Both pointers are borrowed from the caller for this call.
        let request: Request =
            serde_json::from_slice(unsafe { CStr::from_ptr(request) }.to_bytes())
                .map_err(|e| e.to_string())?;
        // SAFETY: handle remains alive for all outstanding requests.
        let handle = unsafe { &*handle };
        // Agents need the shared manager, which only the handle holds.
        match request {
            Request::Agents { socket } => {
                let mut agents = handle.agents.lock().unwrap();
                agents.set(&handle.manager, socket)?;
                Ok(agents.status(&handle.manager))
            }
            Request::AgentStatus => Ok(handle.agents.lock().unwrap().status(&handle.manager)),
            Request::DisconnectAgent { id } => {
                let agents = handle.agents.lock().unwrap();
                agents.disconnect(id);
                Ok(agents.status(&handle.manager))
            }
            request => handle.manager.request(request),
        }
    }))
    .unwrap_or_else(|_| Err("The manager request failed.".into()));
    reply(result)
}

#[repr(C)]
pub struct FrameBuffer {
    /// The lease's surface, opaque to the app but for its host's accessor.
    pub surface: *const Surface,
    pub data: *const u8,
    pub length: usize,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub sequence: u64,
}
#[repr(C)]
pub struct FrameHead {
    image: FrameBuffer,
    id: u32,
    x: i32,
    y: i32,
    primary: u32,
    off: u32,
}
#[repr(C)]
pub struct FrameSet {
    heads: *const FrameHead,
    count: usize,
    windows: *const FrameHead,
    window_count: usize,
    /// The guest's pointer, or null: its image, its head, its hot spot as
    /// the position, and whether the guest shows it as `primary`.
    pointer: *const FrameHead,
    sequence: u64,
    x: i64,
    y: i64,
    width: u64,
    height: u64,
}
#[repr(C)]
struct AcquiredFrame {
    buffer: FrameSet,
    _heads: Vec<FrameHead>,
    _windows: Vec<FrameHead>,
    _pointer: Option<Box<FrameHead>>,
    _owner: Arc<Snapshot>,
}

#[repr(C)]
struct AcquiredPreview {
    buffer: FrameBuffer,
    _owner: Arc<Preview>,
}

fn machine_id(id: &CStr) -> Option<Uuid> {
    Uuid::parse_str(id.to_str().ok()?).ok()
}

/// # Safety
/// handle and id follow frame_acquire's lifetime contract. This buffer owns copied
/// pixels and retains no source IOSurface; release it with preview_free.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_preview_acquire(
    handle: *mut Handle,
    id: *const c_char,
) -> *mut FrameBuffer {
    if handle.is_null() || id.is_null() {
        return std::ptr::null_mut();
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller borrows a valid C string.
        let id = machine_id(unsafe { CStr::from_ptr(id) })?;
        // SAFETY: handle remains live during the acquisition.
        let owner = unsafe { &*handle }.manager.preview(id)?;
        let buffer = FrameBuffer {
            surface: std::ptr::null(),
            data: owner.pixels.as_ptr(),
            length: owner.pixels.len(),
            width: owner.width,
            height: owner.height,
            stride: owner.stride,
            sequence: owner.sequence,
        };
        Some(
            Box::into_raw(Box::new(AcquiredPreview {
                buffer,
                _owner: owner,
            }))
            .cast::<FrameBuffer>(),
        )
    }))
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// frame is null or an unreleased acquisition from preview_acquire.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_preview_free(frame: *mut FrameBuffer) {
    if !frame.is_null() {
        // SAFETY: FrameBuffer is AcquiredPreview's first repr(C) member.
        unsafe {
            drop(Box::from_raw(frame.cast::<AcquiredPreview>()));
        }
    }
}

/// # Safety
/// handle is live and id is a NUL-terminated UUID. The acquired immutable buffer
/// stays valid until frame_free, even when the receiver replaces its latest frame.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_frame_acquire(
    handle: *mut Handle,
    id: *const c_char,
    after: u64,
) -> *mut FrameSet {
    if handle.is_null() || id.is_null() {
        return std::ptr::null_mut();
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: The caller borrows a valid C string.
        let id = machine_id(unsafe { CStr::from_ptr(id) })?;
        // SAFETY: The caller keeps handle alive until the call completes.
        let owner = unsafe { &*handle }.manager.frame(id, after)?;
        let head = |f: &Arc<crate::display::Frame>| FrameHead {
            image: FrameBuffer {
                surface: f.surface().map_or(std::ptr::null(), std::ptr::from_ref),
                data: f.pixels().as_ptr(),
                length: f.pixels().len(),
                width: f.width(),
                height: f.height(),
                stride: f.stride(),
                sequence: f.sequence(),
            },
            id: f.head(),
            x: f.origin()[0],
            y: f.origin()[1],
            primary: u32::from(f.primary()),
            off: u32::from(f.off()),
        };
        let heads: Vec<_> = owner.frames.iter().map(head).collect();
        let windows: Vec<_> = owner.windows.iter().map(head).collect();
        let pointer = owner.pointer.as_ref().map(|p| {
            Box::new(FrameHead {
                image: FrameBuffer {
                    surface: p.surface(),
                    data: p.pixels().as_ptr(),
                    length: p.pixels().len(),
                    width: p.width(),
                    height: p.height(),
                    stride: p.stride(),
                    sequence: p.sequence(),
                },
                id: p.head(),
                x: p.hot()[0] as i32,
                y: p.hot()[1] as i32,
                primary: u32::from(p.visible()),
                off: 0,
            })
        });
        let buffer = FrameSet {
            heads: heads.as_ptr(),
            count: heads.len(),
            windows: windows.as_ptr(),
            window_count: windows.len(),
            pointer: pointer
                .as_deref()
                .map_or(std::ptr::null(), |p| p as *const FrameHead),
            sequence: owner.sequence,
            x: owner.x,
            y: owner.y,
            width: owner.width,
            height: owner.height,
        };
        Some(
            Box::into_raw(Box::new(AcquiredFrame {
                buffer,
                _heads: heads,
                _windows: windows,
                _pointer: pointer,
                _owner: owner,
            }))
            .cast::<FrameSet>(),
        )
    }))
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

/// The IOSurface behind a lease's surface, or null for none, which lives as
/// long as the frame set or preview holding the surface.
///
/// # Safety
/// surface is null or the surface of a frame set or preview not yet freed.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_surface_iosurface(
    surface: *const Surface,
) -> Option<std::ptr::NonNull<objc2_io_surface::IOSurfaceRef>> {
    // SAFETY: The caller holds the surface's frame set or preview.
    unsafe { surface.as_ref() }.map(Surface::iosurface)
}

/// The USB HID keyboard usage of a Mac's physical key, by its virtual key
/// code, which a key request takes; -1 for a key the guest's keyboard lacks.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub extern "C" fn thufur_key_usage(code: u16) -> i32 {
    thufur_config::keys::usage(code).map_or(-1, i32::from)
}

/// # Safety
/// frame is null or an acquisition that has not already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_frame_free(frame: *mut FrameSet) {
    if !frame.is_null() {
        // SAFETY: FrameSet is the first member of repr(C) AcquiredFrame.
        unsafe {
            drop(Box::from_raw(frame.cast::<AcquiredFrame>()));
        }
    }
}
/// # Safety
/// value is null or a string returned by this library, not previously freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_string_free(value: *mut c_char) {
    if !value.is_null() {
        // SAFETY: This pointer was allocated with CString::into_raw.
        unsafe {
            drop(CString::from_raw(value));
        }
    }
}
/// # Safety
/// handle is null or a handle returned by open. All calls must have completed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_manager_free(handle: *mut Handle) {
    if !handle.is_null() {
        // SAFETY: The owner transfers the live, uniquely owned handle back.
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}
