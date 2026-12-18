//! WinUSB keeps the device configured. A single interface gives the guest
//! the whole device without handing it another driver's endpoints.
use crate::device::usb::{
    IN, Setup, Speed,
    passthrough::{Answer, Done, Failure, Gone, Host},
};
use std::{
    cell::UnsafeCell,
    fs::File,
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_Device_Interface_PropertyW, CM_NOTIFY_ACTION,
            CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE,
            CM_NOTIFY_ACTION_DEVICEREMOVEPENDING, CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER,
            CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification,
            CM_Unregister_Notification, CR_SUCCESS, HCMNOTIFICATION,
        },
        Properties::DEVPKEY_DeviceInterface_Enabled,
        Usb::{self, *},
    },
    Foundation::{
        ERROR_DEVICE_NOT_CONNECTED, ERROR_GEN_FAILURE, ERROR_IO_PENDING, ERROR_NO_SUCH_DEVICE,
    },
    Storage::FileSystem::FILE_FLAG_OVERLAPPED,
    System::{
        IO::{CancelIoEx, OVERLAPPED},
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

type Job = Box<dyn FnOnce(&mut Device) + Send>;

pub struct Accessory {
    speed: Speed,
    wake: Arc<OwnedHandle>,
    jobs: mpsc::Sender<Option<Job>>,
    worker: Option<JoinHandle<()>>,
}

struct Device {
    removal: Removal,
    file: File,
    usb: WINUSB_INTERFACE_HANDLE,
    configuration: u8,
    interface: u8,
    pending: Vec<Transfer>,
    gone: Option<Gone>,
}

struct Transfer {
    address: u8,
    event: OwnedHandle,
    io: Box<UnsafeCell<OVERLAPPED>>,
    data: Vec<u8>,
    done: Done,
}

fn event(manual: bool) -> io::Result<OwnedHandle> {
    // SAFETY: A successful call returns a fresh unnamed event.
    let raw = unsafe { CreateEventW(ptr::null(), manual.into(), 0, ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Only this handle closes the event.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

// A device can reconnect at the same path before a poll notices it left.
struct Removal {
    signal: OwnedHandle,
    registration: HCMNOTIFICATION,
}

impl Removal {
    fn watch(file: &File) -> io::Result<Self> {
        unsafe extern "system" fn notify(
            _: HCMNOTIFICATION,
            signal: *const core::ffi::c_void,
            action: CM_NOTIFY_ACTION,
            _: *const CM_NOTIFY_EVENT_DATA,
            _: u32,
        ) -> u32 {
            if matches!(
                action,
                CM_NOTIFY_ACTION_DEVICEQUERYREMOVE
                    | CM_NOTIFY_ACTION_DEVICEREMOVEPENDING
                    | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE
            ) {
                // SAFETY: Unregistration waits for this callback before the event closes.
                unsafe { SetEvent(signal.cast_mut()) };
            }
            0
        }
        let signal = event(true)?;
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
            ..Default::default()
        };
        filter.u.DeviceHandle.hTarget = file.as_raw_handle();
        let mut registration = ptr::null_mut();
        // SAFETY: Both handles remain open until the registration is dropped.
        let status = unsafe {
            CM_Register_Notification(
                &filter,
                signal.as_raw_handle(),
                Some(notify),
                &mut registration,
            )
        };
        if status != CR_SUCCESS {
            return Err(io::Error::other(format!(
                "Cannot watch for USB removal ({status})."
            )));
        }
        Ok(Self {
            signal,
            registration,
        })
    }
}

impl Drop for Removal {
    fn drop(&mut self) {
        // SAFETY: Only the owner unregisters, never the callback.
        unsafe { CM_Unregister_Notification(self.registration) };
    }
}

fn present(path: &[u16]) -> bool {
    let mut enabled = 0;
    // SAFETY: The terminated name and the Boolean property buffer live through the call.
    unsafe {
        CM_Get_Device_Interface_PropertyW(
            path.as_ptr(),
            &DEVPKEY_DeviceInterface_Enabled,
            &mut 0,
            &mut enabled,
            &mut 1,
            0,
        ) == CR_SUCCESS
            && enabled != 0
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn failure(error: io::Error) -> Failure {
    match error.raw_os_error().map(|e| e as u32) {
        Some(ERROR_DEVICE_NOT_CONNECTED | ERROR_NO_SUCH_DEVICE) => Failure::Gone,
        Some(ERROR_GEN_FAILURE) => Failure::Stall,
        _ => Failure::Error,
    }
}

impl Accessory {
    pub fn open(representation: &[u8]) -> Result<Arc<Self>, String> {
        let path = std::str::from_utf8(representation).map_err(|e| e.to_string())?;
        let name: Vec<_> = path.encode_utf16().chain([0]).collect();
        if !path
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"\\?\USB#"))
            || path.contains('\0')
            || !present(&name)
        {
            return Err("Expected an active USB device interface.".into());
        }
        let mut device =
            Device::open(path).map_err(|e| format!("Opening the WinUSB device: {e}"))?;
        let speed = device
            .inspect()
            .map_err(|e| format!("Reading the WinUSB device: {e}"))?;
        let wake = Arc::new(event(false).map_err(|e| e.to_string())?);
        let signal = Arc::clone(&wake);
        let (jobs, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("winusb".into())
            .spawn(move || device.run(receiver, &signal))
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            speed,
            wake,
            jobs,
            worker: Some(worker),
        }))
    }

    fn send(&self, job: Option<Job>) {
        if self.jobs.send(job).is_ok() {
            // SAFETY: The event lives until the worker has stopped.
            unsafe { SetEvent(self.wake.as_raw_handle()) };
        }
    }

    fn run(&self, job: impl FnOnce(&mut Device) + Send + 'static) {
        self.send(Some(Box::new(job)));
    }
}

impl Drop for Accessory {
    fn drop(&mut self) {
        self.send(None);
        if let Some(worker) = self.worker.take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

// SAFETY: The worker takes sole ownership before any transfer starts.
unsafe impl Send for Device {}

impl Device {
    fn open(path: &str) -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)?;
        let removal = Removal::watch(&file)?;
        let mut usb = ptr::null_mut();
        // SAFETY: The file outlives the interface WinUSB opens on it.
        check(unsafe { WinUsb_Initialize(file.as_raw_handle(), &mut usb) })?;
        Ok(Self {
            removal,
            file,
            usb,
            configuration: 0,
            interface: 0,
            pending: Vec::new(),
            gone: None,
        })
    }

    fn inspect(&mut self) -> io::Result<Speed> {
        let mut device = USB_DEVICE_DESCRIPTOR::default();
        let mut config = USB_CONFIGURATION_DESCRIPTOR::default();
        let mut interface = USB_INTERFACE_DESCRIPTOR::default();
        let mut speed = 0u8;
        // SAFETY: Each descriptor has its requested size and the speed fits one byte.
        unsafe {
            for (kind, buffer, size) in [
                (
                    USB_DEVICE_DESCRIPTOR_TYPE,
                    (&raw mut device).cast(),
                    size_of_val(&device),
                ),
                (
                    USB_CONFIGURATION_DESCRIPTOR_TYPE,
                    (&raw mut config).cast(),
                    size_of_val(&config),
                ),
            ] {
                let mut read = 0;
                check(WinUsb_GetDescriptor(
                    self.usb,
                    kind as u8,
                    0,
                    0,
                    buffer,
                    size as u32,
                    &mut read,
                ))?;
                if read as usize != size {
                    return Err(io::Error::other("Incomplete USB descriptor."));
                }
            }
            check(WinUsb_QueryInterfaceSettings(self.usb, 0, &mut interface))?;
            check(WinUsb_QueryDeviceInformation(
                self.usb,
                DEVICE_SPEED,
                &mut 1,
                (&raw mut speed).cast(),
            ))?;
        }
        if device.bNumConfigurations != 1
            || config.bNumInterfaces != 1
            || config.bConfigurationValue == 0
        {
            return Err(io::Error::other(
                "WinUSB passthrough requires a single configuration and interface.",
            ));
        }
        self.configuration = config.bConfigurationValue;
        self.interface = interface.bInterfaceNumber;
        match u32::from(speed) {
            Usb::LowSpeed => Ok(Speed::Low),
            Usb::FullSpeed => Ok(Speed::Full),
            // WinUSB reports both high and SuperSpeed as HighSpeed.
            Usb::HighSpeed if device.bcdUSB >= 0x0300 && device.bMaxPacketSize0 == 9 => {
                Ok(Speed::Super)
            }
            Usb::HighSpeed => Ok(Speed::High),
            _ => Err(io::Error::other("Unsupported WinUSB device speed.")),
        }
    }

    fn run(&mut self, jobs: mpsc::Receiver<Option<Job>>, wake: &OwnedHandle) {
        let mut events = Vec::new();
        loop {
            events.clear();
            events.push(wake.as_raw_handle());
            events.extend(self.pending.iter().map(|op| op.event.as_raw_handle()));
            if self.gone.is_some() {
                events.push(self.removal.signal.as_raw_handle());
            }
            // SAFETY: Both signals and at most one event per endpoint stay open while waiting.
            let ready = unsafe {
                WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, INFINITE)
            };
            match ready as usize {
                0 => {
                    for job in jobs.try_iter() {
                        let Some(job) = job else { return };
                        job(self);
                    }
                }
                n if n <= self.pending.len() => self.finish(n - 1, false),
                n if n < events.len() => self.gone.take().unwrap()(),
                _ => {
                    if let Some(gone) = self.gone.take() {
                        gone();
                    }
                    return;
                }
            }
        }
    }

    fn start(&mut self, address: u8, setup: Option<Setup>, mut data: Vec<u8>, done: Done) {
        if self.pending.iter().any(|op| op.address == address) {
            return done(Err(Failure::Error));
        }
        let Ok(event) = event(true) else {
            return done(Err(Failure::Error));
        };
        let io = Box::new(UnsafeCell::new(OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        }));
        let mut moved = 0;
        let buffer = data.as_mut_ptr();
        let Ok(len) = u32::try_from(data.len()) else {
            return done(Err(Failure::Error));
        };
        // SAFETY: The boxed operation and payload stay allocated until completion, including on abort.
        let started = unsafe {
            match setup {
                Some(setup) => {
                    let packet = WINUSB_SETUP_PACKET {
                        RequestType: setup.request_type,
                        Request: setup.request,
                        Value: setup.value,
                        Index: setup.index,
                        Length: setup.length,
                    };
                    WinUsb_ControlTransfer(self.usb, packet, buffer, len, &mut moved, io.get())
                }
                None if address & IN != 0 => {
                    WinUsb_ReadPipe(self.usb, address, buffer, len, &mut moved, io.get())
                }
                None => WinUsb_WritePipe(self.usb, address, buffer, len, &mut moved, io.get()),
            }
        };
        match check(started) {
            Ok(()) => {
                data.truncate(moved as usize);
                done(Ok(data));
            }
            Err(error) if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) => {
                self.pending.push(Transfer {
                    address,
                    event,
                    io,
                    data,
                    done,
                });
            }
            Err(error) => done(Err(failure(error))),
        }
    }

    fn finish(&mut self, index: usize, cancel: bool) {
        let mut transfer = self.pending.swap_remove(index);
        let mut moved = 0;
        // SAFETY: Even cancelled I/O must finish before its buffers can drop.
        let result = unsafe {
            if cancel {
                CancelIoEx(self.file.as_raw_handle(), transfer.io.get());
            }
            WinUsb_GetOverlappedResult(self.usb, transfer.io.get(), &mut moved, 1)
        };
        (transfer.done)(check(result).map_err(failure).map(|()| {
            transfer.data.truncate(moved as usize);
            transfer.data
        }));
    }

    fn cancel_all(&mut self) {
        while !self.pending.is_empty() {
            self.finish(0, true);
        }
    }

    fn select(&mut self, interface: u8, alternate: u8) -> Answer {
        if interface != self.interface {
            return Err(Failure::Stall);
        }
        self.cancel_all();
        // SAFETY: Only the worker changes settings on the live interface.
        check(unsafe { WinUsb_SetCurrentAlternateSetting(self.usb, alternate) })
            .map_err(failure)?;
        Ok(Vec::new())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.cancel_all();
        // SAFETY: All transfers have ended and the file is still open.
        unsafe { WinUsb_Free(self.usb) };
    }
}

