//! The Thufur Tools carrier: a vendor device whose bulk endpoints carry the
//! agent's byte stream to the host session's socket and back, parsing
//! nothing. Microsoft OS 2.0 descriptors bind Windows' in-box WinUSB with no
//! INF. The carrier holds at most one transfer in each direction, refusing
//! bulk OUT until the session took the last one.
//!
//! The carrier is on its port only while it is connected to the session. A
//! connection that ends, or a restore, takes it off the port, and it returns
//! on a new connection, so the agent sees the device leave and arrive and
//! the session starts a new epoch with each connection. Nothing of the
//! channel is saved.
use super::{Descriptors, IN, Ports, Reply, Setup, Speed, Standard, UsbDevice, Wake, reply};
use crate::{
    Result,
    memory::Memory,
    snapshot,
    tree::{Saved, Section},
};
use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use thufur_platform::LocalStream;

/// Thufur's own vendor number, the display adapter's on PCI, for a device no
/// bus ever carries; the agent's Linux carrier names the same pair and the
/// product's name.
pub const VENDOR: u16 = 0x5448;
const PRODUCT: u16 = 0x0001;
const NAME: &str = "Thufur Tools";
/// The device interface WinUSB registers, which the agent opens.
pub const INTERFACE: &str = "{7A193173-FC83-48BA-A87E-E78044D5413E}";
const VENDOR_CODE: u8 = 0x20;
const MS_OS_20_DESCRIPTOR_INDEX: u16 = 7;
const BULK_IN: u8 = 1;
const BULK_OUT: u8 = 2;
/// The bytes one transfer carries from the session.
const TRANSFER: usize = 64 * 1024;
/// How long the carrier stays off its port before it returns, and between
/// attempts to reach the session.
const ABSENT: Duration = Duration::from_millis(300);
/// How often the connection's thread checks that the carrier still exists.
const POLL: Duration = Duration::from_millis(200);

/// The Microsoft OS 2.0 descriptor set: WinUSB as the compatible ID and the
/// device interface as a registry property, for a single-function device.
fn descriptor_set() -> Vec<u8> {
    let utf16 = |text: &str| -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    let name = utf16("DeviceInterfaceGUIDs");
    // REG_MULTI_SZ: the one string and the list's terminator.
    let mut value = utf16(INTERFACE);
    value.extend([0, 0]);
    let mut property = Vec::new();
    property.extend((10 + name.len() as u16 + value.len() as u16).to_le_bytes());
    property.extend(4u16.to_le_bytes());
    property.extend(7u16.to_le_bytes());
    property.extend((name.len() as u16).to_le_bytes());
    property.extend(&name);
    property.extend((value.len() as u16).to_le_bytes());
    property.extend(&value);
    let mut compatible = vec![20, 0, 3, 0];
    compatible.extend(b"WINUSB\0\0");
    compatible.extend([0; 8]);
    let total = (10 + compatible.len() + property.len()) as u16;
    let mut set = vec![10, 0, 0, 0];
    // Windows 8.1, the first that reads these descriptors.
    set.extend(0x0603_0000u32.to_le_bytes());
    set.extend(total.to_le_bytes());
    set.extend(compatible);
    set.extend(property);
    set
}

/// The BOS platform capability that points Windows at the descriptor set.
fn platform(set: &[u8]) -> Vec<u8> {
    let mut capability = vec![28, 16, 5, 0];
    // {D8DD60DF-4589-4CC7-9CD2-659D9E648A9F}, in GUID byte order.
    capability.extend([
        0xdf, 0x60, 0xdd, 0xd8, 0x89, 0x45, 0xc7, 0x4c, 0x9c, 0xd2, 0x65, 0x9d, 0x9e, 0x64, 0x8a,
        0x9f,
    ]);
    capability.extend(0x0603_0000u32.to_le_bytes());
    capability.extend((set.len() as u16).to_le_bytes());
    capability.extend([VENDOR_CODE, 0]);
    capability
}

#[derive(Default)]
struct State {
    standard: Standard,
    /// Bytes from the session, and how many bulk IN has taken.
    inbound: Option<(Vec<u8>, usize)>,
    /// A bulk OUT transfer the session has not taken yet.
    outbound: Option<Vec<u8>>,
    /// The connection ended, or a restore asked for a new one.
    broken: bool,
}

