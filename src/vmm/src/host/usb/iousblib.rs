//! The configuration's interfaces through the legacy IOUSBLib
//! (`IOUSBInterfaceInterface942`), whose calls stay inside this module:
//! the rest of the device sees interfaces by number and endpoints by
//! address. Only the device's run-loop thread uses them.
use super::{
    NOT_READY, SUCCESS, UNDERRUN, failure,
    iokit::{
        IOCreatePlugInInterfaceForService, IOIteratorNext, IOObjectConformsTo, IOObjectRelease,
        IORegistryEntryGetChildIterator, IOReturn, IoObject,
    },
};
use crate::device::usb::{
    IN, Packet, Run,
    passthrough::{Answer, Done, Failure, Moved},
};
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFUUID, CFUUIDBytes, kCFRunLoopDefaultMode,
};
use std::{
    ffi::c_void,
    ptr, thread,
    time::{Duration, Instant},
};

/// How long a new configuration's interfaces may take to appear.
const INTERFACES_TIMEOUT: Duration = Duration::from_secs(2);

/// `kIOUSBInterfaceUserClientTypeID`.
const INTERFACE_USER_CLIENT: [u8; 16] = [
    0x2d, 0x97, 0x86, 0xc6, 0x9e, 0xf3, 0x11, 0xd4, 0xad, 0x51, 0x00, 0x0a, 0x27, 0x05, 0x28, 0x61,
];
/// `kIOCFPlugInInterfaceID`.
const PLUG_IN_INTERFACE: [u8; 16] = [
    0xc2, 0x44, 0xe8, 0x58, 0x10, 0x9c, 0x11, 0xd4, 0x91, 0xd4, 0x00, 0x50, 0xe4, 0xc6, 0x42, 0x6f,
];
/// `kIOUSBInterfaceInterfaceID942`.
const INTERFACE_942: [u8; 16] = [
    0x87, 0x52, 0x66, 0x3b, 0xc0, 0x7b, 0x4b, 0xae, 0x95, 0x84, 0x22, 0x03, 0x2f, 0xab, 0x9c, 0x5a,
];

/// The IUnknown part of `IOCFPlugInInterface`.
#[repr(C)]
pub(super) struct PlugInVtbl {
    _reserved: *mut c_void,
    query_interface: unsafe extern "C" fn(*mut c_void, CFUUIDBytes, *mut *mut c_void) -> i32,
    _add_ref: unsafe extern "C" fn(*mut c_void) -> u32,
    release: unsafe extern "C" fn(*mut c_void) -> u32,
}

type Completion = unsafe extern "C" fn(*mut c_void, IOReturn, *mut c_void);

/// Starts packets on a pipe from a bus frame, or 0 for the next free one.
type StartIsochronous = unsafe extern "C" fn(
    *mut c_void,
    u8,
    *mut c_void,
    u64,
    u32,
    *mut Frame,
    Completion,
    *mut c_void,
) -> IOReturn;

/// `IOUSBIsocFrame`.
#[repr(C)]
struct Frame {
    status: IOReturn,
    requested: u16,
    moved: u16,
}

/// `IOUSBInterfaceInterface942` up to the last call used, other entries
/// kept as their pointers.
#[repr(C)]
struct InterfaceVtbl {
    _reserved: *mut c_void,
    _query_interface: usize,
    _add_ref: usize,
    release: unsafe extern "C" fn(*mut c_void) -> u32,
    create_async_event_source:
        unsafe extern "C" fn(*mut c_void, *mut *mut CFRunLoopSource) -> IOReturn,
    _async_port: [usize; 3],
    open: unsafe extern "C" fn(*mut c_void) -> IOReturn,
    close: unsafe extern "C" fn(*mut c_void) -> IOReturn,
    _class_to_configuration: [usize; 7],
    interface_number: unsafe extern "C" fn(*mut c_void, *mut u8) -> IOReturn,
    _alternate_setting: usize,
    endpoint_count: unsafe extern "C" fn(*mut c_void, *mut u8) -> IOReturn,
    _location_and_device: [usize; 2],
    set_alternate: unsafe extern "C" fn(*mut c_void, u8) -> IOReturn,
    _frame_and_control: [usize; 3],
    pipe_properties: unsafe extern "C" fn(
        *mut c_void,
        u8,
        *mut u8,
        *mut u8,
        *mut u8,
        *mut u16,
        *mut u8,
    ) -> IOReturn,
    _pipe_status: usize,
    abort_pipe: unsafe extern "C" fn(*mut c_void, u8) -> IOReturn,
    _reset_to_write: [usize; 4],
    read_pipe_async: unsafe extern "C" fn(
        *mut c_void,
        u8,
        *mut c_void,
        u32,
        Completion,
        *mut c_void,
    ) -> IOReturn,
    write_pipe_async: unsafe extern "C" fn(
        *mut c_void,
        u8,
        *mut c_void,
        u32,
        Completion,
        *mut c_void,
    ) -> IOReturn,
    read_isochronous: StartIsochronous,
    write_isochronous: StartIsochronous,
    _control_timeout_to_seize: [usize; 8],
    clear_pipe_stall_both_ends: unsafe extern "C" fn(*mut c_void, u8) -> IOReturn,
}

