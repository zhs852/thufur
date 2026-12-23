//! WinUSB keeps the device in its first configuration, so the guest sees a
//! device with that one alone. WinUSB must drive the whole device: a function
//! that Windows split off reaches only its own interfaces.
use crate::{
    device::usb::{
        GET_DESCRIPTOR, IN, Run, Setup, Speed,
        passthrough::{Answer, Done, Failure, Gone, Host, Moved},
    },
    report,
};
use std::{
    cell::UnsafeCell,
    collections::{BTreeMap, VecDeque},
    fs::File,
    io, mem,
    ops::Range,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, OwnedHandle},
    },
    ptr,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
use thufur_platform::{LocalStream, check, event};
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
        ERROR_DEVICE_NOT_CONNECTED, ERROR_GEN_FAILURE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
        ERROR_NO_MORE_ITEMS, ERROR_NO_SUCH_DEVICE,
    },
    Storage::FileSystem::FILE_FLAG_OVERLAPPED,
    System::{
        IO::{CancelIoEx, OVERLAPPED},
        Threading::{INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

const DEVICE: u16 = USB_DEVICE_DESCRIPTOR_TYPE as u16;
const CONFIGURATION: u16 = USB_CONFIGURATION_DESCRIPTOR_TYPE as u16;

type Job = Box<dyn FnOnce(&mut Device) + Send>;

pub struct Accessory {
    speed: Speed,
    wake: Arc<OwnedHandle>,
    jobs: mpsc::Sender<Option<Job>>,
    worker: Option<JoinHandle<()>>,
    /// Gives the device its own driver back once dropped.
    _loan: Option<LocalStream>,
}

struct Device {
    removal: Removal,
    file: File,
    /// The device's own handle first, which the others hang on.
    interfaces: Vec<Interface>,
    configuration: u8,
    speed: Speed,
    pending: Vec<Transfer>,
    /// By isochronous endpoint address.
    streams: BTreeMap<u8, Stream>,
    gone: Option<Gone>,
}

struct Interface {
    usb: WINUSB_INTERFACE_HANDLE,
    number: u8,
    /// Those of the current alternate setting.
    endpoints: Vec<WINUSB_PIPE_INFORMATION_EX>,
}

struct Transfer {
    usb: WINUSB_INTERFACE_HANDLE,
    address: u8,
    operation: Operation,
    data: Vec<u8>,
    done: Done,
}

/// The state of overlapped I/O, at its place on the heap until that ended.
struct Operation {
    event: OwnedHandle,
    io: Box<UnsafeCell<OVERLAPPED>>,
}

impl Operation {
    fn new() -> io::Result<Self> {
        let event = event(true)?;
        let io = Box::new(UnsafeCell::new(OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        }));
        Ok(Self { event, io })
    }

    /// Returns the bytes moved, after the end if `wait`.
    fn result(&self, usb: WINUSB_INTERFACE_HANDLE, wait: bool) -> io::Result<usize> {
        let mut moved = 0;
        // SAFETY: The interface and the operation are live.
        check(unsafe {
            WinUsb_GetOverlappedResult(usb, self.io.get(), &mut moved, i32::from(wait))
        })?;
        Ok(moved as usize)
    }

    fn moves(&self, usb: WINUSB_INTERFACE_HANDLE) -> bool {
        (self.result(usb, false))
            .is_err_and(|error| error.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32))
    }
}

#[derive(Default)]
struct Stream {
    /// Runs that end within a frame, which WinUSB moves only whole.
    held: Vec<(Run, Moved)>,
    moving: VecDeque<Batch>,
}

/// Runs that move together.
struct Batch {
    usb: WINUSB_INTERFACE_HANDLE,
    input: bool,
    runs: Vec<(Run, Moved)>,
    /// Room for the most each packet may move.
    buffer: Vec<u8>,
    registration: *mut core::ffi::c_void,
    /// What each packet of an input moved.
    packets: Vec<USBD_ISO_PACKET_DESCRIPTOR>,
    /// Each with the packets it moves. Empty output needs none.
    operations: Vec<(Operation, Range<usize>)>,
}

