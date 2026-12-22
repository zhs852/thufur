//! The accessory: opening it from its XPC representation, its default pipe
//! through `IOUSBHostDevice`, selecting its configuration, and the
//! passthrough device's `Host` calls, which run on its worker.
use super::{
    NOT_READY, SUCCESS, UNDERRUN, failure,
    iokit::{IORegistryEntryCreateCFProperty, IOReturn, IoObject},
    iousblib::Interfaces,
    removal::Removal,
    worker::Worker,
};
use crate::device::usb::{
    Run, Setup, Speed,
    passthrough::{Answer, Done, Failure, Gone, Host, Moved},
};
use block2::RcBlock;
use objc2::{
    Encode, Encoding, RefEncode, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject},
};
use objc2_core_foundation::{CFNumber, CFRetained, CFRunLoop, CFString};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

/// How long a just-attached device may answer its default pipe with
/// `kIOReturnNotReady`, and how often it is asked again meanwhile.
const NOT_READY_FOR: Duration = Duration::from_secs(2);
const NOT_READY_RETRY: Duration = Duration::from_millis(50);
/// A request on the default pipe that takes longer fails.
const CONTROL_TIMEOUT: f64 = 5.0;
/// How long opening the accessory may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

const ACCESSORY_ACCESS: &CStr =
    c"/System/Library/Frameworks/AccessoryAccess.framework/AccessoryAccess";

unsafe extern "C" {
    fn xpc_data_create(bytes: *const c_void, length: usize) -> *mut AnyObject;
}

/// `IOUSBDeviceRequest`, which the default pipe takes by value.
#[repr(C)]
#[derive(Clone, Copy)]
struct DeviceRequest {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
}

// SAFETY: the layout and name of IOUSBHost's `IOUSBDeviceRequest`.
unsafe impl Encode for DeviceRequest {
    const ENCODING: Encoding = Encoding::Struct(
        "IOUSBDeviceRequest",
        &[
            u8::ENCODING,
            u8::ENCODING,
            u16::ENCODING,
            u16::ENCODING,
            u16::ENCODING,
        ],
    );
}

/// `IOUSBConfigurationDescriptor`, read through the device's pointer.
#[repr(C, packed)]
struct ConfigurationDescriptor {
    _length: u8,
    _kind: u8,
    _total_length: u16,
    interfaces: u8,
    _value: u8,
    _name: u8,
    _attributes: u8,
    _power: u8,
}

// SAFETY: the layout and name of `IOUSBConfigurationDescriptor`.
unsafe impl Encode for ConfigurationDescriptor {
    const ENCODING: Encoding = Encoding::Struct(
        "IOUSBConfigurationDescriptor",
        &[
            u8::ENCODING,
            u8::ENCODING,
            u16::ENCODING,
            u8::ENCODING,
            u8::ENCODING,
            u8::ENCODING,
            u8::ENCODING,
            u8::ENCODING,
        ],
    );
}

// SAFETY: a pointer to the struct above.
unsafe impl RefEncode for ConfigurationDescriptor {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING);
}

/// An Objective-C object used from the device's threads.
#[derive(Clone)]
struct Object(Retained<AnyObject>);

impl Object {
    fn get(&self) -> &AnyObject {
        &self.0
    }
}

// SAFETY: AccessoryAccess declares its accessories sendable, and IOUSBHost
// objects take calls from any thread.
unsafe impl Send for Object {}
// SAFETY: as above.
unsafe impl Sync for Object {}

/// An `NSError`'s code, which IOUSBHost and AccessoryAccess errors carry,
/// and its description.
fn describe(error: *mut AnyObject) -> (isize, String) {
    if error.is_null() {
        return (0, "unknown error".into());
    }
    // SAFETY: `error` is an `NSError` the framework returned, and its
    // description a live `NSString` for the copy.
    unsafe {
        let code: isize = msg_send![error, code];
        let description: *mut AnyObject = msg_send![error, localizedDescription];
        let text: *const c_char = msg_send![description, UTF8String];
        let text = if text.is_null() {
            String::new()
        } else {
            CStr::from_ptr(text).to_string_lossy().into_owned()
        };
        (code, text)
    }
}