/// What an IOKit status means for a call that moves no bytes.
fn answer(status: IOReturn) -> Answer {
    match status {
        SUCCESS => Ok(Vec::new()),
        status => Err(failure(status)),
    }
}

struct Interface {
    com: *mut *mut InterfaceVtbl,
    /// Where its completions come, in the worker's run loop.
    source: Option<CFRetained<CFRunLoopSource>>,
    number: u8,
    /// By endpoint address, the pipe's reference.
    pipes: Vec<(u8, u8)>,
}

impl Interface {
    /// Opens the interface `service` for this process and has its
    /// completions run on `run_loop`.
    fn open(service: IoObject, run_loop: &CFRunLoop) -> Result<Self, String> {
        let uuid = |bytes: [u8; 16]| {
            let [
                b0,
                b1,
                b2,
                b3,
                b4,
                b5,
                b6,
                b7,
                b8,
                b9,
                b10,
                b11,
                b12,
                b13,
                b14,
                b15,
            ] = bytes;
            CFUUID::constant_uuid_with_bytes(
                None, b0, b1, b2, b3, b4, b5, b6, b7, b8, b9, b10, b11, b12, b13, b14, b15,
            )
            .expect("a constant UUID")
        };
        let mut plug_in: *mut *mut PlugInVtbl = ptr::null_mut();
        let mut score = 0;
        // SAFETY: `service` is a live interface service, and the out
        // pointers are valid.
        let status = unsafe {
            IOCreatePlugInInterfaceForService(
                service,
                &uuid(INTERFACE_USER_CLIENT),
                &uuid(PLUG_IN_INTERFACE),
                &mut plug_in,
                &mut score,
            )
        };
        if status != SUCCESS || plug_in.is_null() {
            return Err(format!("cannot reach the interface ({status:#x})"));
        }
        let mut com: *mut c_void = ptr::null_mut();
        // SAFETY: `plug_in` is the plug-in IOKit just made, released once
        // the interface it gives is taken.
        unsafe {
            ((**plug_in).query_interface)(
                plug_in.cast(),
                uuid(INTERFACE_942).uuid_bytes(),
                &mut com,
            );
            ((**plug_in).release)(plug_in.cast());
        }
        if com.is_null() {
            return Err("the interface lacks IOUSBLib's interface".into());
        }
        let mut interface = Self {
            com: com.cast(),
            source: None,
            number: 0,
            pipes: Vec::new(),
        };
        // SAFETY: the interface IOUSBLib just gave, which `interface` holds.
        let vtable = unsafe { &**interface.com };
        let this = interface.this();
        // SAFETY: calls on the live interface, with valid out pointers.
        let status = unsafe {
            match (vtable.open)(this) {
                SUCCESS => {}
                status => return Err(format!("cannot open the interface ({status:#x})")),
            }
            (vtable.interface_number)(this, &mut interface.number);
            let mut source: *mut CFRunLoopSource = ptr::null_mut();
            let status = (vtable.create_async_event_source)(this, &mut source);
            // A "Create" call's source belongs to the caller.
            interface.source = ptr::NonNull::new(source).map(|source| CFRetained::from_raw(source));
            run_loop.add_source(interface.source.as_deref(), kCFRunLoopDefaultMode);
            status
        };
        if status != SUCCESS {
            return Err(format!(
                "cannot take the interface's completions ({status:#x})"
            ));
        }
        interface.map_pipes();
        Ok(interface)
    }

    fn this(&self) -> *mut c_void {
        self.com.cast()
    }

    fn vtable(&self) -> &InterfaceVtbl {
        // SAFETY: the interface lives while `self` holds its reference.
        unsafe { &**self.com }
    }

