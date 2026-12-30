use crate::{
    Result,
    bus::Device,
    clock::Clock,
    device::{
        pci::{self, Bar, Context, Dma, Identity, Link, PciDevice, Vendor},
        reply,
        usb::{
            UsbDevice,
            wire::{Outcome, Pipe, Visit},
        },
        value,
    },
    memory::{ByteValued, GuestAddress},
    snapshot::Snapshot,
    timer::{Queue, Timer},
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const PORTS: usize = 6;
const SIZE: u64 = 0x1000;
const FRAME: u64 = 1_000_000;
const BUDGET: usize = 1024;

const OPERATIONAL: u64 = 0x20;
const CMD: u64 = OPERATIONAL;
const STATUS: u64 = OPERATIONAL + 4;
const INTERRUPTS: u64 = OPERATIONAL + 8;
const FRAME_INDEX: u64 = OPERATIONAL + 0xc;
const PERIODIC: u64 = OPERATIONAL + 0x14;
const ASYNCHRONOUS: u64 = OPERATIONAL + 0x18;
const CONFIGURED: u64 = OPERATIONAL + 0x40;
const PORT: u64 = OPERATIONAL + 0x44;

const CMD_RUN: u32 = 1;
const CMD_RESET: u32 = 1 << 1;
const CMD_PERIODIC: u32 = 1 << 4;
const CMD_ASYNC: u32 = 1 << 5;
const CMD_DOORBELL: u32 = 1 << 6;
/// The interrupt threshold's reset value of eight microframes.
const CMD_DEFAULT: u32 = 8 << 16;
const STATUS_INTERRUPT: u32 = 1;
const STATUS_ERROR: u32 = 1 << 1;
const STATUS_PORT_CHANGE: u32 = 1 << 2;
const STATUS_ROLLOVER: u32 = 1 << 3;
const STATUS_DOORBELL: u32 = 1 << 5;
/// What writing one clears, and what `USBINTR` enables.
const STATUS_EVENTS: u32 = 0x3f;
const STATUS_HALTED: u32 = 1 << 12;
const STATUS_PERIODIC: u32 = 1 << 14;
const STATUS_ASYNC: u32 = 1 << 15;

const PORT_CONNECTED: u32 = 1;
const PORT_CONNECT_CHANGE: u32 = 1 << 1;
const PORT_ENABLED: u32 = 1 << 2;
const PORT_ENABLE_CHANGE: u32 = 1 << 3;
const PORT_OVERCURRENT_CHANGE: u32 = 1 << 5;
const PORT_RESET: u32 = 1 << 8;
const PORT_POWER: u32 = 1 << 12;
const PORT_CHANGES: u32 = PORT_CONNECT_CHANGE | PORT_ENABLE_CHANGE | PORT_OVERCURRENT_CHANGE;
/// Resume, suspend, indicator, test and the wake enables.
const PORT_WRITABLE: u32 = 0b11 << 6 | 0x1ff << 14;

const LINK_END: u32 = 1;
const LINK_MASK: u32 = !0x1f;
const LINK_QUEUE: u32 = 1;

const HEAD_SIZE: usize = 12;
const HEAD_CHARACTERISTICS: usize = 1;
const HEAD_CURRENT: usize = 3;
const HEAD_NEXT: usize = 4;
const HEAD_ALTERNATE: usize = 5;
const HEAD_TOKEN: usize = 6;
const HEAD_BUFFERS: usize = 7;
const HEAD_DESCRIPTOR_TOGGLE: u32 = 1 << 14;

const TOKEN_ACTIVE: u32 = 1 << 7;
const TOKEN_HALTED: u32 = 1 << 6;
const TOKEN_TRANSACTION_ERROR: u32 = 1 << 3;
const TOKEN_COMPLETE: u32 = 1 << 15;
const TOKEN_TOGGLE: u32 = 1 << 31;
const TOKEN_BYTES_SHIFT: u32 = 16;
const TOKEN_BYTES: u32 = 0x7fff << TOKEN_BYTES_SHIFT;

const PID_OUT: u32 = 0;
const PID_IN: u32 = 1;
const PID_SETUP: u32 = 2;

fn bytes(token: u32) -> usize {
    ((token & TOKEN_BYTES) >> TOKEN_BYTES_SHIFT) as usize
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    command: u32,
    status: u32,
    interrupts: u32,
    frame_index: u32,
    periodic: u32,
    asynchronous: u32,
    configured: u32,
    ports: [u32; PORTS],
    pipes: [Pipe; PORTS],
}

pub struct Options {
    pub devices: [Option<Arc<dyn UsbDevice>>; PORTS],
    pub queue: Arc<Queue>,
    pub ich9: bool,
}

pub struct Ehci {
    ich9: bool,
    this: Weak<Self>,
    dma: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    devices: Mutex<[Option<Arc<dyn UsbDevice>>; PORTS]>,
    state: Mutex<State>,
    timer: OnceLock<Timer>,
}

impl Ehci {
    fn initial(devices: &[Option<Arc<dyn UsbDevice>>; PORTS]) -> State {
        let mut ports = [PORT_POWER; PORTS];
        for (port, device) in ports.iter_mut().zip(devices) {
            if device.is_some() {
                *port |= PORT_CONNECTED | PORT_CONNECT_CHANGE;
            }
        }
        State {
            command: CMD_DEFAULT,
            status: 0,
            ports,
            ..State::default()
        }
    }

    fn update_interrupt(&self, state: &State) {
        self.link
            .interrupt(state.status & state.interrupts & STATUS_EVENTS != 0);
    }

    fn arm(&self) {
        if let Some(timer) = self.timer.get() {
            timer.arm(self.clock.nanoseconds() + FRAME);
        }
    }

    pub fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        if let Some(device) = &device {
            self.waking(device);
        }
        let connected = device.is_some();
        self.devices.lock().unwrap()[port] = device;
        let mut state = self.state.lock().unwrap();
        Self::connect(&mut state, port, connected);
        self.update_interrupt(&state);
    }

    fn connect(state: &mut State, port: usize, connected: bool) {
        state.pipes[port].reset();
        let status = &mut state.ports[port];
        *status &= !(PORT_ENABLED | PORT_RESET);
        *status |= PORT_CONNECT_CHANGE;
        *status = match connected {
            true => *status | PORT_CONNECTED,
            false => *status & !PORT_CONNECTED | PORT_ENABLE_CHANGE,
        };
        state.status |= STATUS_PORT_CHANGE;
    }

    fn waking(&self, device: &Arc<dyn UsbDevice>) {
        let this = self.this.clone();
        device.set_wake(Arc::new(move || {
            if let Some(ehci) = this.upgrade() {
                ehci.wake();
            }
        }));
    }

    fn wake(&self) {
        let mut state = self.state.lock().unwrap();
        self.run_asynchronous(&mut state);
        self.update_interrupt(&state);
    }

    fn tick(&self) {
        let mut state = self.state.lock().unwrap();
        if state.command & CMD_RUN == 0 {
            return;
        }
        state.frame_index = (state.frame_index + 8) & 0x3fff;
        if state.frame_index & 0x1fff == 0 {
            state.status |= STATUS_ROLLOVER;
        }
        self.run_periodic(&mut state);
        self.run_asynchronous(&mut state);
        let doorbell = state.command & CMD_DOORBELL != 0;
        let devices = self.devices.lock().unwrap().clone();
        for (pipe, device) in state.pipes.iter_mut().zip(&devices) {
            pipe.sweep(device.as_deref(), doorbell);
        }
        self.ring(&mut state);
        self.update_interrupt(&state);
        self.arm();
    }

    fn ring(&self, state: &mut State) {
        if state.command & CMD_DOORBELL != 0 {
            state.command &= !CMD_DOORBELL;
            state.status |= STATUS_DOORBELL;
        }
    }

    fn read<const N: usize>(&self, address: u32) -> Option<[u32; N]>
    where
        [u32; N]: ByteValued,
    {
        self.dma.read_obj(GuestAddress(address.into())).ok()
    }

    fn write(&self, address: u32, words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let _ = self.dma.write_slice(&bytes, GuestAddress(address.into()));
    }

    fn run_periodic(&self, state: &mut State) {
        if state.command & CMD_PERIODIC == 0 {
            return;
        }
        let frame = (state.frame_index >> 3) & 0x3ff;
        let Some([mut link]) = self.read::<1>((state.periodic & !0xfff) + frame * 4) else {
            return;
        };
        for _ in 0..BUDGET {
            if link & LINK_END != 0 {
                return;
            }
            let address = link & LINK_MASK;
            let next = match (link >> 1) & 3 {
                LINK_QUEUE => self.queue(state, address, false),
                // Isochronous and split descriptors serve no device here;
                // each leads on with its first dword.
                _ => self.read::<1>(address).map(|[next]| next),
            };
            match next {
                Some(next) => link = next,
                None => return,
            }
        }
    }

    fn run_asynchronous(&self, state: &mut State) {
        if state.command & (CMD_RUN | CMD_ASYNC) != CMD_RUN | CMD_ASYNC {
            return;
        }
        let head = state.asynchronous & LINK_MASK;
        let mut at = head;
        for _ in 0..BUDGET {
            let Some(link) = self.queue(state, at, true) else {
                return;
            };
            at = link & LINK_MASK;
            if link & LINK_END != 0 || at == head {
                return;
            }
        }
    }

    fn queue(&self, state: &mut State, address: u32, asynchronous: bool) -> Option<u32> {
        let mut head = self.read::<HEAD_SIZE>(address)?;
        for _ in 0..BUDGET {
            if head[HEAD_TOKEN] & TOKEN_ACTIVE == 0 && !self.advance(address, &mut head) {
                break;
            }
            if !self.transfer(state, address, &mut head, asynchronous) {
                break;
            }
        }
        Some(head[0])
    }

    fn advance(&self, address: u32, head: &mut [u32; HEAD_SIZE]) -> bool {
        let token = head[HEAD_TOKEN];
        if token & TOKEN_HALTED != 0 {
            return false;
        }
        // A short transfer leaves bytes over and takes the alternate link.
        let alternate = head[HEAD_ALTERNATE];
        let next = if bytes(token) != 0 && alternate & LINK_END == 0 {
            alternate
        } else {
            head[HEAD_NEXT]
        };
        if next & LINK_END != 0 {
            return false;
        }
        let at = next & LINK_MASK;
        let Some(descriptor) = self.read::<8>(at) else {
            return false;
        };
        if descriptor[2] & TOKEN_ACTIVE == 0 {
            return false;
        }
        head[HEAD_CURRENT] = at;
        head[HEAD_NEXT] = descriptor[0];
        head[HEAD_ALTERNATE] = descriptor[1];
        head[HEAD_TOKEN] = if head[HEAD_CHARACTERISTICS] & HEAD_DESCRIPTOR_TOGGLE != 0 {
            descriptor[2]
        } else {
            descriptor[2] & !TOKEN_TOGGLE | token & TOKEN_TOGGLE
        };
        head[HEAD_BUFFERS..].copy_from_slice(&descriptor[3..]);
        self.write(address + 4 * HEAD_CURRENT as u32, &head[HEAD_CURRENT..]);
        true
    }

    fn port(&self, state: &State, address: u8) -> Option<(usize, Arc<dyn UsbDevice>)> {
        let devices = self.devices.lock().unwrap();
        (0..PORTS).find_map(|port| {
            let enabled = state.ports[port] & PORT_ENABLED != 0;
            let device = devices[port].as_ref()?;
            (enabled && state.pipes[port].address() == address).then(|| (port, Arc::clone(device)))
        })
    }

    fn pages(head: &[u32; HEAD_SIZE], length: usize) -> Vec<(u32, usize)> {
        let token = head[HEAD_TOKEN];
        let first = (token >> 12) as usize & 7;
        let mut offset = head[HEAD_BUFFERS] & 0xfff;
        let mut left = length;
        let mut pages = Vec::new();
        for page in head[HEAD_BUFFERS..].iter().skip(first) {
            if left == 0 {
                break;
            }
            let size = left.min(0x1000 - offset as usize);
            pages.push(((page & !0xfff) | offset, size));
            left -= size;
            offset = 0;
        }
        pages
    }

    fn transfer(
        &self,
        state: &mut State,
        address: u32,
        head: &mut [u32; HEAD_SIZE],
        asynchronous: bool,
    ) -> bool {
        let token = head[HEAD_TOKEN];
        let characteristics = head[HEAD_CHARACTERISTICS];
        let device_address = characteristics as u8 & 0x7f;
        let endpoint = (characteristics >> 8) as u8 & 0xf;
        let packet = ((characteristics >> 16) & 0x7ff).max(1) as usize;
        let length = bytes(token);
        let pid = (token >> 8) & 3;
        let Some((port, device)) = self.port(state, device_address) else {
            return self.halt(state, address, head, TOKEN_TRANSACTION_ERROR);
        };
        let pages = Self::pages(head, length);
        let mut data = vec![0; length];
        if pid != PID_IN {
            let mut at = 0;
            for &(page, size) in &pages {
                let read = self
                    .dma
                    .read_slice(&mut data[at..at + size], GuestAddress(page.into()));
                if read.is_err() {
                    return self.halt(state, address, head, TOKEN_TRANSACTION_ERROR);
                }
                at += size;
            }
        }
        let pipe = &mut state.pipes[port];
        let visit = Visit {
            descriptor: head[HEAD_CURRENT],
            asynchronous,
        };
        let outcome = match pid {
            PID_SETUP => match <[u8; 8]>::try_from(&data[..]) {
                Ok(setup) => {
                    pipe.setup(&*device, setup);
                    Outcome::Done(8)
                }
                Err(_) => return self.halt(state, address, head, TOKEN_TRANSACTION_ERROR),
            },
            PID_OUT => pipe.output(&*device, endpoint, &data, visit),
            PID_IN => pipe.input(&*device, endpoint, &mut data, visit),
            _ => return self.halt(state, address, head, TOKEN_TRANSACTION_ERROR),
        };
        let moved = match outcome {
            Outcome::Nak => return false,
            Outcome::Stall => return self.halt(state, address, head, 0),
            Outcome::Error => return self.halt(state, address, head, TOKEN_TRANSACTION_ERROR),
            Outcome::Done(moved) => moved,
        };
        if pid == PID_IN {
            let mut at = 0;
            for &(page, size) in &pages {
                let size = size.min(moved - at);
                let _ = self
                    .dma
                    .write_slice(&data[at..at + size], GuestAddress(page.into()));
                at += size;
            }
        }
        let left = (length - moved) as u32;
        let mut token = token & !(TOKEN_ACTIVE | TOKEN_BYTES) | left << TOKEN_BYTES_SHIFT;
        if pid != PID_SETUP && moved.div_ceil(packet).max(1) % 2 == 1 {
            token ^= TOKEN_TOGGLE;
        }
        head[HEAD_TOKEN] = token;
        self.write(address + 4 * HEAD_TOKEN as u32, &[token]);
        self.write(head[HEAD_CURRENT] + 8, &[token]);
        if token & TOKEN_COMPLETE != 0 || left != 0 {
            state.status |= STATUS_INTERRUPT;
        }
        true
    }

    fn halt(
        &self,
        state: &mut State,
        address: u32,
        head: &mut [u32; HEAD_SIZE],
        error: u32,
    ) -> bool {
        let token = head[HEAD_TOKEN] & !TOKEN_ACTIVE | TOKEN_HALTED | error;
        head[HEAD_TOKEN] = token;
        self.write(address + 4 * HEAD_TOKEN as u32, &[token]);
        self.write(head[HEAD_CURRENT] + 8, &[token]);
        state.status |= STATUS_ERROR;
        false
    }

    fn write_command(&self, state: &mut State, value: u32) {
        if value & CMD_RESET != 0 {
            *state = Self::initial(&self.devices.lock().unwrap());
            if let Some(timer) = self.timer.get() {
                timer.cancel();
            }
            return;
        }
        let started = value & CMD_RUN != 0 && state.command & CMD_RUN == 0;
        state.command = value;
        if value & CMD_RUN == 0 {
            self.ring(state);
        }
        if started {
            self.arm();
        }
    }

    fn write_port(&self, state: &mut State, index: usize, value: u32) {
        let old = state.ports[index];
        let mut port = old & !(value & PORT_CHANGES);
        if value & PORT_ENABLED == 0 {
            port &= !PORT_ENABLED;
        }
        if value & PORT_RESET != 0 {
            port = port & !PORT_ENABLED | PORT_RESET;
        } else if old & PORT_RESET != 0 {
            port &= !PORT_RESET;
            if let Some(device) = &self.devices.lock().unwrap()[index] {
                device.reset();
                state.pipes[index].reset();
                port |= PORT_ENABLED;
            }
        }
        state.ports[index] = port & !PORT_WRITABLE | value & PORT_WRITABLE;
    }

    fn read_register(&self, state: &State, offset: u64) -> u32 {
        match offset {
            // The capabilities' length, then EHCI 1.0.
            0 => OPERATIONAL as u32 | 0x0100 << 16,
            4 => PORTS as u32,
            // Capability parameters: a frame's isochronous threshold.
            8 => 0x80,
            CMD => state.command,
            STATUS => {
                let mut status = state.status;
                if state.command & CMD_RUN == 0 {
                    status |= STATUS_HALTED;
                }
                if state.command & CMD_PERIODIC != 0 {
                    status |= STATUS_PERIODIC;
                }
                if state.command & CMD_ASYNC != 0 {
                    status |= STATUS_ASYNC;
                }
                status
            }
            INTERRUPTS => state.interrupts,
            FRAME_INDEX => state.frame_index,
            PERIODIC => state.periodic,
            ASYNCHRONOUS => state.asynchronous,
            CONFIGURED => state.configured,
            PORT.. if offset < PORT + 4 * PORTS as u64 => state.ports[(offset - PORT) as usize / 4],
            _ => 0,
        }
    }

    fn write_register(&self, state: &mut State, offset: u64, value: u32) {
        match offset {
            CMD => self.write_command(state, value),
            STATUS => state.status &= !(value & STATUS_EVENTS),
            INTERRUPTS => state.interrupts = value & STATUS_EVENTS,
            FRAME_INDEX => state.frame_index = value & 0x3fff,
            PERIODIC => state.periodic = value & !0xfff,
            ASYNCHRONOUS => state.asynchronous = value & LINK_MASK,
            CONFIGURED => state.configured = value & 1,
            PORT.. if offset < PORT + 4 * PORTS as u64 => {
                self.write_port(state, (offset - PORT) as usize / 4, value);
            }
            _ => {}
        }
    }
}