impl Batch {
    /// Starts moving `runs`, right after what still moves if `follows`.
    fn start(
        usb: WINUSB_INTERFACE_HANDLE,
        pipe: &WINUSB_PIPE_INFORMATION_EX,
        runs: Vec<(Run, Moved)>,
        follows: bool,
    ) -> io::Result<Self> {
        let room = pipe.MaximumBytesPerInterval as usize;
        let count = runs.iter().map(|(run, _)| run.packets.len()).sum();
        let mut batch = Self {
            usb,
            input: pipe.PipeId & IN != 0,
            runs,
            buffer: vec![0; room * count],
            registration: ptr::null_mut(),
            packets: vec![USBD_ISO_PACKET_DESCRIPTOR::default(); count],
            operations: Vec::new(),
        };
        let mut parts = Vec::new();
        if batch.input {
            parts.push((0..count, 0..batch.buffer.len()));
        } else {
            // WinUSB cuts an operation's data into full packets, so each
            // packet has its own.
            let mut rooms = batch.buffer.chunks_exact_mut(room).enumerate();
            for (run, _) in &batch.runs {
                let mut data = run.data.as_slice();
                for (packet, (index, target)) in run.packets.iter().zip(&mut rooms) {
                    let (bytes, rest) = data.split_at(packet.length);
                    data = rest;
                    let length = bytes.len().min(room);
                    target[..length].copy_from_slice(&bytes[..length]);
                    if length != 0 {
                        parts.push((index..index + 1, index * room..index * room + length));
                    }
                }
            }
        }
        // SAFETY: The buffer stays at its place on the heap until `drop`
        // unregisters it.
        check(unsafe {
            WinUsb_RegisterIsochBuffer(
                usb,
                pipe.PipeId,
                batch.buffer.as_mut_ptr(),
                batch.buffer.len() as u32,
                &mut batch.registration,
            )
        })?;
        for (packets, range) in parts {
            let follows = follows || !batch.operations.is_empty();
            batch.submit(packets, range, follows)?;
        }
        Ok(batch)
    }