/// AccessoryAccess's accessory class, on a system that has it.
fn accessory_class() -> Result<&'static AnyClass, String> {
    static LOADED: OnceLock<bool> = OnceLock::new();
    // SAFETY: loading a system framework, which stays loaded.
    let loaded = *LOADED.get_or_init(|| unsafe {
        !libc::dlopen(ACCESSORY_ACCESS.as_ptr(), libc::RTLD_NOW).is_null()
    });
    loaded
        .then(|| AnyClass::get(c"AAUSBAccessory"))
        .flatten()
        .ok_or_else(|| {
            "USB devices can be given to a virtual machine on macOS 27 and later.".into()
        })
}

pub struct Accessory {
    accessory: Object,
    /// The open device, which the worker's thread replaces when it opens
    /// the accessory again.
    device: Arc<Mutex<Object>>,
    speed: Speed,
    worker: Arc<Worker>,
    interfaces: Arc<Mutex<Interfaces>>,
    removal: Arc<Mutex<Option<Removal>>>,
}

impl Accessory {
    /// Opens the accessory whose XPC representation the app sent, for this
    /// process alone.
    pub fn open(representation: &[u8]) -> Result<Arc<Self>, String> {
        let class = accessory_class()?;
        // SAFETY: `xpc_data_create` copies the bytes and returns an object
        // this function owns.
        let xpc = unsafe {
            Retained::from_raw(xpc_data_create(
                representation.as_ptr().cast(),
                representation.len(),
            ))
        }
        .ok_or("The device's description is empty.")?;
        // SAFETY: AccessoryAccess's initializer with the XPC data it made.
        let accessory: Option<Retained<AnyObject>> = unsafe {
            let allocated: Allocated<AnyObject> = msg_send![class, alloc];
            msg_send![allocated, initWithXPCRepresentation: &*xpc]
        };
        let accessory = Object(accessory.ok_or("The device's description is not valid.")?);
        let device = open_device(&accessory)?;
        // SAFETY: a property of the open device.
        let service: IoObject = unsafe { msg_send![device.get(), ioService] };
        Ok(Arc::new(Self {
            accessory,
            device: Arc::new(Mutex::new(device)),
            speed: speed(service),
            worker: Arc::new(Worker::start()?),
            interfaces: Arc::default(),
            removal: Arc::default(),
        }))
    }
}

/// Closes `accessory`, waiting for it a while.
fn close_device(accessory: &Object) {
    let (sender, receiver) = mpsc::channel();
    let closed = RcBlock::new(move |_: *mut AnyObject| {
        let _ = sender.send(());
    });
    // SAFETY: closing the accessory; the framework copies the block.
    unsafe {
        let _: () = msg_send![accessory.get(), closeWithCompletionHandler: &*closed];
    }
    let _ = receiver.recv_timeout(OPEN_TIMEOUT);
}

/// Opens `accessory` to its device for this process alone.
fn open_device(accessory: &Object) -> Result<Object, String> {
    let (sender, receiver) = mpsc::channel();
    let opened = RcBlock::new(move |device: *mut AnyObject, error: *mut AnyObject| {
        // SAFETY: the framework passes a live device or none.
        let device = unsafe { Retained::retain(device) }.map(Object);
        let _ = sender.send(device.ok_or_else(|| describe(error).1));
    });
    // SAFETY: opening with the default queue, and a block the framework
    // copies.
    unsafe {
        let queue: Option<&AnyObject> = None;
        let _: () = msg_send![
            accessory.get(),
            openWithServiceQueue: queue,
            completionHandler: &*opened
        ];
    }
    receiver
        .recv_timeout(OPEN_TIMEOUT)
        .map_err(|_| "Opening the device took too long.".to_string())?
        .map_err(|error| format!("The device cannot be opened: {error}"))
}

fn speed(service: IoObject) -> Speed {
    let key = CFString::from_static_str("Device Speed");
    // SAFETY: reading a property of a live service, owned by the result.
    let value = unsafe { IORegistryEntryCreateCFProperty(service, &key, ptr::null(), 0) }
        // SAFETY: a "Create" call's result belongs to the caller.
        .map(|value| unsafe { CFRetained::from_raw(value) });
    let value = value
        .and_then(|value| value.downcast::<CFNumber>().ok())
        .and_then(|number| number.as_i32());
    // kUSBDeviceSpeedLow through kUSBDeviceSpeedSuper and above.
    match value {
        Some(0) => Speed::Low,
        Some(1) => Speed::Full,
        Some(2) => Speed::High,
        Some(_) => Speed::Super,
        None => Speed::High,
    }
}

