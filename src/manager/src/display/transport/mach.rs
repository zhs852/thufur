//! macOS: the VM's leases are private IOSurfaces whose ports arrive in Mach
//! messages, and a frame goes back as an acknowledgement on its send-once
//! reply.
use super::{Frame, HEADS, MAX_DIMENSION, Pointer, Receive, Received, Wake};
use objc2_core_foundation::CFRetained;
use objc2_io_surface::IOSurfaceRef;
use std::{ffi::c_char, mem::size_of, path::Path, ptr::NonNull};
pub(super) use thufur_vmm_protocol::display::mach::SurfaceMessage as Message;
use thufur_vmm_protocol::display::{BGRA, MAX_POINTER, mach::*};

const SERVICE_NAME: usize = 128;

/// Message plus `mach_msg_max_trailer_t`.
#[repr(C)]
#[derive(Default)]
struct Incoming {
    message: Message,
    trailer: [u32; 17],
}

const _: () = assert!(size_of::<Incoming>() == 160);

/// A received lease's IOSurface. Its sender writes it again only once its
/// frame is acknowledged, and never writes a pointer image it sent.
pub struct Surface(CFRetained<IOSurfaceRef>);

// SAFETY: IOSurface references can be transferred between threads.
unsafe impl Send for Surface {}
// SAFETY: Readers borrow pixels no one writes during the lease.
unsafe impl Sync for Surface {}

impl Surface {
    /// The surface a port names, consuming the port's send right.
    fn lookup(port: u32) -> Option<Self> {
        // SAFETY: The descriptor's send right belongs to this task, and the
        // IOSurface reference outlives it.
        let port = unsafe { Port::from_raw(port) }?;
        IOSurfaceRef::lookup_from_mach_port(port.name()).map(Self)
    }

    pub(super) fn holds(&self, width: u32, height: u32, stride: u32) -> bool {
        let surface = &self.0;
        surface.width() == width as usize
            && surface.height() == height as usize
            && surface.bytes_per_row() == stride as usize
            && surface.bytes_per_element() == 4
            && surface.alloc_size() >= stride as usize * height as usize
            && surface.pixel_format() == BGRA
            && stride >= width * 4
    }

    pub(super) fn image(&self, height: u32, stride: u32) -> &[u8] {
        // SAFETY: The receiver checked that the allocation covers the rows,
        // and the sender does not write them during the lease.
        unsafe {
            std::slice::from_raw_parts(
                self.0.base_address().as_ptr().cast(),
                stride as usize * height as usize,
            )
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.alloc_size() as u64
    }

    pub fn iosurface(&self) -> NonNull<IOSurfaceRef> {
        CFRetained::as_ptr(&self.0)
    }
}

pub(super) struct Ack {
    reply: Option<Port>,
    sequence: u64,
}

impl Drop for Ack {
    fn drop(&mut self) {
        let Some(reply) = self.reply.take() else {
            return;
        };
        let mut ack = SurfaceAck {
            header: Header {
                bits: MOVE_SEND_ONCE,
                size: size_of::<SurfaceAck>() as u32,
                remote: reply.name(),
                id: FRAME_ACK,
                ..Header::default()
            },
            sequence: self.sequence,
        };
        // SAFETY: The local message moves this frame's send-once right.
        let result = unsafe {
            mach_msg(
                (&raw mut ack).cast(),
                SEND_MSG | SEND_TIMEOUT,
                size_of::<SurfaceAck>() as u32,
                0,
                0,
                0,
                0,
            )
        };
        // A sent acknowledgement moved the right; an unsent one leaves it to
        // the drop.
        if result == 0 {
            std::mem::forget(reply);
        }
    }
}

pub(in crate::display) struct Receiver {
    port: u32,
    service: [c_char; SERVICE_NAME],
}

impl Receive for Receiver {
    type Waker = Waker;

    fn service(_runtime: &Path) -> Result<String, String> {
        Ok(format!(
            "Q6778FGCPH.moe.zhs.thufur.display.{}",
            uuid::Uuid::new_v4()
        ))
    }

    fn open(service: &str) -> Result<Self, String> {
        if service.len() >= SERVICE_NAME || service.contains('\0') {
            return Err("Invalid display receiver name.".into());
        }
        let mut name = [0; SERVICE_NAME];
        for (slot, byte) in name.iter_mut().zip(service.bytes()) {
            *slot = byte as c_char;
        }
        let mut port = 0;
        // SAFETY: port is a live output slot.
        let mut result = unsafe { mach_port_allocate(mach_task_self_, RIGHT_RECEIVE, &mut port) };
        if result == 0 {
            // SAFETY: port names the receive right allocated above.
            result = unsafe { mach_port_insert_right(mach_task_self_, port, port, MAKE_SEND) };
        }
        if result == 0 {
            // Runtime rendezvous for the VM process; no launchd job is installed.
            // SAFETY: name is NUL-terminated and port holds a send right.
            result = unsafe { bootstrap_register(bootstrap_port, name.as_ptr(), port) };
        }
        if result != 0 {
            if port != 0 {
                release(port);
            }
            return Err(format!(
                "Cannot register display receiver: {}",
                mach_error(result)
            ));
        }
        Ok(Self {
            port,
            service: name,
        })
    }