    fn submit(
        &mut self,
        packets: Range<usize>,
        range: Range<usize>,
        follows: bool,
    ) -> io::Result<()> {
        let operation = Operation::new()?;
        let (offset, length) = (range.start as u32, range.len() as u32);
        let mut start = |follows| {
            // SAFETY: The buffer, the packets and the operation stay at their
            // places on the heap until the operation ended.
            let started = check(unsafe {
                if self.input {
                    WinUsb_ReadIsochPipeAsap(
                        self.registration,
                        offset,
                        length,
                        i32::from(follows),
                        self.packets.len() as u32,
                        self.packets.as_mut_ptr(),
                        operation.io.get(),
                    )
                } else {
                    WinUsb_WriteIsochPipeAsap(
                        self.registration,
                        offset,
                        length,
                        i32::from(follows),
                        operation.io.get(),
                    )
                }
            });
            match started {
                Err(error) if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) => Err(error),
                _ => Ok(()),
            }
        };
        // One that comes too late to follow the last starts the stream anew.
        match start(follows) {
            Err(_) if follows => start(false)?,
            started => started?,
        }
        self.operations.push((operation, packets));
        Ok(())
    }

    /// The operation that ends last, since a stream's end in order.
    fn last(&self) -> Option<&Operation> {
        self.operations.last().map(|(operation, _)| operation)
    }

    /// Gives the runs back with what their packets moved.
    fn finish(mut self) {
        let mut moved = vec![None; self.packets.len()];
        for (operation, packets) in mem::take(&mut self.operations) {
            if operation.result(self.usb, true).is_ok() {
                for index in packets {
                    let packet = &self.packets[index];
                    if packet.Status >= 0 {
                        moved[index] = Some(packet.Length as usize);
                    }
                }
            }
        }
        let room = self.buffer.len() / self.packets.len();
        let mut results = moved.into_iter().zip(self.buffer.chunks(room));
        for (mut run, done) in mem::take(&mut self.runs) {
            let mut data = run.data.as_mut_slice();
            for (packet, (moved, bytes)) in run.packets.iter_mut().zip(&mut results) {
                let (target, rest) = data.split_at_mut(packet.length);
                data = rest;
                if !self.input {
                    packet.moved = (moved.is_some() || packet.length == 0).then_some(packet.length);
                    continue;
                }
                packet.moved = moved.map(|moved| {
                    let length = moved.min(packet.length).min(room);
                    target[..length].copy_from_slice(&bytes[..length]);
                    length
                });
            }
            done(run);
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        for (operation, _) in &self.operations {
            let _ = operation.result(self.usb, true);
        }
        if !self.registration.is_null() {
            // SAFETY: No operation uses the buffer any more.
            unsafe { WinUsb_UnregisterIsochBuffer(self.registration) };
        }
    }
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

fn failure(error: io::Error) -> Failure {
    match error.raw_os_error().map(|e| e as u32) {
        Some(ERROR_DEVICE_NOT_CONNECTED | ERROR_NO_SUCH_DEVICE) => Failure::Gone,
        Some(ERROR_GEN_FAILURE) => Failure::Stall,
        _ => Failure::Error,
    }
}

/// Counts one configuration in the device descriptor that `done` takes.
fn single(done: Done) -> Done {
    Box::new(move |answer| {
        done(answer.map(|mut descriptor| {
            if let Some(count) = descriptor.get_mut(17) {
                *count = 1;
            }
            descriptor
        }));
    })
}

impl Interface {
    fn new(usb: WINUSB_INTERFACE_HANDLE) -> Self {
        Self {
            usb,
            number: 0,
            endpoints: Vec::new(),
        }
    }

    fn query(&self, alternate: u8) -> io::Result<(u8, Vec<WINUSB_PIPE_INFORMATION_EX>)> {
        let mut descriptor = USB_INTERFACE_DESCRIPTOR::default();
        // SAFETY: The handle is live and the descriptor has its own size.
        check(unsafe { WinUsb_QueryInterfaceSettings(self.usb, alternate, &mut descriptor) })?;
        let endpoints = (0..descriptor.bNumEndpoints).map(|index| {
            let mut pipe = WINUSB_PIPE_INFORMATION_EX::default();
            // SAFETY: As above.
            check(unsafe { WinUsb_QueryPipeEx(self.usb, alternate, index, &mut pipe) })?;
            Ok(pipe)
        });
        Ok((
            descriptor.bInterfaceNumber,
            endpoints.collect::<io::Result<_>>()?,
        ))
    }

    fn read(&mut self, alternate: u8) -> io::Result<()> {
        (self.number, self.endpoints) = self.query(alternate)?;
        Ok(())
    }

    /// Whether an endpoint of any alternate setting is more than a low-speed
    /// device may have.
    fn fast(&self) -> bool {
        (0..=u8::MAX)
            .map_while(|alternate| self.query(alternate).ok())
            .flat_map(|(_, endpoints)| endpoints)
            .any(|pipe| pipe.PipeType != UsbdPipeTypeInterrupt || pipe.MaximumPacketSize > 8)
    }

    fn select(&mut self, alternate: u8) -> io::Result<()> {
        // SAFETY: Only the worker changes settings on the live interface.
        check(unsafe { WinUsb_SetCurrentAlternateSetting(self.usb, alternate) })?;
        self.read(alternate)
    }
}

impl Accessory {
    /// Opens the device `representation` names: a WinUSB interface by its
    /// path, or any device by its instance ID, which WinUSB then takes over.
    pub fn open(representation: &[u8]) -> Result<Arc<Self>, String> {
        let text = std::str::from_utf8(representation).map_err(|e| e.to_string())?;
        let (loan, path) = if text.starts_with(r"USB\") {
            let (loan, path) = thufur_helper::usb::lend(text).map_err(|e| e.to_string())?;
            (Some(loan), path)
        } else {
            (None, text.to_owned())
        };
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
            Device::open(&path).map_err(|e| format!("Opening the WinUSB device: {e}"))?;
        device.speed = device
            .inspect()
            .map_err(|e| format!("Reading the WinUSB device: {e}"))?;
        let speed = device.speed;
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
            _loan: loan,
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
        let mut device = Self {
            removal,
            file,
            interfaces: vec![Interface::new(usb)],
            configuration: 0,
            speed: Speed::High,
            pending: Vec::new(),
            streams: BTreeMap::new(),
            gone: None,
        };
        for index in 0..=u8::MAX {
            let mut associated = ptr::null_mut();
            // SAFETY: The device's own handle is live, and it frees the new one when dropped.
            match check(unsafe { WinUsb_GetAssociatedInterface(usb, index, &mut associated) }) {
                Ok(()) => device.interfaces.push(Interface::new(associated)),
                Err(e) if e.raw_os_error() == Some(ERROR_NO_MORE_ITEMS as i32) => break,
                Err(e) => return Err(e),
            }
        }
        for interface in &mut device.interfaces {
            interface.read(0)?;
        }
        Ok(device)
    }

    fn inspect(&mut self) -> io::Result<Speed> {
        let mut device = USB_DEVICE_DESCRIPTOR::default();
        let mut config = USB_CONFIGURATION_DESCRIPTOR::default();
        let usb = self.interfaces[0].usb;
        let mut speed = 0u8;
        // SAFETY: Each descriptor has its requested size and the speed fits one byte.
        unsafe {
            for (kind, buffer, size) in [
                (DEVICE, (&raw mut device).cast(), size_of_val(&device)),
                (
                    CONFIGURATION,
                    (&raw mut config).cast(),
                    size_of_val(&config),
                ),
            ] {
                // For a function that Windows split off, WinUsb_GetDescriptor
                // answers with that function's interfaces alone.
                let packet = WINUSB_SETUP_PACKET {
                    RequestType: IN,
                    Request: GET_DESCRIPTOR,
                    Value: kind << 8,
                    Index: 0,
                    Length: size as u16,
                };
                let mut read = 0;
                check(WinUsb_ControlTransfer(
                    usb,
                    packet,
                    buffer,
                    size as u32,
                    &mut read,
                    ptr::null(),
                ))?;
                if read as usize != size {
                    return Err(io::Error::other("Incomplete USB descriptor."));
                }
            }
            check(WinUsb_QueryDeviceInformation(
                usb,
                DEVICE_SPEED,
                &mut 1,
                (&raw mut speed).cast(),
            ))?;
        }
        if usize::from(config.bNumInterfaces) != self.interfaces.len() {
            return Err(io::Error::other(
                "WinUSB must drive the whole device, not one of its functions.",
            ));
        }
        if config.bConfigurationValue == 0 {
            return Err(io::Error::other("Invalid USB configuration."));
        }
        self.configuration = config.bConfigurationValue;
        match u32::from(speed) {
            // WinUSB reports full speed as low.
            Usb::LowSpeed
                if device.bMaxPacketSize0 == 8 && !self.interfaces.iter().any(Interface::fast) =>
            {
                Ok(Speed::Low)
            }
            Usb::LowSpeed | Usb::FullSpeed => Ok(Speed::Full),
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
            for stream in self.streams.values_mut() {
                while let Some(batch) = (stream.moving)
                    .pop_front_if(|batch| !batch.last().is_some_and(|last| last.moves(batch.usb)))
                {
                    batch.finish();
                }
            }
            events.clear();
            events.push(wake.as_raw_handle());
            events.extend((self.pending.iter()).map(|op| op.operation.event.as_raw_handle()));
            let transfers = events.len();
            events.extend(
                (self.streams.values()).filter_map(|stream| {
                    Some(stream.moving.front()?.last()?.event.as_raw_handle())
                }),
            );
            let streams = events.len();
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
                n if n < transfers => self.finish(n - 1, false),
                n if n < streams => {}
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

    /// The interface with the endpoint at `address`.
    fn owner(&self, address: u8) -> Option<WINUSB_INTERFACE_HANDLE> {
        self.pipe(address).map(|(usb, _)| usb)
    }

    fn pipe(&self, address: u8) -> Option<(WINUSB_INTERFACE_HANDLE, WINUSB_PIPE_INFORMATION_EX)> {
        self.interfaces.iter().find_map(|interface| {
            let pipe = (interface.endpoints.iter()).find(|pipe| pipe.PipeId == address)?;
            Some((interface.usb, *pipe))
        })
    }

    /// The packets of a frame, which is eight microframes.
    fn frame(&self, pipe: &WINUSB_PIPE_INFORMATION_EX) -> usize {
        match self.speed {
            Speed::Low | Speed::Full => 1,
            Speed::High | Speed::Super => 8 >> pipe.Interval.saturating_sub(1).min(3),
        }
    }

    /// Whether Windows may crash on output to `pipe`. WinUSB leaves out the
    /// packets that a frame's data does not fill, but once a frame comes too
    /// late, USBXHCI.SYS writes a status for each packet that it could have.
    fn overruns(&self, pipe: &WINUSB_PIPE_INFORMATION_EX) -> bool {
        pipe.PipeType == UsbdPipeTypeIsochronous && pipe.PipeId & IN == 0 && self.frame(pipe) > 1
    }

    fn queue(&mut self, address: u8, run: Run, moved: Moved) {
        let Some((usb, pipe)) = self.pipe(address) else {
            return;
        };
        if pipe.PipeType != UsbdPipeTypeIsochronous
            || pipe.MaximumBytesPerInterval == 0
            || self.overruns(&pipe)
        {
            return;
        }
        let frame = self.frame(&pipe);
        let stream = self.streams.entry(address).or_default();
        stream.held.push((run, moved));
        let count: usize = (stream.held.iter()).map(|(run, _)| run.packets.len()).sum();
        if !count.is_multiple_of(frame) {
            return;
        }
        // A stream that broke off refuses what follows, so it starts anew.
        let follows = (stream.moving.back().and_then(Batch::last))
            .is_some_and(|last| last.result(usb, false).is_ok() || last.moves(usb));
        match Batch::start(usb, &pipe, mem::take(&mut stream.held), follows) {
            Ok(batch) => stream.moving.push_back(batch),
            Err(error) => report::warning(
                report::Source::Vmm,
                format!("A USB device's isochronous transfer: {error}"),
            ),
        }
    }

    /// Ends the streams of the matching endpoints, which take no more before
    /// their interface's setting is selected again.
    fn stop(&mut self, matching: impl Fn(u8) -> bool) {
        for (address, stream) in self.streams.extract_if(.., |&address, _| matching(address)) {
            if let Some(batch) = stream.moving.front() {
                // SAFETY: The interface is live. Dropping the batches waits
                // for what this ends.
                unsafe { WinUsb_AbortPipe(batch.usb, address) };
            }
        }
    }

    fn handle(&self, address: u8, setup: Option<Setup>) -> Option<WINUSB_INTERFACE_HANDLE> {
        let Some(setup) = setup else {
            return self.owner(address);
        };
        let target = setup.index as u8;
        match setup.request_type & 0x1f {
            // WinUSB puts its handle's interface number in the index, so any
            // other handle would change the guest's request.
            1 => (self.interfaces.iter())
                .find(|interface| interface.number == target)
                .map(|interface| interface.usb),
            2 if target & !IN != 0 => self.owner(target),
            _ => Some(self.interfaces[0].usb),
        }
    }

    fn start(&mut self, address: u8, setup: Option<Setup>, mut data: Vec<u8>, done: Done) {
        if self.pending.iter().any(|op| op.address == address) {
            return done(Err(Failure::Error));
        }
        let Some(usb) = self.handle(address, setup) else {
            return done(Err(Failure::Stall));
        };
        let Ok(operation) = Operation::new() else {
            return done(Err(Failure::Error));
        };
        let io = &operation.io;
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
                    WinUsb_ControlTransfer(usb, packet, buffer, len, &mut moved, io.get())
                }
                None if address & IN != 0 => {
                    WinUsb_ReadPipe(usb, address, buffer, len, &mut moved, io.get())
                }
                None => WinUsb_WritePipe(usb, address, buffer, len, &mut moved, io.get()),
            }
        };
        match check(started) {
            Ok(()) => {
                data.truncate(moved as usize);
                done(Ok(data));
            }
            Err(error) if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) => {
                self.pending.push(Transfer {
                    usb,
                    address,
                    operation,
                    data,
                    done,
                });
            }
            Err(error) => done(Err(failure(error))),
        }
    }

    fn finish(&mut self, index: usize, cancel: bool) {
        let mut transfer = self.pending.swap_remove(index);
        if cancel {
            // SAFETY: Even cancelled, the transfer ends before its buffers drop.
            unsafe { CancelIoEx(self.file.as_raw_handle(), transfer.operation.io.get()) };
        }
        let result = transfer.operation.result(transfer.usb, true);
        (transfer.done)(result.map_err(failure).map(|moved| {
            transfer.data.truncate(moved);
            transfer.data
        }));
    }

    fn cancel(&mut self, matching: impl Fn(&Transfer) -> bool) {
        while let Some(index) = self.pending.iter().position(&matching) {
            self.finish(index, true);
        }
    }

    fn select(&mut self, number: u8, alternate: u8) -> Answer {
        let Some(index) = (self.interfaces.iter()).position(|i| i.number == number) else {
            return Err(Failure::Stall);
        };
        let (_, endpoints) = self.interfaces[index].query(alternate).map_err(failure)?;
        if endpoints.iter().any(|pipe| self.overruns(pipe)) {
            report::warning(
                report::Source::Vmm,
                "Windows cannot safely send this USB device several isochronous packets a millisecond.",
            );
            return Err(Failure::Stall);
        }
        let usb = self.interfaces[index].usb;
        self.cancel(|transfer| transfer.usb == usb);
        let endpoints = self.interfaces[index].endpoints.clone();
        self.stop(|address| endpoints.iter().any(|pipe| pipe.PipeId == address));
        // WinUSB refuses while any isochronous endpoint moves.
        for stream in self.streams.values_mut() {
            stream.moving.drain(..).for_each(Batch::finish);
        }
        self.interfaces[index].select(alternate).map_err(failure)?;
        Ok(Vec::new())
    }

    fn configure(&mut self, value: u8) -> Answer {
        if value != 0 && value != self.configuration {
            return Err(Failure::Stall);
        }
        self.cancel(|_| true);
        self.stop(|_| true);
        if value != 0 {
            for interface in &mut self.interfaces {
                interface.select(0).map_err(failure)?;
            }
        }
        Ok(Vec::new())
    }

    fn clear_halt(&self, address: u8) -> Answer {
        let usb = self.owner(address).ok_or(Failure::Stall)?;
        // SAFETY: The interface lives through the reset.
        check(unsafe { WinUsb_ResetPipe(usb, address) }).map_err(failure)?;
        Ok(Vec::new())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.cancel(|_| true);
        self.stop(|_| true);
        for interface in self.interfaces.iter().rev() {
            // SAFETY: All transfers have ended and the file is still open.
            unsafe { WinUsb_Free(interface.usb) };
        }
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
            let done = match (setup.request_type, setup.request, setup.value >> 8) {
                (IN, GET_DESCRIPTOR, DEVICE) => single(done),
                (IN, GET_DESCRIPTOR, CONFIGURATION) if setup.value as u8 != 0 => {
                    return done(Err(Failure::Stall));
                }
                _ => done,
            };
            device.start(0, Some(setup), data, done);
        });
    }

    fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        self.run(move |device| device.start(address, None, data, done));
    }

    fn queue(&self, address: u8, run: Run, moved: Moved) {
        self.run(move |device| device.queue(address, run, moved));
    }

    fn configure(&self, value: u8, done: Done) {
        self.run(move |device| done(device.configure(value)));
    }

    fn select(&self, interface: u8, alternate: u8, done: Done) {
        self.run(move |device| done(device.select(interface, alternate)));
    }

    fn clear_halt(&self, address: u8, done: Done) {
        self.run(move |device| done(device.clear_halt(address)));
    }

    fn abort(&self, address: u8) {
        self.run(move |device| {
            if let Some(index) = device.pending.iter().position(|op| op.address == address) {
                device.finish(index, true);
            }
            // What an isochronous endpoint moves ends by itself, soon.
            if let Some(stream) = device.streams.get_mut(&address) {
                stream.held.clear();
            }
        });
    }

    fn watch(&self, gone: Gone) {
        self.run(move |device| device.gone = Some(gone));
    }
}
