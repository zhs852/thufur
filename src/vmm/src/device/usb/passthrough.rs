//! A host's USB device on a guest port. Each transfer the guest starts goes
//! to the host device and stays pending until the host answers, so no
//! doorbell or vCPU waits for the device; the answer wakes the controller,
//! which asks for it again. An isochronous endpoint's packets go to the host
//! as the guest queues them, several runs at a time. The standard requests
//! that change what the host has opened, the configuration, an interface's
//! alternate setting and an endpoint's halt, go through the host's own calls
//! for them; SET_ADDRESS and the test modes never reach the device. The
//! device keeps nothing of its own to save: a save carries the port empty,
//! so the guest sees the device leave and arrive again with its next plug.
use super::{
    CLEAR_FEATURE, GET_CONFIGURATION, GET_INTERFACE, IN, Ports, Reply, Run, SET_CONFIGURATION,
    SET_FEATURE, SET_INTERFACE, Setup, Speed, UsbDevice, Wake,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, Weak},
};

const SET_ADDRESS: u8 = 0x05;
const ENDPOINT_HALT: u16 = 0;
const TEST_MODE: u16 = 2;

/// Why a host transfer failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    /// The device halted the endpoint.
    Stall,
    /// The transfer failed on the host's bus, or the host refused it.
    Error,
    /// The device left the host.
    Gone,
}

/// The bytes a host transfer moved: what arrived for IN, what went for OUT.
pub type Answer = Result<Vec<u8>, Failure>;

/// Takes a host transfer's answer. It runs later on the host's own thread,
/// never inside the call that starts the transfer.
pub type Done = Box<dyn FnOnce(Answer) + Send>;

/// Takes a run back with what its packets moved, as [`Done`] takes an answer.
pub type Moved = Box<dyn FnOnce(Run) + Send>;

/// A USB device of the host's, as the passthrough device drives it.
pub trait Host: Send + Sync {
    fn speed(&self) -> Speed;

    /// Starts a request on the default pipe whose data stage is `data`: the
    /// bytes to send, or room for the reply.
    fn control(&self, setup: Setup, data: Vec<u8>, done: Done);

    /// Starts a transfer on the interrupt or bulk endpoint at `address`.
    fn transfer(&self, address: u8, data: Vec<u8>, done: Done);

    /// Moves `run` on the isochronous endpoint at `address` right after the
    /// runs before it. A run the host cannot start stays unanswered: such an
    /// endpoint never halts, and the guest would send the next one at once.
    fn queue(&self, _address: u8, _run: Run, _moved: Moved) {}

    /// Selects configuration `value`, or none for 0.
    fn configure(&self, value: u8, done: Done);

    fn select(&self, interface: u8, alternate: u8, done: Done);

    /// Clears the halt of the endpoint at `address`, at the device too.
    fn clear_halt(&self, address: u8, done: Done);

    /// Aborts the transfers on the endpoint at `address`, 0 for the default
    /// pipe; their `done` still runs.
    fn abort(&self, address: u8);

    /// Says whom to tell, on the host's own thread, when the device leaves
    /// the host, whether or not a transfer is moving.
    fn watch(&self, gone: Gone);
}

/// A transfer the guest started on an endpoint.
enum Transfer {
    /// The host moves it, under a number its answer must carry.
    Moving(u64),
    Answered(Answer),
}

#[derive(Default)]
struct State {
    // The host can keep its own configuration across a guest reset.
    configuration: u8,
    /// By endpoint address, 0 for the default pipe.
    transfers: BTreeMap<u8, Transfer>,
    /// By isochronous endpoint address, the runs the guest queued, oldest
    /// first, each under its number and given once the host moved it.
    runs: BTreeMap<u8, VecDeque<(u64, Option<Run>)>>,
    next: u64,
}

impl State {
    /// Forgets what the guest started on the endpoint at `address`; true if
    /// the host still moves some of it.
    fn forget(&mut self, address: u8) -> bool {
        let transfer = self.transfers.remove(&address);
        let runs = self.runs.remove(&address).unwrap_or_default();
        matches!(transfer, Some(Transfer::Moving(_))) || runs.iter().any(|(_, run)| run.is_none())
    }
}

/// Called once when the device left the host.
pub type Gone = Box<dyn FnOnce() + Send>;

/// Whom to tell when the device leaves the host, or that it left before
/// anyone asked.
#[derive(Default)]
struct Leaving {
    gone: Option<Gone>,
    left: bool,
}

pub struct Passthrough {
    host: Arc<dyn Host>,
    this: Weak<Passthrough>,
    state: Mutex<State>,
    wake: Mutex<Option<Wake>>,
    leaving: Mutex<Leaving>,
}

impl Passthrough {
    pub fn new(host: Arc<dyn Host>) -> Arc<Self> {
        let device = Arc::new_cyclic(|this| Self {
            host,
            this: this.clone(),
            state: Mutex::default(),
            wake: Mutex::default(),
            leaving: Mutex::default(),
        });
        let this = Arc::downgrade(&device);
        device.host.watch(Box::new(move || {
            if let Some(this) = this.upgrade() {
                this.left();
            }
        }));
        device
    }

