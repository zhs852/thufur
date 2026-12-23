//! The xHCI 1.0 controller: four USB 2.0 ports and four USB 3.0 ports, 32
//! device slots, 32-byte contexts, one interrupter on INTx and no streams.
//! Doorbells run their ring on the ringing thread as far as the device
//! answers at once. A TD the device leaves pending stays at the head of its
//! ring until the device wakes the controller, which runs the device's rings
//! again, or, for bulk IN, until a bulk OUT transfer to the device completes;
//! stopping the endpoint gives the TD back and cancels it at the device. An
//! isochronous endpoint's device instead takes every TD the driver queued, a
//! packet each, and sets their pace. While events wait for room in the event
//! ring, no command or TD runs, until the driver moves its dequeue pointer.
mod ring;

use crate::device::{
    pci::{self, Bar, Context, Dma, Identity, Link, PciDevice},
    reply,
    usb::{IN, Packet, RUN, Reply, Run, Setup, Speed, UsbDevice},
    value,
};
use crate::{
    Result,
    bus::Device,
    clock::Clock,
    memory::{ByteValued, GuestAddress},
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use ring::{EventRing, Ring, Td, Trb};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    mem,
    sync::{Arc, Mutex, Weak},
};

const SIZE: u64 = 0x4000;
/// Ports 1–4 are USB 2.0 and 5–8 USB 3.0.
pub const PORTS: usize = 8;
const USB2_PORTS: usize = 4;
/// The first USB 3.0 port, 0-based.
pub const USB3_PORT: usize = USB2_PORTS;
/// The Thufur Tools carrier's port, the second USB 3 port.
pub const USB3_TOOLS: usize = USB3_PORT + 1;
const SLOTS: usize = 32;
/// Endpoint contexts per slot, by device context index 1–31.
const ENDPOINTS: usize = 31;
/// The most commands one ring of the doorbell runs, and the most TDs one
/// run of an endpoint does, as in QEMU; the rest waits for the next
/// doorbell. A driver waits for each command and rings for each TD it
/// queues, so only a ring that links back into itself reaches these.
const COMMAND_LIMIT: usize = 256;
const TRANSFER_LIMIT: usize = 256;
/// The most isochronous TDs a device takes ahead on one endpoint.
const PACKET_LIMIT: usize = 1024;
/// The most bytes a service interval moves, at SuperSpeed.
const PACKET_SIZE: usize = 48 * 1024;

const OPERATIONAL: u64 = 0x40;
const PORT_REGISTERS: u64 = OPERATIONAL + 0x400;
const RUNTIME: u64 = 0x1000;
const DOORBELLS: u64 = 0x2000;
const PROTOCOLS: u64 = 0x20;

const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const CMD_CSS: u32 = 1 << 8;
const CMD_CRS: u32 = 1 << 9;
const CMD_WRITABLE: u32 = 0x0000_3f0d;
const STS_HALTED: u32 = 1 << 0;
const STS_EINT: u32 = 1 << 3;
const STS_PCD: u32 = 1 << 4;
const STS_SRE: u32 = 1 << 10;
const STS_CLEAR: u32 = 1 << 2 | STS_EINT | STS_PCD | STS_SRE;
const CRCR_STOP: u64 = 0b110;
const CRCR_RUNNING: u64 = 1 << 3;
const IMAN_IP: u32 = 1 << 0;
const IMAN_IE: u32 = 1 << 1;
const ERDP_EHB: u64 = 1 << 3;

const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PP: u32 = 1 << 9;
const PORT_LWS: u32 = 1 << 16;
/// The device on the port cannot be removed.
const PORT_DR: u32 = 1 << 30;
/// Change bits, written as one to clear: connect, enable, warm reset,
/// over-current, reset, link state and config error.
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_CSC: u32 = 1 << 17;
const PORT_PRC: u32 = 1 << 21;
const PORT_PLC: u32 = 1 << 22;
/// Port indicator control and the wake enables.
const PORT_WRITABLE: u32 = 0b11 << 14 | 0b111 << 25;
const PORT_WPR: u32 = 1 << 31;
const PLS_U0: u32 = 0;
const PLS_U3: u32 = 3;
const PLS_RX_DETECT: u32 = 5;
const PLS_POLLING: u32 = 7;
const PLS_RESUME: u32 = 15;

const SUCCESS: u32 = 1;
const TRANSACTION_ERROR: u32 = 4;
const TRB_ERROR: u32 = 5;
const STALL: u32 = 6;
const NO_SLOTS: u32 = 9;
const SLOT_NOT_ENABLED: u32 = 11;
const ENDPOINT_NOT_ENABLED: u32 = 12;
const SHORT_PACKET: u32 = 13;
const RING_UNDERRUN: u32 = 14;
const RING_OVERRUN: u32 = 15;
const PARAMETER_ERROR: u32 = 17;
const CONTEXT_STATE_ERROR: u32 = 19;
const COMMAND_RING_STOPPED: u32 = 24;
const STOPPED_LENGTH_INVALID: u32 = 27;

/// Slot states in the slot context.
const SLOT_DEFAULT: u32 = 1;
const SLOT_ADDRESSED: u32 = 2;
const SLOT_CONFIGURED: u32 = 3;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
enum EndpointState {
    #[default]
    Disabled,
    Running,
    Halted,
    Stopped,
}