/// Starts a request on the default pipe, again while a just-attached device
/// answers that it is not ready, until `deadline`.
fn request(device: Object, setup: Setup, mut data: Vec<u8>, deadline: Instant, done: Done) {
    // The device may move as many bytes as the request names, whatever
    // room the guest's transfer gave.
    data.resize(usize::from(setup.length), 0);
    let header = DeviceRequest {
        request_type: setup.request_type,
        request: setup.request,
        value: setup.value,
        index: setup.index,
        length: setup.length,
    };
    // SAFETY: Foundation's mutable data, holding the data stage.
    let buffer: Option<Retained<AnyObject>> = (setup.length > 0).then(|| unsafe {
        let class = objc2::class!(NSMutableData);
        msg_send![class, dataWithBytes: data.as_ptr().cast::<c_void>(), length: data.len()]
    });
    let buffer = buffer.map(Object);
    let finish = {
        let (device, buffer) = (device.clone(), buffer.clone());
        move |status: IOReturn, length: usize, done: Done| {
            if status == NOT_READY && Instant::now() < deadline {
                thread::sleep(NOT_READY_RETRY);
                return request(device, setup, data, deadline, done);
            }
            done(match status {
                SUCCESS | UNDERRUN if setup.is_in() => {
                    let mut reply = vec![0; length.min(data.len())];
                    if let Some(buffer) = &buffer {
                        // SAFETY: the buffer holds `data.len()` bytes.
                        unsafe {
                            let bytes: *const c_void = msg_send![buffer.get(), bytes];
                            ptr::copy_nonoverlapping(bytes.cast(), reply.as_mut_ptr(), reply.len());
                        }
                    }
                    Ok(reply)
                }
                SUCCESS | UNDERRUN => Ok(data[..length.min(data.len())].to_vec()),
                status => Err(failure(status)),
            });
        }
    };
    let pending = Arc::new(Mutex::new(Some((finish, done))));
    let handler = {
        let pending = Arc::clone(&pending);
        RcBlock::new(move |status: IOReturn, length: usize| {
            if let Some((finish, done)) = pending.lock().unwrap().take() {
                finish(status, length, done);
            }
        })
    };
    let mut error: *mut AnyObject = ptr::null_mut();
    // SAFETY: the device's request call with its own types; the framework
    // copies the block and keeps the buffer.
    let queued: bool = unsafe {
        msg_send![
            device.get(),
            enqueueDeviceRequest: header,
            data: buffer.as_ref().map(Object::get),
            completionTimeout: CONTROL_TIMEOUT,
            error: &mut error,
            completionHandler: &*handler
        ]
    };
    if !queued && let Some((finish, done)) = pending.lock().unwrap().take() {
        finish(describe(error).0 as IOReturn, 0, done);
    }
}

/// Selects configuration `value` of the device open in `slot` with no
/// driver of the host's matching its interfaces, and opens them with their
/// completions on `run_loop`. A failure is reported, since the guest sees
/// only that its request failed.
fn configure(
    accessory: &Object,
    slot: &Mutex<Object>,
    run_loop: &CFRunLoop,
    interfaces: &Mutex<Interfaces>,
    value: u8,
) -> Answer {
    let failed = |what: &str| {
        crate::report::warning(
            crate::report::Source::Vmm,
            format!("A USB device's configuration {value}: {what}"),
        );
    };
    *interfaces.lock().unwrap() = Interfaces::default();
    let device = slot.lock().unwrap().clone();
    let device = match select_configuration(&device, value) {
        // The accessory's first open cannot change the configuration of a
        // device the Mac left unconfigured, such as a vendor-class
        // bootloader, and answers that it is not ready however late it is
        // asked; opening the accessory again lifts that.
        Err((NOT_READY, _)) => {
            close_device(accessory);
            let reopened = match open_device(accessory) {
                Ok(reopened) => reopened,
                Err(error) => {
                    failed(&error);
                    return Err(Failure::Gone);
                }
            };
            *slot.lock().unwrap() = reopened.clone();
            select_configuration(&reopened, value).map(|()| reopened)
        }
        selected => selected.map(|()| device),
    };
    let device = match device {
        Ok(device) => device,
        Err((code, text)) => {
            failed(&format!("{text} ({code:#x})"));
            return Err(failure(code));
        }
    };
    if value == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: the device's current configuration descriptor, read while
    // the configuration stays.
    let count = unsafe {
        let descriptor: *const ConfigurationDescriptor =
            msg_send![device.get(), configurationDescriptor];
        descriptor
            .as_ref()
            .map_or(0, |descriptor| usize::from(descriptor.interfaces))
    };
    // SAFETY: a property of the open device.
    let service: IoObject = unsafe { msg_send![device.get(), ioService] };
    match Interfaces::open(service, count, run_loop) {
        Ok(opened) => {
            *interfaces.lock().unwrap() = opened;
            Ok(Vec::new())
        }
        Err(error) => {
            failed(&format!("an interface: {error}"));
            Err(Failure::Error)
        }
    }
}

