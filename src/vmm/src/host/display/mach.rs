//! macOS: leases are IOSurfaces, and they travel to the manager as Mach
//! messages in the wire format of the manager's `display::transport`. A
//! frame's send-once reply returns it after the manager's last reader, on a
//! thread that also hears of the receiver's death.
use super::{Lease, Lock, Ref, Shared, Transport};
use crate::report::{self, Source};
use crate::{Error, Result};
use objc2_core_foundation::{CFMutableDictionary, CFNumber, CFRetained, CFString};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use std::{
    ffi::CString,
    mem::size_of,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};
use thufur_vmm_protocol::display::{
    BGRA,
    mach::{
        DISPLAY_WAKE, FRAME_ACK, FRAME_MESSAGE, HEAD_REMOVED, Header, POINTER_MESSAGE,
        PortDescriptor, SurfaceAck, SurfaceMessage, *,
    },
};

/// An acknowledgement or notification plus `mach_msg_max_trailer_t`.
#[repr(C)]
#[derive(Default)]
struct Incoming {
    ack: SurfaceAck,
    trailer: [u32; 17],
}

/// An IOSurface and the send right that carries it.
pub(super) struct Surface {
    surface: CFRetained<IOSurfaceRef>,
    port: Port,
    pub(super) width: u32,
    pub(super) height: u32,
}

// SAFETY: IOSurface references and port rights are usable from any thread.
unsafe impl Send for Surface {}

impl super::Shown {
    pub fn surface(&self) -> &IOSurfaceRef {
        &self.surface.surface
    }
}

impl Surface {
    pub(super) fn new(width: u32, height: u32) -> Option<Self> {
        // SAFETY: The keys are the framework's constants.
        let keys = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ]
        };
        // Metal needs aligned rows even at odd guest widths.
        let stride = IOSurfaceRef::align_property(keys[3], width as usize * 4);
        let values = [width as i32, height as i32, 4, stride as i32, BGRA as i32];
        let properties = CFMutableDictionary::<CFString, CFNumber>::with_capacity(keys.len());
        for (key, value) in keys.into_iter().zip(values) {
            properties.set(key, &CFNumber::new_i32(value));
        }
        // SAFETY: Each property is a CFString key with a CFNumber value.
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }?;
        // SAFETY: The surface gives this task a send right of its own.
        let port = unsafe { Port::from_raw(surface.create_mach_port()) }?;
        Some(Self {
            surface,
            port,
            width,
            height,
        })
    }

    /// The surface as the graphics device names it: its `IOSurfaceRef`.
    pub(super) fn name(&self) -> Ref {
        CFRetained::as_ptr(&self.surface).as_ptr().cast()
    }

    pub(super) fn locked<R>(&self, lock: Lock, access: impl FnOnce(*mut u8, usize) -> R) -> R {
        let options = match lock {
            Lock::Read => IOSurfaceLockOptions::ReadOnly,
            Lock::Write => IOSurfaceLockOptions::empty(),
        };
        let surface = &self.surface;
        // SAFETY: A null seed is allowed; the lock makes the pixels
        // CPU-accessible until the unlock below.
        unsafe { surface.lock(options, ptr::null_mut()) };
        let result = access(
            surface.base_address().as_ptr().cast(),
            surface.bytes_per_row(),
        );
        // SAFETY: Locked above.
        unsafe { surface.unlock(options, ptr::null_mut()) };
        result
    }
}