    fn waker(&self) -> Waker {
        Waker(self.port)
    }

    fn receive(&self) -> Option<Received> {
        let mut incoming = Incoming::default();
        // SAFETY: The buffer covers the declared receive size; the right is live.
        let result = unsafe {
            mach_msg(
                (&raw mut incoming).cast(),
                RECEIVE_MSG,
                0,
                size_of::<Incoming>() as u32,
                self.port,
                0,
                0,
            )
        };
        if result != 0 {
            return None;
        }
        let message = &incoming.message;
        let complex = message.header.bits & COMPLEX != 0;
        let full = message.header.size == size_of::<Message>() as u32;
        if message.header.id == DISPLAY_WAKE
            && message.header.size == size_of::<Header>() as u32
            && !complex
        {
            destroy(&mut incoming);
            return Some(Received::Wake);
        }
        if message.head >= HEADS || message.primary > 1 || message.off > 1 || message.sequence == 0
        {
            destroy(&mut incoming);
            return None;
        }
        let mut frame = Frame::from_message(message);
        if message.header.id == HEAD_REMOVED
            && full
            && !complex
            && message.width == 0
            && message.height == 0
            && message.stride == 0
            && message.header.remote == 0
        {
            return Some(Received::Head {
                frame,
                removed: true,
            });
        }
        if message.header.id == POINTER_MESSAGE {
            return pointer(&mut incoming, full && complex);
        }
        if message.header.id != FRAME_MESSAGE
            || !full
            || !complex
            || message.descriptors != 1
            || message.surface.kind >> 24 != PORT_DESCRIPTOR
            || !(1..=MAX_DIMENSION).contains(&message.width)
            || !(1..=MAX_DIMENSION).contains(&message.height)
        {
            destroy(&mut incoming);
            return None;
        }
        frame.surface = Surface::lookup(message.surface.name);
        frame.ack = Some(Ack {
            // SAFETY: The message's send-once right is this task's.
            reply: unsafe { Port::from_raw(message.header.remote) },
            sequence: message.sequence,
        })
        .filter(|ack| ack.reply.is_some());
        frame.origin = [message.x, message.y];
        frame.primary = message.primary != 0;
        frame.off = message.off != 0;
        frame.received()
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // SAFETY: service is the NUL-terminated name registered by open.
        unsafe { bootstrap_register(bootstrap_port, self.service.as_ptr(), 0) };
        release(self.port);
    }
}

fn pointer(incoming: &mut Incoming, well_formed: bool) -> Option<Received> {
    let message = &incoming.message;
    if !well_formed
        || message.descriptors != 1
        || message.surface.kind >> 24 != PORT_DESCRIPTOR
        || message.header.remote != 0
        || !(1..=MAX_POINTER).contains(&message.width)
        || !(1..=MAX_POINTER).contains(&message.height)
        || message.x < 0
        || message.y < 0
    {
        destroy(incoming);
        return None;
    }
    let surface = Surface::lookup(message.surface.name)?;
    Pointer::received(message, surface, message.primary != 0)
}

fn release(port: u32) {
    // SAFETY: Only the receiver's own port is released, after its last use.
    unsafe {
        mach_port_mod_refs(mach_task_self_, port, RIGHT_RECEIVE, -1);
        mach_port_deallocate(mach_task_self_, port);
    }
}

fn destroy(incoming: &mut Incoming) {
    // SAFETY: The buffer holds a received message whose rights this task owns.
    unsafe { mach_msg_destroy((&raw mut *incoming).cast()) }
}

/// Wakes a blocked receiver by its port; a full queue is already ready.
#[derive(Clone, Copy)]
pub(in crate::display) struct Waker(u32);

impl Wake for Waker {
    fn wake(&self) {
        let mut message = Header {
            bits: MAKE_SEND,
            size: size_of::<Header>() as u32,
            remote: self.0,
            id: DISPLAY_WAKE,
            ..Header::default()
        };
        // SAFETY: The header is a complete local message without descriptors.
        if unsafe {
            mach_msg(
                &mut message,
                SEND_MSG | SEND_TIMEOUT,
                size_of::<Header>() as u32,
                0,
                0,
                0,
                0,
            )
        } == SEND_TIMED_OUT
        {
            // SAFETY: The unsent message still owns its right.
            unsafe { mach_msg_destroy(&mut message) };
        }
    }
}