    /// Says whom to tell when the device leaves the host, at once if it left
    /// already.
    pub fn on_gone(&self, gone: Gone) {
        let mut leaving = self.leaving.lock().unwrap();
        if leaving.left {
            drop(leaving);
            gone();
        } else {
            leaving.gone = Some(gone);
        }
    }

    fn left(&self) {
        let gone = {
            let mut leaving = self.leaving.lock().unwrap();
            leaving.left = true;
            leaving.gone.take()
        };
        if let Some(gone) = gone {
            gone();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn reconfigure(&self, value: u8) {
        let mut state = self.lock();
        state.configuration = value;
        let mut moving: Vec<u8> = state
            .transfers
            .keys()
            .chain(state.runs.keys())
            .copied()
            .collect();
        moving.retain(|&address| state.forget(address));
        drop(state);
        for address in moving {
            self.host.abort(address);
        }
    }

    /// Answers a transfer on the endpoint at `address`: the host's answer
    /// once it came, pending while the host moves it, or pending after
    /// `start` gave it to the host with a copy of `data`.
    fn ask(
        &self,
        address: u8,
        data: &mut [u8],
        input: bool,
        start: impl FnOnce(Vec<u8>, Done),
    ) -> Reply {
        let mut state = self.lock();
        if address != 0 && state.configuration == 0 {
            return Reply::Stall;
        }
        let id = match state.transfers.remove(&address) {
            Some(Transfer::Answered(answer)) => return reply(answer, data, input),
            Some(moving @ Transfer::Moving(_)) => {
                state.transfers.insert(address, moving);
                return Reply::Pending;
            }
            None => {
                state.next += 1;
                state.next
            }
        };
        state.transfers.insert(address, Transfer::Moving(id));
        drop(state);
        let this = self.this.clone();
        start(
            data.to_vec(),
            Box::new(move |answer| {
                if let Some(this) = this.upgrade() {
                    this.answered(address, id, answer);
                }
            }),
        );
        Reply::Pending
    }

    /// Keeps the host's answer to transfer `id`, unless the guest gave it up,
    /// and wakes the controller.
    fn answered(&self, address: u8, id: u64, answer: Answer) {
        if answer == Err(Failure::Gone) {
            self.left();
        }
        let mut state = self.lock();
        let Some(Transfer::Moving(moving)) = state.transfers.get(&address) else {
            return;
        };
        if *moving != id {
            return;
        }
        state.transfers.insert(address, Transfer::Answered(answer));
        drop(state);
        self.wake();
    }

    /// Keeps what run `id` moved, unless the guest gave it up, and wakes the
    /// controller.
    fn moved(&self, address: u8, id: u64, run: Run) {
        let mut state = self.lock();
        let mut runs = state.runs.get_mut(&address).into_iter().flatten();
        let Some((_, moving)) = runs.find(|(queued, _)| *queued == id) else {
            return;
        };
        *moving = Some(run);
        drop(state);
        self.wake();
    }

    fn wake(&self) {
        let wake = self.wake.lock().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }
}

/// The reply for a host's answer, an IN transfer's bytes copied to `data`.
fn reply(answer: Answer, data: &mut [u8], input: bool) -> Reply {
    match answer {
        Ok(moved) if input => {
            let length = moved.len().min(data.len());
            data[..length].copy_from_slice(&moved[..length]);
            Reply::Done(length)
        }
        Ok(moved) => Reply::Done(moved.len().min(data.len())),
        Err(Failure::Stall) => Reply::Stall,
        Err(Failure::Error | Failure::Gone) => Reply::Error,
    }
}

impl UsbDevice for Passthrough {
    fn speed(&self) -> Speed {
        self.host.speed()
    }

    fn control(&self, setup: &Setup, data: &mut [u8]) -> Reply {
        let host = &self.host;
        let (value, index) = (setup.value, setup.index);
        let no_data = setup.length == 0 && data.is_empty();
        match (setup.request_type, setup.request) {
            // The controller owns the guest address. The host has its own.
            (0x00, SET_ADDRESS) if value <= 127 && index == 0 && no_data => Reply::Done(0),
            (IN, GET_CONFIGURATION)
                if value == 0 && index == 0 && setup.length == 1 && data.len() == 1 =>
            {
                data[0] = self.lock().configuration;
                Reply::Done(1)
            }
            (0x00, SET_CONFIGURATION) if value <= 255 && index == 0 && no_data => {
                let value = value as u8;
                let reply = self.ask(0, data, false, |_, done| host.configure(value, done));
                if reply == Reply::Done(0) {
                    self.reconfigure(value);
                }
                reply
            }
            (0x00, SET_ADDRESS | SET_CONFIGURATION) | (IN, GET_CONFIGURATION) => Reply::Stall,
            // Test mode would also make the device stop answering its host.
            (0x00, SET_FEATURE) if value == TEST_MODE => Reply::Stall,
            (0x01, SET_INTERFACE) => {
                if value > 255 || index > 255 || !no_data || self.lock().configuration == 0 {
                    return Reply::Stall;
                }
                self.ask(0, data, false, |_, done| {
                    host.select(index as u8, value as u8, done)
                })
            }
            (0x81, GET_INTERFACE) if self.lock().configuration == 0 => Reply::Stall,
            // The default pipe has no pipe of the host's to clear.
            (0x02, CLEAR_FEATURE) if value == ENDPOINT_HALT && index & 0x7f != 0 => {
                if index & !0x8f != 0 || !no_data || self.lock().configuration == 0 {
                    return Reply::Stall;
                }
                self.ask(0, data, false, |_, done| host.clear_halt(index as u8, done))
            }
            _ => self.ask(0, data, setup.is_in(), |sent, done| {
                host.control(*setup, sent, done)
            }),
        }
    }

    fn transfer(&self, address: u8, data: &mut [u8]) -> Reply {
        if !(1..=15).contains(&(address & !IN)) {
            return Reply::Stall;
        }
        self.ask(address, data, address & IN != 0, |sent, done| {
            self.host.transfer(address, sent, done);
        })
    }

    fn queue(&self, address: u8, run: Run) {
        let mut state = self.lock();
        if state.configuration == 0 {
            return;
        }
        state.next += 1;
        let id = state.next;
        state.runs.entry(address).or_default().push_back((id, None));
        drop(state);
        let this = self.this.clone();
        self.host.queue(
            address,
            run,
            Box::new(move |run| {
                if let Some(this) = this.upgrade() {
                    this.moved(address, id, run);
                }
            }),
        );
    }

    fn finished(&self, address: u8) -> Option<Run> {
        let mut state = self.lock();
        let runs = state.runs.get_mut(&address)?;
        let run = runs.front_mut()?.1.take()?;
        runs.pop_front();
        Some(run)
    }

    fn cancel(&self, address: u8) {
        let moving = self.lock().forget(address);
        if moving {
            self.host.abort(address);
        }
    }

    fn reset(&self) {
        self.reconfigure(0);
    }

    fn set_wake(&self, wake: Wake) {
        *self.wake.lock().unwrap() = Some(wake);
    }
}

/// The ports that take host devices, on one controller or several, each
/// with the speeds it serves, and the devices on them by the names the host
/// gave them.
#[derive(Default)]
pub struct Hub {
    controllers: Vec<Box<dyn Ports>>,
    /// The controller's index, its port and the speeds it serves.
    ports: Vec<(usize, usize, &'static [Speed])>,
    /// By index in `ports`.
    plugged: Mutex<BTreeMap<usize, u64>>,
}

/// The speeds a USB 2 port serves on its own, and those that need a USB 1
/// controller beside a USB 2 one.
pub const USB2: &[Speed] = &[Speed::Low, Speed::Full, Speed::High];
pub const USB1: &[Speed] = &[Speed::Low, Speed::Full];
pub const HIGH: &[Speed] = &[Speed::High];
pub const SUPER: &[Speed] = &[Speed::Super];

impl Hub {
    pub fn ports(
        mut self,
        controller: impl Ports + 'static,
        ports: impl IntoIterator<Item = usize>,
        speeds: &'static [Speed],
    ) -> Self {
        let index = self.controllers.len();
        self.controllers.push(Box::new(controller));
        self.ports
            .extend(ports.into_iter().map(|port| (index, port, speeds)));
        self
    }

    /// Plugs `device` as `id` into the first free port that serves its
    /// speed.
    pub fn plug(&self, id: u64, device: Arc<Passthrough>) -> Result<usize, String> {
        let mut plugged = self.plugged.lock().unwrap();
        if plugged.values().any(|&held| held == id) {
            return Err("The device is already connected to the virtual machine.".into());
        }
        let speed = device.speed();
        let serving = |index: &usize| self.ports[*index].2.contains(&speed);
        if !(0..self.ports.len()).any(|index| serving(&index)) {
            return Err("The virtual machine has no USB port for a device of this speed.".into());
        }
        let index = (0..self.ports.len())
            .find(|index| !plugged.contains_key(index) && serving(index))
            .ok_or("The virtual machine has no free USB port for the device.")?;
        let (controller, port, _) = self.ports[index];
        plugged.insert(index, id);
        self.controllers[controller].plug(port, Some(device));
        Ok(port)
    }

    /// Takes device `id` off its port; false if it was on none.
    pub fn unplug(&self, id: u64) -> bool {
        let mut plugged = self.plugged.lock().unwrap();
        let Some(index) = plugged
            .iter()
            .find_map(|(&index, &held)| (held == id).then_some(index))
        else {
            return false;
        };
        plugged.remove(&index);
        let (controller, port, _) = self.ports[index];
        self.controllers[controller].plug(port, None);
        true
    }
}