/// The manager's receiver, and the port its acknowledgements return on.
pub(super) struct Mach {
    receiver: Port,
    replies: u32,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl Mach {
    fn message(&self, id: i32, surface: Option<&Surface>, lease: &Lease) -> SurfaceMessage {
        SurfaceMessage {
            header: Header {
                bits: if surface.is_some() {
                    COMPLEX | COPY_SEND
                } else {
                    COPY_SEND
                },
                size: size_of::<SurfaceMessage>() as u32,
                remote: self.receiver.name(),
                id,
                ..Header::default()
            },
            descriptors: surface.is_some().into(),
            surface: surface.map_or_else(PortDescriptor::default, |surface| PortDescriptor {
                name: surface.port.name(),
                pad: 0,
                kind: COPY_SEND << 16 | PORT_DESCRIPTOR << 24,
            }),
            width: lease.width,
            height: lease.height,
            stride: lease.stride,
            sequence: lease.sequence,
            head: lease.head,
            x: lease.x,
            y: lease.y,
            primary: lease.primary.into(),
            off: lease.off.into(),
        }
    }

    /// Sends without waiting for room; a dead receiver is lost for good.
    /// An unsent message's rights return to this task and are released,
    /// with its reply's send-once right if it made one.
    fn send(&self, message: &mut SurfaceMessage, reply: bool) -> bool {
        let header = &mut message.header;
        // SAFETY: The message is a live local of its size whose rights are
        // this task's.
        let result = unsafe { mach_msg(header, SEND_MSG | SEND_TIMEOUT, header.size, 0, 0, 0, 0) };
        match result {
            0 => return true,
            SEND_TIMED_OUT => {
                if reply {
                    // SAFETY: The made send-once right came back to this task.
                    unsafe { mach_port_deallocate(mach_task_self_, header.local) };
                }
                // SAFETY: The message's returned rights are this task's.
                unsafe { mach_msg_destroy(header) };
            }
            error => {
                if error == SEND_INVALID_DEST {
                    self.shared.lose();
                }
                report::error(
                    Source::Vmm,
                    format!("Sending a display lease failed: {}", mach_error(error)),
                );
            }
        }
        false
    }
}

impl Transport for Mach {
    fn connect(service: &str, shared: Arc<Shared>) -> Result<Self> {
        let failed =
            |result| Error::Config(format!("connecting the display: {}", mach_error(result)));
        let name =
            CString::new(service).map_err(|_| Error::Config("invalid display service".into()))?;
        let receiver = Port::look_up(&name).map_err(failed)?;
        let mut replies = 0;
        // SAFETY: The output is a live local.
        let result = unsafe { mach_port_allocate(mach_task_self_, RIGHT_RECEIVE, &mut replies) };
        if result != 0 {
            return Err(failed(result));
        }
        // The receiver's death is noticed even while the display is idle.
        let mut previous = 0;
        // SAFETY: Both rights are live; the previous request's right is ours.
        let result = unsafe {
            mach_port_request_notification(
                mach_task_self_,
                receiver.name(),
                NOTIFY_DEAD_NAME,
                0,
                replies,
                MAKE_SEND_ONCE,
                &mut previous,
            )
        };
        // SAFETY: The previous request's right is ours.
        drop(unsafe { Port::from_raw(previous) });
        let mut mach = Self {
            receiver,
            replies,
            stopping: Arc::default(),
            thread: None,
            shared,
        };
        if result != 0 {
            return Err(failed(result));
        }
        let (shared, stopping) = (Arc::clone(&mach.shared), Arc::clone(&mach.stopping));
        let thread = thread::Builder::new()
            .name("display".into())
            .spawn(move || acknowledgements(&shared, &stopping, replies))
            .map_err(|e| Error::Config(format!("starting the display thread: {e}")))?;
        mach.thread = Some(thread);
        Ok(mach)
    }

    fn frame(&self, surface: &Surface, lease: &Lease) -> bool {
        let mut message = self.message(FRAME_MESSAGE, Some(surface), lease);
        message.header.bits |= MAKE_SEND_ONCE << 8;
        message.header.local = self.replies;
        self.send(&mut message, true)
    }

    fn pointer(&self, surface: &Surface, lease: &Lease) -> bool {
        self.send(
            &mut self.message(POINTER_MESSAGE, Some(surface), lease),
            false,
        )
    }