impl Host for Accessory {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn control(&self, setup: Setup, data: Vec<u8>, done: Done) {
        self.run(move |device| {
            if data.len() != usize::from(setup.length) || data.len() > 4096 {
                return done(Err(Failure::Stall));
            }
            device.start(0, Some(setup), data, done);
        });
    }

    fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        self.run(move |device| device.start(address, None, data, done));
    }

    fn configure(&self, value: u8, done: Done) {
        self.run(move |device| {
            done(if value == 0 {
                device.cancel_all();
                Ok(Vec::new())
            } else if value == device.configuration {
                device.select(device.interface, 0)
            } else {
                Err(Failure::Stall)
            });
        });
    }

    fn select(&self, interface: u8, alternate: u8, done: Done) {
        self.run(move |device| done(device.select(interface, alternate)));
    }

    fn clear_halt(&self, address: u8, done: Done) {
        self.run(move |device| {
            // SAFETY: The interface lives through the reset.
            let result = unsafe { WinUsb_ResetPipe(device.usb, address) };
            done(check(result).map_err(failure).map(|()| Vec::new()));
        });
    }

    fn abort(&self, address: u8) {
        self.run(move |device| {
            if let Some(index) = device.pending.iter().position(|op| op.address == address) {
                device.finish(index, true);
            }
        });
    }

    fn watch(&self, gone: Gone) {
        self.run(move |device| device.gone = Some(gone));
    }
}