pub struct Carrier {
    descriptors: Descriptors,
    set: Vec<u8>,
    speed: Speed,
    socket: PathBuf,
    port: usize,
    controller: Box<dyn Ports>,
    state: Mutex<State>,
    changed: Condvar,
    wake: Mutex<Option<Wake>>,
    /// The current connection, shut down when the carrier goes.
    stream: Mutex<Option<LocalStream>>,
    /// The machine ended; the carrier connects no more.
    stopped: AtomicBool,
}

impl Carrier {
    /// A carrier for the session listening at `socket`, which plugs itself
    /// into `port` of `controller` once connected.
    pub fn new(
        socket: PathBuf,
        controller: impl Ports + 'static,
        port: usize,
        speed: Speed,
    ) -> std::io::Result<Arc<Self>> {
        let super_speed = speed == Speed::Super;
        let packet: u16 = if super_speed { 1024 } else { 512 };
        // One vendor interface with a bulk IN and a bulk OUT endpoint.
        let mut interfaces = vec![9, 4, 0, 0, 2, 0xff, 0, 0, 0];
        for address in [0x80 | BULK_IN, BULK_OUT] {
            interfaces.extend([7, 5, address, 2]);
            interfaces.extend(packet.to_le_bytes());
            interfaces.push(0);
            if super_speed {
                interfaces.extend([6, 0x30, 0, 0, 0, 0]);
            }
        }
        let set = descriptor_set();
        let carrier = Arc::new(Self {
            descriptors: Descriptors {
                vendor: VENDOR,
                product: PRODUCT,
                strings: ["Thufur", NAME, "1"],
                interfaces,
                interface_count: 1,
                super_speed,
                platform: Some(platform(&set)),
            },
            set,
            speed,
            socket,
            port,
            controller: Box::new(controller),
            state: Mutex::default(),
            changed: Condvar::new(),
            wake: Mutex::default(),
            stream: Mutex::default(),
            stopped: AtomicBool::new(false),
        });
        let this = Arc::downgrade(&carrier);
        thread::Builder::new()
            .name("guest-tools".into())
            .spawn(move || connections(this))?;
        Ok(carrier)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Ends the connection; the carrier leaves its port and returns on the
    /// next one.
    pub fn replug(&self) {
        self.lock().broken = true;
        self.changed.notify_all();
        if let Some(stream) = &*self.stream.lock().unwrap() {
            thufur_platform::disconnect(stream);
        }
    }

    fn wake(&self) {
        // Called unlocked: the controller calls back into the carrier.
        let wake = self.wake.lock().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Takes a bulk OUT transfer for the session, or leaves it pending while
    /// the session has not taken the last.
    fn send(&self, data: &[u8]) -> Reply {
        let mut state = self.lock();
        if state.broken {
            return Reply::Done(data.len());
        }
        if state.outbound.is_some() {
            return Reply::Pending;
        }
        state.outbound = Some(data.to_vec());
        self.changed.notify_all();
        Reply::Done(data.len())
    }

    /// Fills a bulk IN transfer from the session's bytes, or leaves it
    /// pending until they come.
    fn receive(&self, buffer: &mut [u8]) -> Reply {
        let mut state = self.lock();
        let Some((data, taken)) = state.inbound.as_mut() else {
            return Reply::Pending;
        };
        let count = (data.len() - *taken).min(buffer.len());
        buffer[..count].copy_from_slice(&data[*taken..*taken + count]);
        *taken += count;
        if *taken == data.len() {
            state.inbound = None;
            self.changed.notify_all();
        }
        Reply::Done(count)
    }
}

impl Drop for Carrier {
    fn drop(&mut self) {
        if let Some(stream) = &*self.stream.lock().unwrap() {
            thufur_platform::disconnect(stream);
        }
    }
}

/// Keeps the carrier connected while the machine that holds it exists.
pub struct Running(pub Arc<Carrier>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        self.0.replug();
    }
}

/// Connects to the session, puts the carrier on its port for as long as the
/// connection lasts, and repeats, until the carrier goes.
fn connections(this: Weak<Carrier>) {
    loop {
        let stream = loop {
            let Some(carrier) = this.upgrade() else {
                return;
            };
            if carrier.stopped.load(Ordering::SeqCst) {
                return;
            }
            match LocalStream::connect(&carrier.socket) {
                Ok(stream) => break stream,
                Err(_) => {
                    drop(carrier);
                    thread::sleep(ABSENT);
                }
            }
        };
        let (Ok(reader), Some(carrier)) = (stream.try_clone(), this.upgrade()) else {
            return;
        };
        *carrier.lock() = State::default();
        *carrier.stream.lock().unwrap() = Some(stream);
        carrier
            .controller
            .plug(carrier.port, Some(Arc::clone(&carrier) as _));
        drop(carrier);
        let reading = {
            let this = this.clone();
            thread::spawn(move || read(this, reader))
        };
        write(&this);
        let Some(carrier) = this.upgrade() else {
            return;
        };
        if let Some(stream) = carrier.stream.lock().unwrap().take() {
            thufur_platform::disconnect(&stream);
        }
        carrier.changed.notify_all();
        drop(carrier);
        let _ = reading.join();
        let Some(carrier) = this.upgrade() else {
            return;
        };
        carrier.controller.plug(carrier.port, None);
        drop(carrier);
        thread::sleep(ABSENT);
    }
}

/// Moves the session's bytes to bulk IN, one transfer at a time.
fn read(this: Weak<Carrier>, mut stream: LocalStream) {
    let mut buffer = vec![0; TRANSFER];
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) | Err(_) => 0,
            Ok(read) => read,
        };
        let Some(carrier) = this.upgrade() else {
            return;
        };
        let mut state = carrier.lock();
        if read == 0 {
            state.broken = true;
            carrier.changed.notify_all();
            return;
        }
        while state.inbound.is_some() && !state.broken {
            state = carrier.changed.wait_timeout(state, POLL).unwrap().0;
        }
        if state.broken {
            return;
        }
        state.inbound = Some((buffer[..read].to_vec(), 0));
        drop(state);
        carrier.wake();
    }
}