    fn map_pipes(&mut self) {
        let (this, vtable) = (self.this(), self.vtable());
        let mut count = 0;
        // SAFETY: calls on the live interface, with valid out pointers.
        let pipes = unsafe {
            (vtable.endpoint_count)(this, &mut count);
            (1..=count)
                .filter_map(|pipe| {
                    let (mut direction, mut number, mut kind, mut size, mut interval) =
                        (0, 0, 0, 0, 0);
                    let status = (vtable.pipe_properties)(
                        this,
                        pipe,
                        &mut direction,
                        &mut number,
                        &mut kind,
                        &mut size,
                        &mut interval,
                    );
                    // kUSBIn is 1.
                    let address = number | if direction == 1 { IN } else { 0 };
                    (status == SUCCESS).then_some((address, pipe))
                })
                .collect()
        };
        self.pipes = pipes;
    }

    fn pipe(&self, address: u8) -> Option<u8> {
        self.pipes
            .iter()
            .find_map(|&(at, pipe)| (at == address).then_some(pipe))
    }

    fn select(&mut self, alternate: u8) -> Answer {
        // SAFETY: a call on the live interface.
        let status = unsafe { (self.vtable().set_alternate)(self.this(), alternate) };
        self.map_pipes();
        answer(status)
    }

    /// Starts a transfer on `pipe`, IN for an IN endpoint's `address`.
    fn start(&self, pipe: u8, address: u8, data: Vec<u8>, done: Done) {
        let vtable = self.vtable();
        let start = if address & IN != 0 {
            vtable.read_pipe_async
        } else {
            vtable.write_pipe_async
        };
        let length = data.len() as u32;
        let moving = Box::into_raw(Box::new(Moving { data, done }));
        // SAFETY: the buffer lives in `moving` until its completion takes it
        // back; a refused transfer gives it back now.
        unsafe {
            let buffer = (*moving).data.as_mut_ptr().cast();
            let status = start(self.this(), pipe, buffer, length, moved, moving.cast());
            if status != SUCCESS {
                let Moving { done, .. } = *Box::from_raw(moving);
                done(Err(failure(status)));
            }
        }
    }

    /// Starts `run` on the isochronous `pipe`, right after the runs before it.
    fn queue(&self, pipe: u8, address: u8, run: Run, done: Moved) {
        let vtable = self.vtable();
        let start = if address & IN != 0 {
            vtable.read_isochronous
        } else {
            vtable.write_isochronous
        };
        let frames = run.packets.iter().map(|packet| Frame {
            status: NOT_READY,
            requested: packet.length as u16,
            moved: 0,
        });
        let frames: Vec<_> = frames.collect();
        let count = frames.len() as u32;
        let moving = Box::into_raw(Box::new(MovingRun { run, frames, done }));
        // SAFETY: the buffer and the frames live in `moving` until its
        // completion takes it back; a refused run gives it back now.
        unsafe {
            let buffer = (*moving).run.data.as_mut_ptr().cast();
            let frames = (*moving).frames.as_mut_ptr();
            let status = start(
                self.this(),
                pipe,
                buffer,
                0,
                count,
                frames,
                run_moved,
                moving.cast(),
            );
            if status != SUCCESS {
                drop(Box::from_raw(moving));
                crate::report::warning(
                    crate::report::Source::Vmm,
                    format!("A USB device's isochronous transfer: {status:#x}"),
                );
            }
        }
    }

    /// Clears the halt of `pipe` at both ends.
    fn clear_halt(&self, pipe: u8) -> Answer {
        // SAFETY: a call on the live interface.
        answer(unsafe { (self.vtable().clear_pipe_stall_both_ends)(self.this(), pipe) })
    }

    /// Aborts the transfers on `pipe`, whose completions still run.
    fn abort(&self, pipe: u8) {
        // SAFETY: a call on the live interface.
        unsafe { (self.vtable().abort_pipe)(self.this(), pipe) };
    }
}

/// Dropped on the worker's thread, whose run loop has the source.
impl Drop for Interface {
    fn drop(&mut self) {
        if let (Some(source), Some(run_loop)) = (&self.source, CFRunLoop::current()) {
            // SAFETY: the default mode is a constant of CoreFoundation's.
            run_loop.remove_source(Some(source), unsafe { kCFRunLoopDefaultMode });
        }
        let (this, vtable) = (self.this(), self.vtable());
        // SAFETY: the interface's last use; its reference is released.
        unsafe {
            (vtable.close)(this);
            (vtable.release)(this);
        }
    }
}

/// A transfer IOUSBLib moves, handed back to its completion.
struct Moving {
    data: Vec<u8>,
    done: Done,
}