    fn removed(&self, lease: &Lease) -> bool {
        self.send(&mut self.message(HEAD_REMOVED, None, lease), false)
    }
}

impl Drop for Mach {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let mut wake = Header {
            bits: MAKE_SEND,
            size: size_of::<Header>() as u32,
            remote: self.replies,
            id: DISPLAY_WAKE,
            ..Header::default()
        };
        // SAFETY: The message makes a send right from the receive right this
        // sender holds.
        if unsafe { mach_msg(&mut wake, SEND_MSG | SEND_TIMEOUT, wake.size, 0, 0, 0, 0) } != 0 {
            // SAFETY: An unsent message's rights are this task's.
            unsafe { mach_msg_destroy(&mut wake) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: The receive right is this sender's own.
        unsafe { mach_port_mod_refs(mach_task_self_, self.replies, RIGHT_RECEIVE, -1) };
    }
}

/// Returns leases as the manager acknowledges them, until the sender stops or the manager's
/// receiver dies.
fn acknowledgements(shared: &Shared, stopping: &AtomicBool, replies: u32) {
    while !stopping.load(Ordering::Acquire) {
        let mut incoming = Incoming::default();
        // SAFETY: The buffer covers the receive size; the right is live.
        let result = unsafe {
            mach_msg(
                (&raw mut incoming).cast(),
                RECEIVE_MSG,
                0,
                size_of::<Incoming>() as u32,
                replies,
                0,
                0,
            )
        };
        if result != 0 {
            report::error(
                Source::Vmm,
                format!(
                    "Receiving a display acknowledgement failed: {}",
                    mach_error(result)
                ),
            );
            break;
        }
        let header = &incoming.ack.header;
        if header.id == NOTIFY_DEAD_NAME {
            shared.lose();
            break;
        }
        if header.id == FRAME_ACK && header.size == size_of::<SurfaceAck>() as u32 {
            shared.returned(incoming.ack.sequence);
        } else if header.id != DISPLAY_WAKE {
            // SAFETY: The received message's rights are this task's.
            unsafe { mach_msg_destroy((&raw mut incoming).cast()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Cursor, Picture, Pointer, Sender};
    use super::*;
    use std::sync::Mutex;

    /// The first `N` pixels of the surface a received port names, consuming
    /// the port's right.
    fn first_pixels<const N: usize>(port: u32) -> [u32; N] {
        // SAFETY: The received right is this test's.
        let port = unsafe { Port::from_raw(port) }.expect("a port");
        let surface = IOSurfaceRef::lookup_from_mach_port(port.name()).expect("a surface");
        // SAFETY: The surface holds at least `N` pixels, which its sender
        // no longer writes.
        unsafe { surface.base_address().cast::<[u32; N]>().read() }
    }

    #[repr(C)]
    #[derive(Default)]
    struct Received {
        message: SurfaceMessage,
        trailer: [u32; 17],
    }

    /// The next message, which a test fails without rather than waits for.
    fn receive(port: u32) -> Received {
        const RECEIVE_TIMEOUT: i32 = 0x100;
        let mut received = Received::default();
        // SAFETY: The buffer covers the receive size; the right is live.
        let result = unsafe {
            mach_msg(
                (&raw mut received).cast(),
                RECEIVE_MSG | RECEIVE_TIMEOUT,
                0,
                size_of::<Received>() as u32,
                port,
                5000,
                0,
            )
        };
        assert_eq!(result, 0, "no message");
        received
    }

    /// A frame carries the picture with an XOR cursor composed in, its lease
    /// returns, the pointer goes apart, and a head that goes off is removed
    /// and takes its pointer again when it shows.
    #[test]
    fn frames_compose_cursors_and_return() {
        let service = format!("moe.zhs.thufur.vmm-test.{}", std::process::id());
        let name = CString::new(service.as_str()).unwrap();
        let mut port = 0;
        // SAFETY: The outputs are live locals; the rights are this test's.
        unsafe {
            assert_eq!(
                mach_port_allocate(mach_task_self_, RIGHT_RECEIVE, &mut port),
                0
            );
            assert_eq!(
                mach_port_insert_right(mach_task_self_, port, port, MAKE_SEND),
                0
            );
            assert_eq!(bootstrap_register(bootstrap_port, name.as_ptr(), port), 0);
        }
        let sender = Sender::connect(&service).unwrap();
        let (woken, wakes) = std::sync::mpsc::channel();
        let woken = Mutex::new(woken);
        sender.set_wake(Some(Arc::new(move || {
            woken.lock().unwrap().send(()).unwrap()
        })));
        let pixels: Vec<u8> = (0..4u32 * 2)
            .flat_map(|i| (0x0010_2030 * i).to_le_bytes())
            .collect();
        // One opaque white pixel and one inverting one, at (1, 0).
        let cursor = [0xffff_ffff, 0x00ff_ffff];
        let picture = Picture {
            pixels: Some(&pixels),
            width: 4,
            height: 2,
            stride: 16,
            x: 0,
            y: 0,
            primary: true,
            off: true,
            cursor: Some(Cursor {
                pixels: &cursor,
                width: 2,
                height: 1,
                x: 1,
                y: 0,
                xor: true,
            }),
        };
        sender.damage(0, 0, 0, 0, 0);
        sender.publish(0, Some(&picture));
        let frame = receive(port).message;
        assert_eq!(frame.header.id, FRAME_MESSAGE);
        assert_eq!(
            (
                frame.head,
                frame.width,
                frame.height,
                frame.sequence,
                frame.primary,
                frame.off
            ),
            (0, 4, 2, 1, 1, 1)
        );
        assert_eq!(
            first_pixels(frame.surface.name),
            [0, 0xffff_ffff, 0x0020_4060 ^ 0x00ff_ffff, 0x0030_6090]
        );
        let mut ack = SurfaceAck {
            header: Header {
                bits: 18,
                size: size_of::<SurfaceAck>() as u32,
                remote: frame.header.remote,
                id: FRAME_ACK,
                ..Header::default()
            },
            sequence: frame.sequence,
        };
        // SAFETY: The message moves the frame's send-once right.
        let sent = unsafe { mach_msg(&mut ack.header, SEND_MSG, ack.header.size, 0, 0, 0, 0) };
        assert_eq!(sent, 0);
        wakes.recv().unwrap();
        // The pointer goes on its own, inverting pixels black with white
        // beside them, once per change of image or visibility.
        let image = [0x00ff_ffff, 0, 0xff12_3456];
        let mut pointer = Pointer {
            pixels: &image,
            width: 3,
            height: 1,
            xor: true,
            hot: (1, 0),
            visible: true,
            shape: 1,
        };
        sender.pointer(0, &pointer);
        sender.pointer(0, &pointer);
        pointer.visible = false;
        sender.pointer(0, &pointer);
        pointer.visible = true;
        sender.pointer(0, &pointer);
        let pointer_message = |sequence, visible| {
            let message = receive(port).message;
            assert_eq!(
                (
                    message.header.id,
                    message.head,
                    message.sequence,
                    message.x,
                    message.primary
                ),
                (POINTER_MESSAGE, 0, sequence, 1, visible)
            );
            assert_eq!(
                first_pixels(message.surface.name),
                [0xff00_0000, 0xffff_ffff, 0xff12_3456]
            );
        };
        for (sequence, visible) in [(2, 1), (3, 0), (4, 1)] {
            pointer_message(sequence, visible);
        }
        // The manager forgets a removed head's pointer, which goes again,
        // unchanged, once the head shows again.
        sender.publish(0, None);
        let removed = receive(port).message;
        assert_eq!(
            (removed.header.id, removed.head, removed.sequence),
            (HEAD_REMOVED, 0, 5)
        );
        sender.pointer(0, &pointer);
        sender.damage(0, 0, 0, 0, 0);
        sender.publish(0, Some(&picture));
        let shown = receive(port).message;
        assert_eq!((shown.header.id, shown.sequence), (FRAME_MESSAGE, 6));
        sender.pointer(0, &pointer);
        pointer_message(7, 1);
        drop(sender);
        // SAFETY: The registration and the receive right are this test's.
        unsafe {
            bootstrap_register(bootstrap_port, name.as_ptr(), 0);
            mach_port_mod_refs(mach_task_self_, port, RIGHT_RECEIVE, -1);
        }
    }
}