impl Device for Ehci {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let aligned = offset & !3;
        let value = self.read_register(&state, aligned);
        reply(data, u64::from(value) >> (8 * (offset - aligned)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        self.write_register(&mut state, offset & !3, value(data) as u32);
        self.update_interrupt(&state);
    }
}

/// The USB release number and frame length.
impl Vendor for Ehci {
    fn read_vendor(&self, offset: u16) -> u32 {
        match offset & !3 {
            0x60 => 0x2020,
            _ => 0,
        }
    }

    fn write_vendor(&self, _offset: u16, _value: u32, _mask: u32) {}
}

impl PciDevice for Ehci {
    type Options = Options;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x24cd,
        revision: 0x10,
        class: 0x0c_03_20,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };
    const PIN: u8 = 4;

    fn identity(&self) -> Identity {
        match self.ich9 {
            true => Identity {
                device: 0x293a,
                revision: 0x03,
                ..Self::IDENTITY
            },
            false => Self::IDENTITY,
        }
    }

    fn build(context: Context, options: Options) -> Result<Arc<Self>> {
        let state = Self::initial(&options.devices);
        let ehci = Arc::new_cyclic(|this| Self {
            ich9: options.ich9,
            this: this.clone(),
            dma: context.dma,
            link: context.link,
            clock: context.clock,
            devices: Mutex::new(options.devices),
            state: Mutex::new(state),
            timer: OnceLock::new(),
        });
        for device in ehci.devices.lock().unwrap().iter().flatten() {
            ehci.waking(device);
        }
        let weak = Arc::downgrade(&ehci);
        let _ = ehci.timer.set(options.queue.timer(move || {
            if let Some(ehci) = weak.upgrade() {
                ehci.tick();
            }
        }));
        Ok(ehci)
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(0, Bar::Memory32(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

impl Snapshot for Ehci {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// A port whose device the save did not carry, such as a host's, is
    /// found empty, so the guest sees its device leave.
    fn restore(&self, state: State) -> Result<()> {
        let mut current = self.state.lock().unwrap();
        *current = state;
        let devices = self.devices.lock().unwrap().clone();
        for (port, device) in devices.iter().enumerate() {
            if device.is_none() && current.ports[port] & PORT_CONNECTED != 0 {
                Self::connect(&mut current, port, false);
            }
        }
        self.update_interrupt(&current);
        if current.command & CMD_RUN != 0 {
            self.arm();
        }
        Ok(())
    }
}