/// Moves bulk OUT transfers to the session until the connection breaks.
fn write(this: &Weak<Carrier>) {
    loop {
        let Some(carrier) = this.upgrade() else {
            return;
        };
        let mut state = carrier.lock();
        while state.outbound.is_none() && !state.broken {
            let (next, timeout) = carrier.changed.wait_timeout(state, POLL).unwrap();
            state = next;
            if timeout.timed_out() {
                break;
            }
        }
        if state.broken {
            return;
        }
        let Some(data) = state.outbound.clone() else {
            continue;
        };
        drop(state);
        let stream = carrier
            .stream
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|stream| stream.try_clone().ok());
        let written = stream.is_some_and(|mut stream| stream.write_all(&data).is_ok());
        let mut state = carrier.lock();
        if !written {
            state.broken = true;
            return;
        }
        state.outbound = None;
        drop(state);
        carrier.wake();
    }
}

impl UsbDevice for Carrier {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn built_in(&self) -> bool {
        true
    }

    fn control(&self, setup: &Setup, data: &mut [u8]) -> Reply {
        let mut state = self.lock();
        if let Some(result) = state.standard.handle(&self.descriptors, setup, data) {
            return result.into();
        }
        match (setup.request_type, setup.request, setup.index) {
            (0xc0, VENDOR_CODE, MS_OS_20_DESCRIPTOR_INDEX) => reply(&self.set, data).into(),
            _ => Reply::Stall,
        }
    }

    fn transfer(&self, address: u8, data: &mut [u8]) -> Reply {
        match address {
            BULK_OUT => self.send(data),
            _ if address == IN | BULK_IN => self.receive(data),
            _ => Reply::Stall,
        }
    }

    fn reset(&self) {
        self.lock().standard = Standard::default();
    }

    fn set_wake(&self, wake: Wake) {
        *self.wake.lock().unwrap() = Some(wake);
    }
}

/// The carrier's section: nothing, since the channel starts again after a
/// restore, which takes the carrier off its port for a new connection.
pub struct Port(pub Arc<Carrier>);

impl Section for Port {
    fn save(&self) -> Result<Saved<'_>> {
        Ok(Saved::state(snapshot::encode(&())?))
    }

    fn restore(&self, state: &[u8], _: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        let () = snapshot::decode(state)?;
        self.0.replug();
        Ok(())
    }
}
