use crate::{
    Result,
    bus::Device,
    clock::Clock,
    device::{
        pci::{self, Bar, Context, Dma, Identity, Link, PciDevice, Vendor},
        reply,
        usb::{
            Ports, Speed, UsbDevice,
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

pub const PORTS: usize = 2;
const SIZE: u64 = 0x20;
const FRAME: u64 = 1_000_000;
/// List entries one frame follows at most; a schedule longer than any
/// guest's is cut here rather than holding the controller.
const BUDGET: usize = 1024;

const CMD: u64 = 0;
const STATUS: u64 = 2;
const INTERRUPTS: u64 = 4;
const FRAME_NUMBER: u64 = 6;
const FRAME_LIST: u64 = 8;
const START_OF_FRAME: u64 = 0xc;
const PORT: u64 = 0x10;

const CMD_RUN: u16 = 1;
const CMD_RESET: u16 = 1 << 1;
const CMD_GLOBAL_RESET: u16 = 1 << 2;
const STATUS_INTERRUPT: u16 = 1;
const STATUS_ERROR: u16 = 1 << 1;
const STATUS_RESUME: u16 = 1 << 2;
const STATUS_HALTED: u16 = 1 << 5;
const ENABLE_ERROR: u16 = 1;
const ENABLE_RESUME: u16 = 1 << 1;
const ENABLE_COMPLETE: u16 = 1 << 2;
const ENABLE_SHORT: u16 = 1 << 3;

const PORT_CONNECTED: u16 = 1;
const PORT_CONNECT_CHANGE: u16 = 1 << 1;
const PORT_ENABLED: u16 = 1 << 2;
const PORT_ENABLE_CHANGE: u16 = 1 << 3;
const PORT_LOW_SPEED: u16 = 1 << 8;
/// Reads as one.
const PORT_RESERVED: u16 = 1 << 7;
const PORT_RESET: u16 = 1 << 9;
const PORT_CHANGES: u16 = PORT_CONNECT_CHANGE | PORT_ENABLE_CHANGE;
const PORT_READ_ONLY: u16 = 0x1bb;
/// What a read past the last port gives, without the reserved bit.
const NO_PORT: u16 = 0xff7f;

const LINK_END: u32 = 1;
const LINK_QUEUE: u32 = 1 << 1;
const LINK_DEPTH: u32 = 1 << 2;
const LINK_MASK: u32 = !0xf;

const TD_ACTIVE: u32 = 1 << 23;
const TD_STALLED: u32 = 1 << 22;
const TD_NAK: u32 = 1 << 19;
const TD_TIMEOUT: u32 = 1 << 18;
const TD_COMPLETE: u32 = 1 << 24;
const TD_SHORT: u32 = 1 << 29;
const TD_ERRORS: u32 = 0b11 << 27;

const PID_SETUP: u32 = 0x2d;
const PID_IN: u32 = 0x69;
const PID_OUT: u32 = 0xe1;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Frame {
    complete: bool,
    short: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    command: u16,
    status: u16,
    interrupts: u16,
    frame_number: u16,
    frame_list: u32,
    start_of_frame: u8,
    ports: [u16; PORTS],
    pipes: [Pipe; PORTS],
    pending: Frame,
    legacy: u16,
}

pub struct Options {
    pub devices: [Option<Arc<dyn UsbDevice>>; PORTS],
    pub queue: Arc<Queue>,
    /// The ICH9's function 0, which EHCI's function 7 joins, not the PIIX3's.
    pub ich9: bool,
}

pub struct Uhci {
    ich9: bool,
    dma: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    /// By port; taken after the state's lock, never before it.
    devices: Mutex<[Option<Arc<dyn UsbDevice>>; PORTS]>,
    state: Mutex<State>,
    timer: OnceLock<Timer>,
}

enum Step {
    Next,
    NextQueue,
}

fn connected(device: Option<&dyn UsbDevice>) -> u16 {
    match device {
        Some(device) if device.speed() == Speed::Low => {
            PORT_RESERVED | PORT_CONNECTED | PORT_CONNECT_CHANGE | PORT_LOW_SPEED
        }
        Some(_) => PORT_RESERVED | PORT_CONNECTED | PORT_CONNECT_CHANGE,
        None => PORT_RESERVED,
    }
}

impl Ports for Arc<Uhci> {
    fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        Uhci::plug(self, port, device);
    }
}

impl Uhci {
    fn initial(&self) -> State {
        let devices = self.devices.lock().unwrap();
        let ports = std::array::from_fn(|port| connected(devices[port].as_deref()));
        State {
            command: 0,
            status: STATUS_HALTED,
            interrupts: 0,
            frame_number: 0,
            frame_list: 0,
            start_of_frame: 64,
            ports,
            pipes: Default::default(),
            pending: Frame::default(),
            legacy: 0x2000,
        }
    }

    fn update_interrupt(&self, state: &State) {
        let enabled = state.interrupts;
        let level = (state.pending.complete && enabled & ENABLE_COMPLETE != 0)
            || (state.pending.short && enabled & ENABLE_SHORT != 0)
            || (state.status & STATUS_ERROR != 0 && enabled & ENABLE_ERROR != 0)
            || (state.status & STATUS_RESUME != 0 && enabled & ENABLE_RESUME != 0);
        self.link.interrupt(level);
    }

    fn arm(&self) {
        if let Some(timer) = self.timer.get() {
            timer.arm(self.clock.nanoseconds() + FRAME);
        }
    }

    fn reset(&self, state: &mut State) {
        let (legacy, ports) = (state.legacy, state.ports);
        *state = State {
            legacy,
            ports,
            ..self.initial()
        };
        if let Some(timer) = self.timer.get() {
            timer.cancel();
        }
        self.update_interrupt(state);
    }

    pub fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        if let Some(device) = &device {
            // Each frame looks for what a device has.
            device.set_wake(Arc::new(|| {}));
        }
        let status = connected(device.as_deref());
        self.devices.lock().unwrap()[port] = device;
        let mut state = self.state.lock().unwrap();
        Self::connect(&mut state, port, status);
    }

    fn connect(state: &mut State, port: usize, status: u16) {
        state.pipes[port].reset();
        let was = state.ports[port];
        let enable_change = match was & PORT_ENABLED {
            0 => was & PORT_ENABLE_CHANGE,
            _ => PORT_ENABLE_CHANGE,
        };
        state.ports[port] = status | PORT_CONNECT_CHANGE | enable_change;
    }

    fn tick(&self) {
        let mut state = self.state.lock().unwrap();
        if state.command & CMD_RUN == 0 {
            return;
        }
        self.frame(&mut state);
        let devices = self.devices.lock().unwrap().clone();
        for (pipe, device) in state.pipes.iter_mut().zip(&devices) {
            pipe.sweep(device.as_deref(), false);
        }
        state.frame_number = (state.frame_number + 1) & 0x7ff;
        self.update_interrupt(&state);
        self.arm();
    }

    fn frame(&self, state: &mut State) {
        let entry =
            u64::from(state.frame_list & !0xfff) + u64::from(state.frame_number & 0x3ff) * 4;
        let Ok(mut link) = self.dma.read_obj::<u32>(GuestAddress(entry)) else {
            return;
        };
        let mut queue: Option<(u32, u32)> = None;
        // Queues met since a transfer last moved: a guest's reclamation loop
        // comes back to one.
        let mut seen = Vec::new();
        for _ in 0..BUDGET {
            if link & LINK_END != 0 {
                match queue.take() {
                    Some((_, onward)) => {
                        link = onward;
                        continue;
                    }
                    None => return,
                }
            }
            let address = link & LINK_MASK;
            if link & LINK_QUEUE != 0 {
                if seen.contains(&address) {
                    return;
                }
                seen.push(address);
                let Some([onward, element]) = self.read::<2>(address) else {
                    return;
                };
                if element & LINK_END != 0 {
                    link = onward;
                    queue = None;
                } else {
                    link = element;
                    queue = Some((address, onward));
                }
                continue;
            }
            let Some([next, control, token, buffer]) = self.read::<4>(address) else {
                return;
            };
            let step = if control & TD_ACTIVE == 0 {
                Step::NextQueue
            } else {
                self.transfer(state, address, control, token, buffer)
            };
            match step {
                Step::NextQueue => match queue.take() {
                    Some((_, onward)) => link = onward,
                    None => link = next,
                },
                Step::Next => {
                    seen.clear();
                    link = next;
                    if let Some((head, onward)) = queue {
                        self.write(head + 4, next);
                        if next & LINK_DEPTH == 0 {
                            link = onward;
                            queue = None;
                        }
                    }
                }
            }
        }
    }

    fn read<const N: usize>(&self, address: u32) -> Option<[u32; N]>
    where
        [u32; N]: ByteValued,
    {
        self.dma.read_obj(GuestAddress(address.into())).ok()
    }

    fn write(&self, address: u32, value: u32) {
        let _ = self.dma.write_obj(value, GuestAddress(address.into()));
    }

    fn port(&self, state: &State, address: u8) -> Option<(usize, Arc<dyn UsbDevice>)> {
        let devices = self.devices.lock().unwrap();
        (0..PORTS).find_map(|port| {
            let device = devices[port].as_ref()?;
            let enabled = state.ports[port] & PORT_ENABLED != 0;
            (enabled && state.pipes[port].address() == address).then(|| (port, Arc::clone(device)))
        })
    }

    fn transfer(
        &self,
        state: &mut State,
        descriptor: u32,
        control: u32,
        token: u32,
        buffer: u32,
    ) -> Step {
        let (pid, address) = (token & 0xff, (token >> 8) as u8 & 0x7f);
        let endpoint = (token >> 15) as u8 & 0xf;
        let limit = (((token >> 21) + 1) & 0x7ff) as usize;
        let at = GuestAddress(buffer.into());
        let Some((port, device)) = self.port(state, address) else {
            return self.failed(state, descriptor, control, TD_TIMEOUT);
        };
        let device = &*device;
        let pipe = &mut state.pipes[port];
        // The frame list holds every queue.
        let visit = Visit {
            descriptor,
            asynchronous: false,
        };
        let mut data = vec![0; limit];
        let outcome = match pid {
            PID_SETUP => {
                let mut setup = [0; 8];
                if limit != 8 || self.dma.read_slice(&mut setup, at).is_err() {
                    return self.failed(state, descriptor, control, TD_TIMEOUT);
                }
                pipe.setup(device, setup);
                Outcome::Done(8)
            }
            PID_OUT => {
                if self.dma.read_slice(&mut data, at).is_err() {
                    return self.failed(state, descriptor, control, TD_TIMEOUT);
                }
                pipe.output(device, endpoint, &data, visit)
            }
            PID_IN => pipe.input(device, endpoint, &mut data, visit),
            _ => return self.failed(state, descriptor, control, TD_TIMEOUT),
        };
        match outcome {
            Outcome::Nak => {
                self.write(descriptor + 4, control | TD_NAK);
                Step::NextQueue
            }
            Outcome::Stall => self.failed(state, descriptor, control, TD_STALLED),
            Outcome::Error => self.failed(state, descriptor, control, TD_TIMEOUT),
            Outcome::Done(length) => {
                if pid == PID_IN && length != 0 {
                    let _ = self.dma.write_slice(&data[..length], at);
                }
                let actual = (length as u32).wrapping_sub(1) & 0x7ff;
                let control = control & !(TD_ACTIVE | TD_NAK | 0x7ff) | actual;
                self.write(descriptor + 4, control);
                if control & TD_COMPLETE != 0 {
                    state.pending.complete = true;
                    state.status |= STATUS_INTERRUPT;
                }
                if pid == PID_IN && length < limit && control & TD_SHORT != 0 {
                    state.pending.short = true;
                    state.status |= STATUS_INTERRUPT;
                    return Step::NextQueue;
                }
                Step::Next
            }
        }
    }

    fn failed(&self, state: &mut State, descriptor: u32, control: u32, error: u32) -> Step {
        let control = control & !(TD_ACTIVE | TD_ERRORS | TD_NAK) | error;
        self.write(descriptor + 4, control);
        state.status |= STATUS_ERROR;
        if control & TD_COMPLETE != 0 {
            state.pending.complete = true;
            state.status |= STATUS_INTERRUPT;
        }
        Step::NextQueue
    }

    fn write_command(&self, state: &mut State, value: u16) {
        if value & CMD_GLOBAL_RESET != 0 {
            let devices = self.devices.lock().unwrap().clone();
            for (index, device) in devices.iter().enumerate() {
                if let Some(device) = device {
                    device.reset();
                    state.pipes[index].reset();
                }
            }
            state.ports = self.initial().ports;
            self.reset(state);
            return;
        }
        if value & CMD_RESET != 0 {
            self.reset(state);
            return;
        }
        let started = value & CMD_RUN != 0 && state.command & CMD_RUN == 0;
        state.command = value;
        if value & CMD_RUN == 0 {
            state.status |= STATUS_HALTED;
        } else {
            state.status &= !STATUS_HALTED;
        }
        if started {
            self.arm();
        }
    }

    fn write_port(&self, state: &mut State, index: usize, mut value: u16) {
        let port = state.ports[index];
        if value & PORT_RESET != 0
            && port & PORT_RESET == 0
            && let Some(device) = &self.devices.lock().unwrap()[index]
        {
            device.reset();
            state.pipes[index].reset();
        }
        if port & PORT_CONNECTED == 0 {
            value &= !PORT_ENABLED;
        }
        let port = port & PORT_READ_ONLY | value & !PORT_READ_ONLY;
        state.ports[index] = port & !(value & PORT_CHANGES);
    }
}

impl Device for Uhci {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let value = match offset {
            CMD => state.command.into(),
            STATUS => state.status.into(),
            INTERRUPTS => state.interrupts.into(),
            FRAME_NUMBER => state.frame_number.into(),
            FRAME_LIST => u64::from(state.frame_list),
            START_OF_FRAME => state.start_of_frame.into(),
            PORT.. => match ((offset - PORT) / 2) as usize {
                index if index < PORTS => state.ports[index].into(),
                _ => NO_PORT.into(),
            },
            _ => 0xffff,
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = value(data);
        let word = value as u16;
        let mut state = self.state.lock().unwrap();
        match offset {
            CMD => self.write_command(&mut state, word),
            STATUS => {
                state.status &= !word | STATUS_HALTED;
                if word & STATUS_INTERRUPT != 0 {
                    state.pending = Frame::default();
                }
            }
            INTERRUPTS => state.interrupts = word,
            FRAME_NUMBER if state.command & CMD_RUN == 0 => state.frame_number = word & 0x7ff,
            FRAME_LIST => state.frame_list = value as u32 & !0xfff,
            START_OF_FRAME => state.start_of_frame = value as u8,
            PORT.. if (((offset - PORT) / 2) as usize) < PORTS => {
                self.write_port(&mut state, ((offset - PORT) / 2) as usize, word);
            }
            _ => {}
        }
        self.update_interrupt(&state);
    }
}

/// The USB release number and the legacy support register, which guests take
/// over from the firmware.
impl Vendor for Uhci {
    fn read_vendor(&self, offset: u16) -> u32 {
        match offset & !3 {
            0x60 => 0x10,
            0xc0 => self.state.lock().unwrap().legacy.into(),
            _ => 0,
        }
    }

    fn write_vendor(&self, offset: u16, value: u32, mask: u32) {
        if offset & !3 == 0xc0 {
            let mut state = self.state.lock().unwrap();
            let current = u32::from(state.legacy);
            // The upper status bits clear on a written one; nothing sets them.
            state.legacy = (current & !mask | value & mask) as u16;
        }
    }
}

impl PciDevice for Uhci {
    type Options = Options;
    const IDENTITY: Identity = Identity {
        vendor: 0x8086,
        device: 0x7020,
        revision: 0x01,
        class: 0x0c_03_00,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };
    const PIN: u8 = 4;

    fn identity(&self) -> Identity {
        match self.ich9 {
            true => Identity {
                device: 0x2934,
                revision: 0x03,
                ..Self::IDENTITY
            },
            false => Self::IDENTITY,
        }
    }

    fn multifunction(&self) -> bool {
        self.ich9
    }

    fn build(context: Context, options: Options) -> Result<Arc<Self>> {
        let uhci = Arc::new(Self {
            ich9: options.ich9,
            dma: context.dma,
            link: context.link,
            clock: context.clock,
            devices: Mutex::new(options.devices),
            state: Mutex::default(),
            timer: OnceLock::new(),
        });
        *uhci.state.lock().unwrap() = uhci.initial();
        for device in uhci.devices.lock().unwrap().iter().flatten() {
            // Each frame looks for what a device has.
            device.set_wake(Arc::new(|| {}));
        }
        let weak: Weak<Self> = Arc::downgrade(&uhci);
        let _ = uhci.timer.set(options.queue.timer(move || {
            if let Some(uhci) = weak.upgrade() {
                uhci.tick();
            }
        }));
        Ok(uhci)
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        Some(Arc::clone(self) as _)
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(4, Bar::Io(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

impl Snapshot for Uhci {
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
                Self::connect(&mut current, port, connected(None));
            }
        }
        self.update_interrupt(&current);
        if current.command & CMD_RUN != 0 {
            self.arm();
        }
        Ok(())
    }
}