fn select_configuration(device: &Object, value: u8) -> Result<(), (IOReturn, String)> {
    let mut error: *mut AnyObject = ptr::null_mut();
    // SAFETY: the device's configuration call.
    let configured: bool = unsafe {
        msg_send![
            device.get(),
            configureWithValue: usize::from(value),
            matchInterfaces: false,
            error: &mut error
        ]
    };
    if configured {
        return Ok(());
    }
    let (code, text) = describe(error);
    Err((code as IOReturn, text))
}

impl Host for Accessory {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn control(&self, setup: Setup, data: Vec<u8>, done: Done) {
        let slot = Arc::clone(&self.device);
        self.worker.run(move || {
            let device = slot.lock().unwrap().clone();
            request(device, setup, data, Instant::now() + NOT_READY_FOR, done);
        });
    }

    fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        let interfaces = Arc::clone(&self.interfaces);
        self.worker
            .run(move || interfaces.lock().unwrap().transfer(address, data, done));
    }

    fn queue(&self, address: u8, run: Run, moved: Moved) {
        let interfaces = Arc::clone(&self.interfaces);
        self.worker
            .run(move || interfaces.lock().unwrap().queue(address, run, moved));
    }

    fn configure(&self, value: u8, done: Done) {
        let (accessory, slot) = (self.accessory.clone(), Arc::clone(&self.device));
        let (worker, interfaces) = (Arc::clone(&self.worker), Arc::clone(&self.interfaces));
        self.worker.run(move || {
            done(configure(
                &accessory,
                &slot,
                worker.run_loop(),
                &interfaces,
                value,
            ));
        });
    }

    fn select(&self, number: u8, alternate: u8, done: Done) {
        let interfaces = Arc::clone(&self.interfaces);
        self.worker
            .run(move || done(interfaces.lock().unwrap().select(number, alternate)));
    }

    fn clear_halt(&self, address: u8, done: Done) {
        let interfaces = Arc::clone(&self.interfaces);
        self.worker
            .run(move || done(interfaces.lock().unwrap().clear_halt(address)));
    }

    fn watch(&self, gone: Gone) {
        let (slot, worker) = (Arc::clone(&self.device), Arc::clone(&self.worker));
        let removal = Arc::clone(&self.removal);
        self.worker.run(move || {
            let device = slot.lock().unwrap().clone();
            // SAFETY: a property of the open device.
            let service: IoObject = unsafe { msg_send![device.get(), ioService] };
            match Removal::start(service, worker.run_loop(), gone) {
                Ok(watch) => *removal.lock().unwrap() = Some(watch),
                Err(error) => crate::report::warning(
                    crate::report::Source::Vmm,
                    format!("A USB device's removal: {error}"),
                ),
            }
        });
    }

    fn abort(&self, address: u8) {
        let (slot, interfaces) = (Arc::clone(&self.device), Arc::clone(&self.interfaces));
        self.worker.run(move || {
            let device = slot.lock().unwrap().clone();
            if address == 0 {
                let mut error: *mut AnyObject = ptr::null_mut();
                // SAFETY: the device's abort, not waiting for the requests.
                let _: bool = unsafe {
                    msg_send![device.get(), abortDeviceRequestsWithOption: 0usize, error: &mut error]
                };
                return;
            }
            interfaces.lock().unwrap().abort(address);
        });
    }
}

/// Closes the interfaces and the accessory on the worker's thread, then
/// ends it, waiting for neither.
impl Drop for Accessory {
    fn drop(&mut self) {
        let (accessory, interfaces, worker) = (
            self.accessory.clone(),
            Arc::clone(&self.interfaces),
            Arc::clone(&self.worker),
        );
        let removal = Arc::clone(&self.removal);
        self.worker.run(move || {
            *removal.lock().unwrap() = None;
            *interfaces.lock().unwrap() = Interfaces::default();
            let closed = RcBlock::new(move |_: *mut AnyObject| worker.stop());
            // SAFETY: closing the accessory; the framework copies the block.
            unsafe {
                let _: () = msg_send![accessory.get(), closeWithCompletionHandler: &*closed];
            }
        });
    }
}