impl EndpointState {
    fn context(self) -> u32 {
        match self {
            Self::Disabled => 0,
            Self::Running => 1,
            Self::Halted => 2,
            Self::Stopped => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Endpoint {
    state: EndpointState,
    /// The endpoint type from its context: 1 isochronous OUT, 2 bulk OUT,
    /// 3 interrupt OUT, 4 control, 5 isochronous IN, 6 bulk IN, 7 interrupt
    /// IN.
    kind: u32,
    ring: Ring,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Slot {
    enabled: bool,
    /// The output device context.
    context: u64,
    /// The root hub port, 1-based. Zero until addressed or after unplug.
    port: u8,
    endpoints: [Endpoint; ENDPOINTS],
    /// The TDs the device took on isochronous endpoints, by context index,
    /// each with the ring after it. A restored endpoint gives them again.
    #[serde(skip)]
    taken: BTreeMap<usize, VecDeque<(Td, Ring)>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Interrupter {
    iman: u32,
    imod: u32,
    erdp: u64,
    events: EventRing,
    /// Events waiting for room in the event ring.
    waiting: VecDeque<Trb>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct State {
    command: u32,
    status: u32,
    dnctrl: u32,
    config: u32,
    dcbaap: u64,
    commands: Ring,
    commands_running: bool,
    ports: [u32; PORTS],
    port_pm: [u32; PORTS],
    interrupter: Interrupter,
    slots: Vec<Slot>,
}

pub struct Xhci {
    memory: Dma,
    link: Arc<Link>,
    clock: Arc<Clock>,
    /// By port; replaced only under the state lock.
    devices: Mutex<[Option<Arc<dyn UsbDevice>>; PORTS]>,
    state: Mutex<State>,
    /// The event ring as Save State left it, which Restore State takes back
    /// after the guest's driver rewrote the segment table. A machine saved
    /// meanwhile has none, and its Restore State fails, as after power loss.
    saved_events: Mutex<Option<EventRing>>,
}

/// A port's status after a reset or a plug: connected or not, and a
/// SuperSpeed link trained to U0 and enabled.
fn port_status(port: usize, device: Option<&dyn UsbDevice>) -> u32 {
    let fixed = |device: &dyn UsbDevice| if device.built_in() { PORT_DR } else { 0 };
    match device {
        Some(device) if port < USB2_PORTS => {
            PORT_CCS
                | PORT_PP
                | PORT_CSC
                | PLS_POLLING << 5
                | speed(device.speed()) << 10
                | fixed(device)
        }
        Some(device) => {
            PORT_CCS
                | PORT_PED
                | PORT_PP
                | PORT_CSC
                | PLS_U0 << 5
                | speed(device.speed()) << 10
                | fixed(device)
        }
        None => PORT_PP | PORT_CSC | PLS_RX_DETECT << 5,
    }
}

/// Has `device` wake the controller's service of `port`.
fn waking(xhci: &Weak<Xhci>, port: usize, device: &Arc<dyn UsbDevice>) {
    let xhci = xhci.clone();
    device.set_wake(Arc::new(move || {
        if let Some(xhci) = xhci.upgrade() {
            xhci.wake(port);
        }
    }));
}

fn speed(speed: Speed) -> u32 {
    match speed {
        Speed::Full => 1,
        Speed::Low => 2,
        Speed::High => 3,
        Speed::Super => 4,
    }
}

/// The endpoint address of device context index `dci`: 0 for the default
/// pipe, odd indices IN.
fn endpoint_address(dci: usize) -> u8 {
    let number = (dci / 2) as u8;
    match dci {
        1 => 0,
        _ if dci % 2 == 1 => IN | number,
        _ => number,
    }
}

/// The room of a TD's data TRBs.
fn data_length(td: &[(u64, Trb)]) -> usize {
    let data = td.iter().filter(|(_, trb)| trb.has_data());
    data.map(|(_, trb)| trb.length()).sum()
}

impl Xhci {
    fn new(
        memory: Dma,
        link: Arc<Link>,
        clock: Arc<Clock>,
        devices: [Option<Arc<dyn UsbDevice>>; PORTS],
    ) -> Arc<Self> {
        let xhci = Arc::new_cyclic(|this: &Weak<Self>| {
            for (port, device) in devices.iter().enumerate() {
                if let Some(device) = device {
                    waking(this, port, device);
                }
            }
            Self {
                memory,
                link,
                clock,
                devices: Mutex::new(devices),
                state: Mutex::default(),
                saved_events: Mutex::default(),
            }
        });
        xhci.reset(&mut xhci.state.lock().unwrap());
        xhci
    }

    fn reset(&self, state: &mut State) {
        *self.saved_events.lock().unwrap() = None;
        *state = State {
            status: STS_HALTED,
            slots: vec![Slot::default(); SLOTS + 1],
            ..State::default()
        };
        for (port, device) in self.devices.lock().unwrap().iter().enumerate() {
            state.ports[port] = port_status(port, device.as_deref());
        }
        self.update_interrupt(state);
    }

    /// Plugs `device` into `port` (0-based) in place of what it held, which
    /// the guest sees as a connect status change.
    pub fn plug(self: &Arc<Self>, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        if let Some(device) = &device {
            waking(&Arc::downgrade(self), port, device);
        }
        let mut state = self.state.lock().unwrap();
        // The guest can disable a slot after a new device has arrived.
        // Its pending transfers belong to the previous connection.
        for slot in &mut state.slots {
            if usize::from(slot.port) == port + 1 {
                slot.port = 0;
            }
        }
        state.ports[port] = port_status(port, device.as_deref());
        self.devices.lock().unwrap()[port] = device;
        self.port_event(&mut state, port);
    }

    fn update_interrupt(&self, state: &State) {
        let iman = state.interrupter.iman;
        self.link
            .interrupt(state.command & CMD_INTE != 0 && iman & IMAN_IE != 0 && iman & IMAN_IP != 0);
    }

    fn event(&self, state: &mut State, trb: Trb) {
        state.interrupter.waiting.push_back(trb);
        self.post(state);
    }

    /// Queues an event that tells nothing new while the same one waits: a
    /// port's change, which its status holds, or a stopped command ring. A
    /// driver that never frees the event ring could repeat these without
    /// end.
    fn event_once(&self, state: &mut State, trb: Trb) {
        if !state.interrupter.waiting.contains(&trb) {
            self.event(state, trb);
        }
    }

    /// Posts the waiting events once the driver made room for them, and
    /// runs again what stopped for want of it.
    fn made_room(&self, state: &mut State) {
        let stalled = !state.interrupter.waiting.is_empty();
        self.post(state);
        if stalled && state.interrupter.waiting.is_empty() {
            if state.commands_running {
                self.run_commands(state);
            }
            self.run_endpoints(state, None);
        }
    }

    /// Moves waiting events into the event ring and raises the interrupt.
    fn post(&self, state: &mut State) {
        let interrupter = &mut state.interrupter;
        while let Some(&trb) = interrupter.waiting.front() {
            if !interrupter.events.push(&self.memory, trb, interrupter.erdp) {
                break;
            }
            interrupter.waiting.pop_front();
        }
        if interrupter.events.pending(interrupter.erdp)
            && interrupter.erdp & ERDP_EHB == 0
            && interrupter.iman & IMAN_IE != 0
        {
            interrupter.iman |= IMAN_IP;
            interrupter.erdp |= ERDP_EHB;
            state.status |= STS_EINT;
        }
        self.update_interrupt(state);
    }

    fn port_event(&self, state: &mut State, port: usize) {
        state.status |= STS_PCD;
        if state.command & CMD_RUN != 0 {
            let id = (port as u64 + 1) << 24;
            self.event_once(
                state,
                Trb::new(ring::PORT_STATUS_CHANGE, id, SUCCESS << 24, 0),
            );
        }
    }

    fn read_dwords<const N: usize>(&self, address: u64) -> Option<[u32; N]>
    where
        [u32; N]: ByteValued,
    {
        self.memory.read_obj(GuestAddress(address)).ok()
    }

    fn write_dwords(&self, address: u64, dwords: &[u32]) {
        let bytes: Vec<u8> = dwords.iter().flat_map(|d| d.to_le_bytes()).collect();
        // An unreachable context only loses the driver's view of it.
        let _ = self.memory.write_slice(&bytes, GuestAddress(address));
    }

    /// Writes an endpoint's state and dequeue pointer to its output context.
    fn store_endpoint(&self, slot: &Slot, dci: usize) {
        let address = slot.context + 32 * dci as u64;
        let Some(mut context) = self.read_dwords::<8>(address) else {
            return;
        };
        let endpoint = &slot.endpoints[dci - 1];
        context[0] = context[0] & !0b111 | endpoint.state.context();
        let pointer = endpoint.ring.pointer();
        (context[2], context[3]) = (pointer as u32, (pointer >> 32) as u32);
        self.write_dwords(address, &context);
    }

    /// Writes the slot state and device address to the output slot context.
    fn store_slot(&self, slot: &Slot, state: u32, address: u8) {
        let Some(mut context) = self.read_dwords::<8>(slot.context) else {
            return;
        };
        context[3] = state << 27 | u32::from(address);
        self.write_dwords(slot.context, &context);
    }

    fn slot_state(&self, slot: &Slot) -> u32 {
        self.read_dwords::<8>(slot.context)
            .map_or(0, |context| context[3] >> 27)
    }

    fn run_commands(&self, state: &mut State) {
        state.commands_running = true;
        for _ in 0..COMMAND_LIMIT {
            if state.command & CMD_RUN == 0 || !state.interrupter.waiting.is_empty() {
                break;
            }
            let Some((address, trb, next)) = state.commands.next(&self.memory) else {
                break;
            };
            state.commands = next;
            let (code, slot) = self.command(state, &trb);
            self.event(
                state,
                Trb::new(
                    ring::COMMAND_COMPLETION,
                    address,
                    code << 24,
                    (slot as u32) << 24,
                ),
            );
        }
    }

    fn command(&self, state: &mut State, trb: &Trb) -> (u32, usize) {
        let id = (trb.control >> 24) as usize;
        let slot_ok = (1..=SLOTS).contains(&id) && state.slots[id].enabled;
        let code = match trb.kind() {
            ring::NO_OP_COMMAND => SUCCESS,
            ring::ENABLE_SLOT => {
                let limit = (state.config as usize & 0xff).min(SLOTS);
                return match (1..=limit).find(|&id| !state.slots[id].enabled) {
                    Some(id) => {
                        state.slots[id] = Slot {
                            enabled: true,
                            ..Slot::default()
                        };
                        (SUCCESS, id)
                    }
                    None => (NO_SLOTS, 0),
                };
            }
            _ if !slot_ok => SLOT_NOT_ENABLED,
            ring::DISABLE_SLOT => {
                self.cancel(&mut state.slots[id], 1..=ENDPOINTS);
                state.slots[id] = Slot::default();
                SUCCESS
            }
            ring::ADDRESS_DEVICE => self.address_device(state, id, trb),
            ring::CONFIGURE_ENDPOINT => self.configure_endpoint(state, id, trb),
            ring::EVALUATE_CONTEXT => self.evaluate_context(state, id, trb),
            ring::RESET_ENDPOINT | ring::STOP_ENDPOINT | ring::SET_DEQUEUE => {
                self.endpoint_command(state, id, trb)
            }
            ring::RESET_DEVICE => {
                let slot = &mut state.slots[id];
                for endpoint in &mut slot.endpoints[1..] {
                    *endpoint = Endpoint::default();
                }
                slot.taken.clear();
                let slot = slot.clone();
                for dci in 2..=ENDPOINTS {
                    self.store_endpoint(&slot, dci);
                }
                self.store_slot(&slot, SLOT_DEFAULT, 0);
                if let Some(device) = self.device(&slot) {
                    device.reset();
                }
                SUCCESS
            }
            _ => TRB_ERROR,
        };
        (code, id)
    }

    fn device(&self, slot: &Slot) -> Option<Arc<dyn UsbDevice>> {
        let port = usize::from(slot.port).checked_sub(1)?;
        self.devices.lock().unwrap().get(port)?.clone()
    }

    fn address_device(&self, state: &mut State, id: usize, trb: &Trb) -> u32 {
        let input = trb.parameter & !0xf;
        let block = trb.control & 1 << 9 != 0;
        let (Some(control), Some(slot_context), Some(ep0)) = (
            self.read_dwords::<2>(input),
            self.read_dwords::<8>(input + 0x20),
            self.read_dwords::<8>(input + 0x40),
        ) else {
            return TRB_ERROR;
        };
        if control[1] & 0b11 != 0b11 {
            return PARAMETER_ERROR;
        }
        let port = (slot_context[1] >> 16 & 0xff) as usize;
        if !(1..=PORTS).contains(&port)
            || self.devices.lock().unwrap()[port - 1].is_none()
            || state.ports[port - 1] & PORT_PED == 0
        {
            return TRANSACTION_ERROR;
        }
        let current = if state.slots[id].context == 0 {
            0
        } else {
            self.slot_state(&state.slots[id])
        };
        if current >= SLOT_ADDRESSED || current == SLOT_DEFAULT && block {
            return CONTEXT_STATE_ERROR;
        }
        let Some(output) = self
            .memory
            .read_obj::<u64>(GuestAddress(state.dcbaap + 8 * id as u64))
            .ok()
        else {
            return TRB_ERROR;
        };
        let slot = &mut state.slots[id];
        (slot.context, slot.port) = (output & !0x3f, port as u8);
        slot.endpoints[0] = Endpoint {
            state: EndpointState::Running,
            kind: ep0[1] >> 3 & 0b111,
            ring: Ring::at(u64::from(ep0[2]) | u64::from(ep0[3]) << 32),
        };
        let (state_value, address) = if block {
            (SLOT_DEFAULT, 0)
        } else {
            (SLOT_ADDRESSED, id as u8)
        };
        let mut slot_out = slot_context;
        slot_out[3] = state_value << 27 | u32::from(address);
        let mut ep0_out = ep0;
        ep0_out[0] = ep0_out[0] & !0b111 | EndpointState::Running.context();
        self.write_dwords(slot.context, &slot_out);
        self.write_dwords(slot.context + 0x20, &ep0_out);
        SUCCESS
    }

    fn configure_endpoint(&self, state: &mut State, id: usize, trb: &Trb) -> u32 {
        let slot = &mut state.slots[id];
        let current = if slot.context == 0 {
            0
        } else {
            self.slot_state(slot)
        };
        if current < SLOT_ADDRESSED {
            return CONTEXT_STATE_ERROR;
        }
        let deconfigure = trb.control & 1 << 9 != 0;
        let input = trb.parameter & !0xf;
        let control = if deconfigure {
            [0b1111_1111_1111_1111_1111_1111_1111_1100, 0]
        } else {
            match self.read_dwords::<2>(input) {
                Some(control) => control,
                None => return TRB_ERROR,
            }
        };
        let named = control[0] | control[1];
        self.cancel(slot, (2..=ENDPOINTS).filter(|dci| named & 1 << dci != 0));
        for dci in 2..=ENDPOINTS {
            if control[0] & 1 << dci != 0 {
                slot.endpoints[dci - 1] = Endpoint::default();
                self.store_endpoint(slot, dci);
            }
            if control[1] & 1 << dci != 0 {
                let Some(mut context) = self.read_dwords::<8>(input + 0x20 + 32 * dci as u64)
                else {
                    return TRB_ERROR;
                };
                slot.endpoints[dci - 1] = Endpoint {
                    state: EndpointState::Running,
                    kind: context[1] >> 3 & 0b111,
                    ring: Ring::at(u64::from(context[2]) | u64::from(context[3]) << 32),
                };
                context[0] = context[0] & !0b111 | EndpointState::Running.context();
                self.write_dwords(slot.context + 32 * dci as u64, &context);
            }
        }
        let Some(mut slot_out) = self.read_dwords::<8>(slot.context) else {
            return TRB_ERROR;
        };
        if control[1] & 1 != 0
            && let Some(slot_in) = self.read_dwords::<1>(input + 0x20)
        {
            // Context Entries.
            slot_out[0] = slot_out[0] & !(0x1f << 27) | slot_in[0] & 0x1f << 27;
        }
        let configured = slot.endpoints[1..]
            .iter()
            .any(|endpoint| endpoint.state != EndpointState::Disabled);
        let slot_state = if configured {
            SLOT_CONFIGURED
        } else {
            SLOT_ADDRESSED
        };
        slot_out[3] = slot_out[3] & 0xff | slot_state << 27;
        self.write_dwords(slot.context, &slot_out);
        SUCCESS
    }

    fn evaluate_context(&self, state: &mut State, id: usize, trb: &Trb) -> u32 {
        let slot = &state.slots[id];
        let input = trb.parameter & !0xf;
        let (Some(control), Some(slot_in), Some(ep0_in), Some(mut slot_out), Some(mut ep0_out)) = (
            self.read_dwords::<2>(input),
            self.read_dwords::<8>(input + 0x20),
            self.read_dwords::<8>(input + 0x40),
            self.read_dwords::<8>(slot.context),
            self.read_dwords::<8>(slot.context + 0x20),
        ) else {
            return TRB_ERROR;
        };
        if slot.context == 0 {
            return CONTEXT_STATE_ERROR;
        }
        if control[1] & 1 != 0 {
            // Max Exit Latency and Interrupter Target.
            slot_out[1] = slot_out[1] & !0xffff | slot_in[1] & 0xffff;
            slot_out[2] = slot_out[2] & !(0x3ff << 22) | slot_in[2] & 0x3ff << 22;
            self.write_dwords(slot.context, &slot_out);
        }
        if control[1] & 2 != 0 {
            // Max Packet Size.
            ep0_out[1] = ep0_out[1] & 0xffff | ep0_in[1] & 0xffff_0000;
            self.write_dwords(slot.context + 0x20, &ep0_out);
        }
        SUCCESS
    }

    fn endpoint_command(&self, state: &mut State, id: usize, trb: &Trb) -> u32 {
        let dci = (trb.control >> 16 & 0x1f) as usize;
        if dci == 0 {
            return TRB_ERROR;
        }
        let endpoint = state.slots[id].endpoints[dci - 1];
        let next = match (trb.kind(), endpoint.state) {
            (_, EndpointState::Disabled) => return ENDPOINT_NOT_ENABLED,
            (ring::RESET_ENDPOINT, EndpointState::Halted) => endpoint.ring,
            (ring::STOP_ENDPOINT, EndpointState::Running) => {
                // A TD the device has not answered is given back untouched.
                if let Some((td, _)) = self.next_td(&endpoint) {
                    self.cancel(&mut state.slots[id], [dci]);
                    self.transfer_event(state, id, dci, td[0].0, STOPPED_LENGTH_INVALID, 0, false);
                }
                endpoint.ring
            }
            (ring::SET_DEQUEUE, EndpointState::Stopped) => Ring::at(trb.parameter),
            _ => return CONTEXT_STATE_ERROR,
        };
        let slot = &mut state.slots[id];
        slot.endpoints[dci - 1] = Endpoint {
            state: EndpointState::Stopped,
            ring: next,
            ..endpoint
        };
        self.store_endpoint(slot, dci);
        SUCCESS
    }

    /// The TD at the head of an endpoint's ring, a whole control transfer
    /// on a control endpoint, and the ring after it.
    fn next_td(&self, endpoint: &Endpoint) -> Option<(Td, Ring)> {
        if endpoint.kind == 4 {
            endpoint.ring.transfer(&self.memory)
        } else {
            endpoint.ring.td(&self.memory)
        }
    }

    /// Cancels at the slot's device whatever its running endpoints `dcis`
    /// left pending.
    fn cancel(&self, slot: &mut Slot, dcis: impl IntoIterator<Item = usize>) {
        let Some(device) = self.device(slot) else {
            return;
        };
        for dci in dcis {
            slot.taken.remove(&dci);
            if slot.endpoints[dci - 1].state == EndpointState::Running {
                device.cancel(endpoint_address(dci));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn transfer_event(
        &self,
        state: &mut State,
        slot: usize,
        dci: usize,
        parameter: u64,
        code: u32,
        length: usize,
        event_data: bool,
    ) {
        let control = (slot as u32) << 24 | (dci as u32) << 16 | u32::from(event_data) << 2;
        let status = code << 24 | length as u32 & 0xff_ffff;
        self.event(
            state,
            Trb::new(ring::TRANSFER_EVENT, parameter, status, control),
        );
    }

    /// Reports a finished TD that moved `moved` bytes through its data TRBs,
    /// or whose packet the bus lost.
    fn complete(
        &self,
        state: &mut State,
        slot: usize,
        dci: usize,
        td: &[(u64, Trb)],
        moved: Option<usize>,
    ) {
        let code = |short| match moved {
            None => TRANSACTION_ERROR,
            Some(_) if short => SHORT_PACKET,
            Some(_) => SUCCESS,
        };
        let (mut left, mut accumulated) = (moved.unwrap_or(0), 0);
        let (mut short, mut reported) = (false, false);
        for &(address, trb) in td {
            match trb.kind() {
                _ if trb.has_data() => {
                    let chunk = trb.length().min(left);
                    left -= chunk;
                    accumulated += chunk;
                    let residual = trb.length() - chunk;
                    let first_short = residual > 0 && !short && moved.is_some();
                    short |= residual > 0;
                    let wanted = trb.flag(ring::IOC) || first_short && trb.flag(ring::ISP);
                    if wanted && !reported {
                        let code = code(short);
                        self.transfer_event(state, slot, dci, address, code, residual, false);
                        reported |= short;
                    }
                }
                ring::EVENT_DATA => {
                    if trb.flag(ring::IOC) {
                        let code = code(short);
                        self.transfer_event(
                            state,
                            slot,
                            dci,
                            trb.parameter,
                            code,
                            accumulated,
                            true,
                        );
                    }
                    accumulated = 0;
                }
                _ => {
                    if trb.flag(ring::IOC) {
                        self.transfer_event(state, slot, dci, address, SUCCESS, 0, false);
                    }
                }
            }
        }
    }

    /// Moves `data` to (IN) or from (OUT) the buffers of a TD's data TRBs.
    fn move_data(&self, td: &[(u64, Trb)], data: &mut [u8], to_guest: bool) -> bool {
        let mut at = 0;
        for (_, trb) in td {
            if !trb.has_data() || at == data.len() {
                continue;
            }
            let count = trb.length().min(data.len() - at);
            let chunk = &mut data[at..at + count];
            let ok = if to_guest {
                self.memory
                    .write_slice(chunk, GuestAddress(trb.parameter))
                    .is_ok()
            } else if trb.flag(ring::IDT) {
                // Immediate data is at most eight bytes; more is a TRB error.
                let immediate = trb.parameter.to_le_bytes();
                immediate
                    .get(..count)
                    .map(|bytes| chunk.copy_from_slice(bytes))
                    .is_some()
            } else {
                self.memory
                    .read_slice(chunk, GuestAddress(trb.parameter))
                    .is_ok()
            };
            if !ok {
                return false;
            }
            at += count;
        }
        true
    }

    fn halt(&self, state: &mut State, id: usize, dci: usize, address: u64, code: u32) {
        state.slots[id].endpoints[dci - 1].state = EndpointState::Halted;
        self.transfer_event(state, id, dci, address, code, 0, false);
        let slot = state.slots[id].clone();
        self.store_endpoint(&slot, dci);
    }

    /// The bytes a device's reply moved; `None` for a pending reply, which
    /// leaves the TD in place, or after halting the endpoint at the TRB at
    /// `at` for a failed one.
    fn moved(
        &self,
        state: &mut State,
        id: usize,
        dci: usize,
        at: u64,
        reply: Reply,
    ) -> Option<usize> {
        let code = match reply {
            Reply::Done(moved) => return Some(moved),
            Reply::Pending => return None,
            Reply::Stall => STALL,
            Reply::Error => TRANSACTION_ERROR,
        };
        self.halt(state, id, dci, at, code);
        None
    }

    /// Runs the TDs of an endpoint until it runs out of them or must wait.
    fn run_endpoint(&self, state: &mut State, id: usize, dci: usize) {
        if !(1..=SLOTS).contains(&id) || !(1..=ENDPOINTS).contains(&dci) {
            return;
        }
        // The driver reads the restart back from the context: FreeBSD stops
        // a running endpoint before moving its dequeue pointer.
        let endpoint = &mut state.slots[id].endpoints[dci - 1];
        if endpoint.state == EndpointState::Stopped {
            endpoint.state = EndpointState::Running;
            self.store_endpoint(&state.slots[id], dci);
        }
        let Some(device) = self.device(&state.slots[id]) else {
            return;
        };
        if matches!(state.slots[id].endpoints[dci - 1].kind, 1 | 5) {
            self.run_isochronous(state, id, dci, &*device);
            return;
        }
        for _ in 0..TRANSFER_LIMIT {
            if state.command & CMD_RUN == 0 || !state.interrupter.waiting.is_empty() {
                return;
            }
            let endpoint = state.slots[id].endpoints[dci - 1];
            if endpoint.state != EndpointState::Running {
                return;
            }
            let Some((td, next)) = self.next_td(&endpoint) else {
                return;
            };
            let total = data_length(&td);
            let moved = match endpoint.kind {
                _ if td[0].1.kind() == ring::NO_OP => 0,
                4 => {
                    let (address, setup) = td[0];
                    if setup.kind() != ring::SETUP || !setup.flag(ring::IDT) {
                        self.halt(state, id, dci, address, TRB_ERROR);
                        return;
                    }
                    let setup = Setup::from_bytes(setup.parameter.to_le_bytes());
                    let mut data = vec![0u8; usize::from(setup.length).min(total)];
                    if !setup.is_in() && !self.move_data(&td, &mut data, false) {
                        self.halt(state, id, dci, address, TRB_ERROR);
                        return;
                    }
                    // The stage that sees a failure: data, else status.
                    let stage = td
                        .iter()
                        .find(|(_, trb)| trb.kind() != ring::SETUP)
                        .map_or(address, |&(address, _)| address);
                    let reply = device.control(&setup, &mut data);
                    let Some(moved) = self.moved(state, id, dci, stage, reply) else {
                        return;
                    };
                    if setup.is_in() && !self.move_data(&td, &mut data[..moved], true) {
                        self.halt(state, id, dci, address, TRB_ERROR);
                        return;
                    }
                    moved
                }
                2 | 3 | 6 | 7 => {
                    let address = endpoint_address(dci);
                    let input = address & IN != 0;
                    let mut data = vec![0u8; total];
                    if !input && !self.move_data(&td, &mut data, false) {
                        self.halt(state, id, dci, td[0].0, TRB_ERROR);
                        return;
                    }
                    let reply = device.transfer(address, &mut data);
                    let Some(moved) = self.moved(state, id, dci, td[0].0, reply) else {
                        return;
                    };
                    let moved = moved.min(total);
                    if input && !self.move_data(&td, &mut data[..moved], true) {
                        self.halt(state, id, dci, td[0].0, TRB_ERROR);
                        return;
                    }
                    moved
                }
                _ => return,
            };
            state.slots[id].endpoints[dci - 1].ring = next;
            self.complete(state, id, dci, &td, Some(moved));
            // What the device took may give its waiting bulk IN TDs data.
            if endpoint.kind == 2 {
                for other in 2..=ENDPOINTS {
                    let waiting = state.slots[id].endpoints[other - 1];
                    if waiting.kind == 6 && waiting.state == EndpointState::Running {
                        self.run_endpoint(state, id, other);
                    }
                }
            }
        }
    }

    /// Reports the packets the device of an isochronous endpoint is done with
    /// and gives it the TDs the driver queued since.
    fn run_isochronous(&self, state: &mut State, id: usize, dci: usize, device: &dyn UsbDevice) {
        if state.command & CMD_RUN == 0
            || state.slots[id].endpoints[dci - 1].state != EndpointState::Running
        {
            return;
        }
        let address = endpoint_address(dci);
        let input = address & IN != 0;
        let mut taken = state.slots[id].taken.remove(&dci).unwrap_or_default();
        let ran = !taken.is_empty();
        while state.interrupter.waiting.is_empty()
            && let Some(mut run) = device.finished(address)
        {
            let mut rooms = run.data.as_mut_slice();
            for packet in run.packets {
                let Some((td, next)) = taken.pop_front() else {
                    break;
                };
                let (room, rest) = rooms.split_at_mut(packet.length);
                rooms = rest;
                let moved = packet
                    .moved
                    .filter(|&moved| !input || self.move_data(&td, &mut room[..moved], true));
                state.slots[id].endpoints[dci - 1].ring = next;
                self.complete(state, id, dci, &td, moved);
            }
        }
        let mut run = Run::default();
        for _ in taken.len()..PACKET_LIMIT {
            let endpoint = &mut state.slots[id].endpoints[dci - 1];
            let ring = taken.back().map_or(endpoint.ring, |&(_, ring)| ring);
            let Some((td, next)) = ring.td(&self.memory) else {
                break;
            };
            let (start, length) = (run.data.len(), data_length(&td));
            let valid = td[0].1.kind() == ring::ISOCH && length <= PACKET_SIZE;
            if valid {
                run.data.resize(start + length, 0);
            }
            if valid && (input || self.move_data(&td, &mut run.data[start..], false)) {
                run.packets.push(Packet {
                    length,
                    moved: None,
                });
                taken.push_back((td, next));
                if run.packets.len() == RUN {
                    device.queue(address, mem::take(&mut run));
                }
                continue;
            }
            run.data.truncate(start);
            // Any other TD waits for its turn at the head of the ring.
            if !taken.is_empty() {
                break;
            }
            let (at, trb) = td[0];
            if trb.kind() != ring::NO_OP {
                self.halt(state, id, dci, at, TRB_ERROR);
                return;
            }
            endpoint.ring = next;
            self.complete(state, id, dci, &td, Some(0));
        }
        if !run.packets.is_empty() {
            device.queue(address, run);
        }
        // Windows queues nothing more after a pause until it learns that the
        // ring ran empty.
        if ran && taken.is_empty() {
            let code = if input { RING_OVERRUN } else { RING_UNDERRUN };
            self.transfer_event(state, id, dci, 0, code, 0, false);
        }
        state.slots[id].taken.insert(dci, taken);
    }

    /// Runs the rings of the device on `port` (0-based) again, for the
    /// transfers it left pending.
    fn wake(&self, port: usize) {
        self.run_endpoints(&mut self.state.lock().unwrap(), Some(port));
    }

    /// Runs the running endpoints of the devices, or of the one on `port`.
    fn run_endpoints(&self, state: &mut State, port: Option<usize>) {
        for id in 1..=SLOTS {
            let slot = &state.slots[id];
            if !slot.enabled || port.is_some_and(|port| usize::from(slot.port) != port + 1) {
                continue;
            }
            for dci in 1..=ENDPOINTS {
                let endpoint = &state.slots[id].endpoints[dci - 1];
                if endpoint.state == EndpointState::Running {
                    self.run_endpoint(state, id, dci);
                }
            }
        }
    }

    fn reset_port(&self, state: &mut State, port: usize) {
        let mut portsc = state.ports[port];
        if portsc & PORT_CCS == 0 {
            return;
        }
        if let Some(device) = &self.devices.lock().unwrap()[port] {
            device.reset();
        }
        portsc &= !(0xf << 5 | PORT_PR);
        state.ports[port] = portsc | PORT_PED | PORT_PRC | PLS_U0 << 5;
        self.port_event(state, port);
    }

    fn write_port(&self, state: &mut State, port: usize, value: u32) {
        let before = state.ports[port];
        let mut portsc = before & !(value & PORT_CHANGES);
        if value & PORT_PED != 0 {
            portsc &= !PORT_PED;
        }
        portsc = portsc & !PORT_WRITABLE | value & PORT_WRITABLE;
        if value & PORT_LWS != 0 && portsc & PORT_PED != 0 {
            let current = portsc >> 5 & 0xf;
            let wanted = value >> 5 & 0xf;
            let next = match wanted {
                PLS_U0 | PLS_RESUME if current == PLS_U3 || current == PLS_RESUME => {
                    if wanted == PLS_U0 {
                        portsc |= PORT_PLC;
                    }
                    wanted
                }
                PLS_U3 | PLS_U0 => wanted,
                _ => current,
            };
            portsc = portsc & !(0xf << 5) | next << 5;
        }
        state.ports[port] = portsc;
        if value & (PORT_PR | if port >= USB2_PORTS { PORT_WPR } else { 0 }) != 0 {
            self.reset_port(state, port);
        } else if portsc & PORT_CHANGES & !before != 0 {
            self.port_event(state, port);
        }
    }

    fn write_command(&self, state: &mut State, value: u32) {
        if value & CMD_RESET != 0 {
            self.reset(state);
            return;
        }
        let was_running = state.command & CMD_RUN != 0;
        // Save and Restore State act once and read as zero; a halted
        // controller keeps everything else as it is.
        state.command = value & CMD_WRITABLE & !(CMD_CSS | CMD_CRS);
        if !was_running && value & CMD_RUN == 0 {
            let mut saved = self.saved_events.lock().unwrap();
            if value & CMD_CSS != 0 {
                *saved = Some(state.interrupter.events.clone());
            } else if value & CMD_CRS != 0 {
                match saved.take() {
                    Some(events) => state.interrupter.events = events,
                    None => state.status |= STS_SRE,
                }
            }
        }
        match (was_running, value & CMD_RUN != 0) {
            (false, true) => {
                state.status &= !STS_HALTED;
                for port in 0..PORTS {
                    if state.ports[port] & PORT_CHANGES != 0 {
                        self.port_event(state, port);
                    }
                }
            }
            (true, false) => {
                state.status |= STS_HALTED;
                state.commands_running = false;
            }
            _ => {}
        }
        self.update_interrupt(state);
    }

    fn write_crcr(&self, state: &mut State, value: u64, mask: u64) {
        if state.commands_running {
            if value & mask & CRCR_STOP != 0 {
                state.commands_running = false;
                let pointer = state.commands.dequeue;
                self.event_once(
                    state,
                    Trb::new(
                        ring::COMMAND_COMPLETION,
                        pointer,
                        COMMAND_RING_STOPPED << 24,
                        0,
                    ),
                );
            }
            return;
        }
        let pointer = state.commands.pointer() & !mask | value & mask;
        state.commands = Ring::at(pointer & !0x3e);
    }

    fn read_register(&self, state: &State, offset: u64) -> u32 {
        match offset {
            0x00 => 0x0100_0000 | OPERATIONAL as u32,
            0x04 => SLOTS as u32 | 1 << 8 | (PORTS as u32) << 24,
            // A segment table of up to sixteen entries.
            0x08 => 4 << 4,
            0x0c => 0,
            // 64-bit addressing; the protocol capabilities.
            0x10 => 1 | ((PROTOCOLS as u32) >> 2) << 16,
            0x14 => DOORBELLS as u32,
            0x18 => RUNTIME as u32,
            0x1c => 0,
            PROTOCOLS..OPERATIONAL => {
                let (index, word) = ((offset - PROTOCOLS) / 16, (offset - PROTOCOLS) % 16);
                let (major, first) = if index == 0 { (2, 1) } else { (3, 5) };
                match word {
                    0 => 2 | if index == 0 { 4 << 8 } else { 0 } | major << 24,
                    4 => u32::from_le_bytes(*b"USB "),
                    8 => first | 4 << 8,
                    _ => 0,
                }
            }
            0x40 => state.command,
            0x44 => state.status,
            // 4 KiB pages.
            0x48 => 1,
            0x54 => state.dnctrl,
            0x58 => {
                if state.commands_running {
                    CRCR_RUNNING as u32
                } else {
                    0
                }
            }
            0x70 => state.dcbaap as u32,
            0x74 => (state.dcbaap >> 32) as u32,
            0x78 => state.config,
            PORT_REGISTERS..RUNTIME => {
                let port = ((offset - PORT_REGISTERS) / 16) as usize;
                match ((offset - PORT_REGISTERS) % 16, port < PORTS) {
                    (0, true) => state.ports[port],
                    (4, true) => state.port_pm[port],
                    _ => 0,
                }
            }
            // Microframes of 125 µs.
            RUNTIME => (self.clock.nanoseconds() / 125_000) as u32 & 0x3fff,
            0x1020 => state.interrupter.iman,
            0x1024 => state.interrupter.imod,
            0x1028 => state.interrupter.events.segments,
            0x1030 => state.interrupter.events.table as u32,
            0x1034 => (state.interrupter.events.table >> 32) as u32,
            0x1038 => state.interrupter.erdp as u32,
            0x103c => (state.interrupter.erdp >> 32) as u32,
            _ => 0,
        }
    }

    /// Writes a register; `mask` selects the bits of a 64-bit register the
    /// access covers.
    fn write_register(&self, state: &mut State, offset: u64, value: u64, mask: u64) {
        let low = value as u32;
        match offset {
            0x40 => self.write_command(state, low),
            0x44 => {
                state.status &= !(low & STS_CLEAR);
            }
            0x54 => state.dnctrl = low & 0xffff,
            0x58 => self.write_crcr(state, value, mask),
            0x70 => state.dcbaap = (state.dcbaap & !mask | value & mask) & !0x3f,
            0x78 => state.config = low & 0x3ff,
            PORT_REGISTERS..RUNTIME => {
                let port = ((offset - PORT_REGISTERS) / 16) as usize;
                match ((offset - PORT_REGISTERS) % 16, port < PORTS) {
                    (0, true) => self.write_port(state, port, low),
                    (4, true) => state.port_pm[port] = low,
                    _ => {}
                }
            }
            0x1020 => {
                let interrupter = &mut state.interrupter;
                interrupter.iman = interrupter.iman & !(low & IMAN_IP) & !IMAN_IE | low & IMAN_IE;
                self.post(state);
            }
            0x1024 => state.interrupter.imod = low,
            0x1028 => state.interrupter.events.segments = low & 0xffff,
            0x1030 => {
                let events = &mut state.interrupter.events;
                events.table = (events.table & !mask | value & mask) & !0x3f;
                // Writing the table address, high half last, restarts the ring.
                if mask >> 32 != 0 {
                    events.start(&self.memory);
                }
            }
            0x1038 => {
                let interrupter = &mut state.interrupter;
                let busy = interrupter.erdp & ERDP_EHB != 0 && value & mask & ERDP_EHB == 0;
                let pointer = (interrupter.erdp & !mask | value & mask) & !ERDP_EHB;
                interrupter.erdp = pointer | if busy { ERDP_EHB } else { 0 };
                self.made_room(state);
            }
            DOORBELLS.. => {
                let target = ((offset - DOORBELLS) / 4) as usize;
                if target == 0 {
                    if low & 0xff == 0 {
                        self.run_commands(state);
                    }
                } else {
                    self.run_endpoint(state, target, (low & 0xff) as usize);
                }
            }
            _ => {}
        }
    }
}

/// The devices by port, 0-based; each wakes the controller when it has
/// data for an IN endpoint.
impl PciDevice for Xhci {
    type Options = [Option<Arc<dyn UsbDevice>>; PORTS];
    const IDENTITY: Identity = Identity {
        vendor: 0x1b36,
        device: 0x000d,
        revision: 0x01,
        // Serial bus, USB, xHCI.
        class: 0x0c_03_30,
        subsystem_vendor: 0x1af4,
        subsystem: 0x1100,
    };

    fn build(context: Context, devices: Self::Options) -> Result<Arc<Self>> {
        Ok(Self::new(context.dma, context.link, context.clock, devices))
    }

    fn bars(self: &Arc<Self>) -> pci::Bars {
        pci::register_bars([(0, Bar::Memory64(SIZE), Arc::clone(self) as _)])
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}

impl Device for Xhci {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let aligned = offset & !3;
        let mut value = u64::from(self.read_register(&state, aligned));
        if data.len() == 8 {
            value |= u64::from(self.read_register(&state, aligned + 4)) << 32;
        }
        reply(data, value >> (8 * (offset - aligned)));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        let value = value(data);
        // A 64-bit register's halves share its low offset.
        let wide = matches!(offset & !7, 0x58 | 0x70 | 0x1030 | 0x1038);
        match (wide, data.len(), offset & 7) {
            (true, 8, _) => self.write_register(&mut state, offset, value, u64::MAX),
            (true, _, 4) => {
                self.write_register(&mut state, offset - 4, value << 32, 0xffff_ffff << 32)
            }
            (true, _, _) => self.write_register(&mut state, offset, value, 0xffff_ffff),
            _ => self.write_register(&mut state, offset & !3, value, 0xffff_ffff),
        }
    }
}

impl Snapshot for Xhci {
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
            if device.is_none() && current.ports[port] & PORT_CCS != 0 {
                current.ports[port] = port_status(port, None);
                self.port_event(&mut current, port);
            }
        }
        self.update_interrupt(&current);
        Ok(())
    }
}