unsafe extern "C" fn moved(refcon: *mut c_void, status: IOReturn, length: *mut c_void) {
    // SAFETY: `refcon` is the `Moving` the transfer started with, which
    // IOUSBLib hands back once.
    let Moving { mut data, done } = *unsafe { Box::from_raw(refcon.cast::<Moving>()) };
    done(match status {
        SUCCESS | UNDERRUN => {
            data.truncate(length as usize);
            Ok(data)
        }
        status => Err(failure(status)),
    });
}

/// An isochronous run IOUSBLib moves, as [`Moving`].
struct MovingRun {
    run: Run,
    frames: Vec<Frame>,
    done: Moved,
}

unsafe extern "C" fn run_moved(refcon: *mut c_void, _: IOReturn, _: *mut c_void) {
    // SAFETY: `refcon` is the `MovingRun` the run started with, which
    // IOUSBLib hands back once.
    let MovingRun {
        mut run,
        frames,
        done,
    } = *unsafe { Box::from_raw(refcon.cast::<MovingRun>()) };
    for (Packet { length, moved }, frame) in run.packets.iter_mut().zip(frames) {
        let whole = matches!(frame.status, SUCCESS | UNDERRUN);
        *moved = whole.then_some(usize::from(frame.moved).min(*length));
    }
    done(run);
}

/// The interface services of `device`'s configuration, once there are
/// `count` of them, which appear some time after the configuration call.
fn interface_services(device: IoObject, count: usize) -> Result<Vec<IoObject>, String> {
    let deadline = Instant::now() + INTERFACES_TIMEOUT;
    loop {
        let mut services = Vec::new();
        let mut iterator = 0;
        // SAFETY: iterating the live device's children, each released by
        // the caller.
        unsafe {
            if IORegistryEntryGetChildIterator(device, c"IOService".as_ptr(), &mut iterator)
                == SUCCESS
            {
                loop {
                    let child = IOIteratorNext(iterator);
                    if child == 0 {
                        break;
                    }
                    if IOObjectConformsTo(child, c"IOUSBHostInterface".as_ptr()) != 0 {
                        services.push(child);
                    } else {
                        IOObjectRelease(child);
                    }
                }
                IOObjectRelease(iterator);
            }
        }
        if services.len() >= count {
            return Ok(services);
        }
        let found = services.len();
        for service in services {
            // SAFETY: a service the iterator returned.
            unsafe { IOObjectRelease(service) };
        }
        if Instant::now() >= deadline {
            return Err(format!("{found} of its {count} interfaces appeared"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The open interfaces of the device's configuration, which only the
/// worker's thread touches.
#[derive(Default)]
pub(super) struct Interfaces(Vec<Interface>);

// SAFETY: the interfaces are used on the worker's thread alone; the mutex
// around them only moves them there.
unsafe impl Send for Interfaces {}

impl Interfaces {
    /// Opens the `count` interfaces of the configuration of the device
    /// `service`, with their completions on `run_loop`.
    pub(super) fn open(
        service: IoObject,
        count: usize,
        run_loop: &CFRunLoop,
    ) -> Result<Self, String> {
        let services = interface_services(service, count)?;
        let opened: Vec<_> = services
            .iter()
            .map(|&service| Interface::open(service, run_loop))
            .collect();
        for service in services {
            // SAFETY: a service the iterator returned.
            unsafe { IOObjectRelease(service) };
        }
        opened.into_iter().collect::<Result<_, _>>().map(Self)
    }

    fn pipe(&self, address: u8) -> Option<(&Interface, u8)> {
        self.0
            .iter()
            .find_map(|interface| Some((interface, interface.pipe(address)?)))
    }

    /// Starts a transfer on the endpoint at `address`; one the
    /// configuration lacks stalls.
    pub(super) fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        match self.pipe(address) {
            Some((interface, pipe)) => interface.start(pipe, address, data, done),
            None => done(Err(Failure::Stall)),
        }
    }

    pub(super) fn queue(&self, address: u8, run: Run, done: Moved) {
        if let Some((interface, pipe)) = self.pipe(address) {
            interface.queue(pipe, address, run, done);
        }
    }

    pub(super) fn select(&mut self, number: u8, alternate: u8) -> Answer {
        match self
            .0
            .iter_mut()
            .find(|interface| interface.number == number)
        {
            Some(interface) => interface.select(alternate),
            None => Err(Failure::Stall),
        }
    }

    pub(super) fn clear_halt(&self, address: u8) -> Answer {
        match self.pipe(address) {
            Some((interface, pipe)) => interface.clear_halt(pipe),
            None => Err(Failure::Stall),
        }
    }

    pub(super) fn abort(&self, address: u8) {
        if let Some((interface, pipe)) = self.pipe(address) {
            interface.abort(pipe);
        }
    }
}
