#![allow(unsafe_code)]
use std::ffi::{CStr, c_char};

pub const FRAME_MESSAGE: i32 = 0x4452_5046;
pub const HEAD_REMOVED: i32 = 0x4452_5052;
pub const FRAME_ACK: i32 = 0x4452_5041;
pub const DISPLAY_WAKE: i32 = 0x4452_5057;
/// A head's pointer image, its hot spot in `x` and `y` and whether the guest
/// shows it in `primary`.
pub const POINTER_MESSAGE: i32 = 0x4452_5043;

/// `mach_msg_header_t`.
#[repr(C)]
#[derive(Default)]
pub struct Header {
    pub bits: u32,
    pub size: u32,
    pub remote: u32,
    pub local: u32,
    pub voucher: u32,
    pub id: i32,
}

/// `mach_msg_port_descriptor_t`; `kind` packs disposition (bits 16..24) and
/// type (24..32).
#[repr(C)]
#[derive(Default)]
pub struct PortDescriptor {
    pub name: u32,
    pub pad: u32,
    pub kind: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct SurfaceMessage {
    pub header: Header,
    pub descriptors: u32,
    pub surface: PortDescriptor,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub sequence: u64,
    pub head: u32,
    pub x: i32,
    pub y: i32,
    pub primary: u32,
    pub off: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct SurfaceAck {
    pub header: Header,
    pub sequence: u64,
}

const _: () = assert!(
    size_of::<Header>() == 24
        && size_of::<SurfaceMessage>() == 88
        && std::mem::offset_of!(SurfaceMessage, sequence) == 56
        && std::mem::offset_of!(SurfaceMessage, primary) == 76
        && std::mem::offset_of!(SurfaceMessage, off) == 80
        && size_of::<SurfaceAck>() == 32
);

pub const RIGHT_RECEIVE: u32 = 1;
pub const MOVE_SEND_ONCE: u32 = 18;
pub const COPY_SEND: u32 = 19;
pub const MAKE_SEND: u32 = 20;
pub const MAKE_SEND_ONCE: u32 = 21;
pub const COMPLEX: u32 = 0x8000_0000;
pub const PORT_DESCRIPTOR: u32 = 0;
pub const SEND_MSG: i32 = 1;
pub const RECEIVE_MSG: i32 = 2;
pub const SEND_TIMEOUT: i32 = 0x10;
pub const SEND_INVALID_DEST: i32 = 0x1000_0003;
pub const SEND_TIMED_OUT: i32 = 0x1000_0004;
pub const NOTIFY_DEAD_NAME: i32 = 0o110;

unsafe extern "C" {
    pub safe static mach_task_self_: u32;
    pub safe static bootstrap_port: u32;
    pub fn bootstrap_look_up(port: u32, service: *const c_char, found: *mut u32) -> i32;
    pub fn bootstrap_register(port: u32, service: *const c_char, right: u32) -> i32;
    pub fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    pub fn mach_port_insert_right(task: u32, name: u32, right: u32, kind: u32) -> i32;
    pub fn mach_port_deallocate(task: u32, name: u32) -> i32;
    pub fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    pub fn mach_port_request_notification(
        task: u32,
        name: u32,
        variant: i32,
        sync: u32,
        notify: u32,
        disposition: u32,
        previous: *mut u32,
    ) -> i32;
    safe fn mach_error_string(error: i32) -> *const c_char;
    pub fn mach_msg(
        message: *mut Header,
        option: i32,
        send_size: u32,
        receive_size: u32,
        receive: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
    pub fn mach_msg_destroy(message: *mut Header);
}

pub fn mach_error(result: i32) -> String {
    // SAFETY: mach_error_string returns a static NUL-terminated string.
    unsafe { CStr::from_ptr(mach_error_string(result)) }
        .to_string_lossy()
        .into_owned()
}

/// A send or send-once right of this task, which it gives up when dropped.
#[derive(Debug)]
pub struct Port(u32);

impl Port {
    /// The right `name`, or `None` for the null name.
    ///
    /// # Safety
    /// `name` is a send or send-once right this task holds, which nothing
    /// else releases.
    pub unsafe fn from_raw(name: u32) -> Option<Self> {
        (name != 0).then_some(Self(name))
    }

    pub fn look_up(service: &CStr) -> Result<Self, i32> {
        let mut name = 0;
        // SAFETY: The service is a live C string and the output a live local.
        match unsafe { bootstrap_look_up(bootstrap_port, service.as_ptr(), &mut name) } {
            0 => Ok(Self(name)),
            result => Err(result),
        }
    }

    pub fn name(&self) -> u32 {
        self.0
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        // SAFETY: The right is this port's own.
        unsafe { mach_port_deallocate(mach_task_self_, self.0) };
    }
}
