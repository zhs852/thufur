//! Full-speed HID devices with one interrupt IN endpoint for each interface:
//! a keyboard with the boot report and LEDs, and a pointer with three buttons
//! whose first interface reports absolute positions and both wheels. On a
//! board without a PS/2 mouse its second reports relative motion, which
//! programs that hold the pointer read. The two are interfaces, not
//! collections of one, because Linux makes one input device of an
//! interface, and a device with both kinds of axes is a mouse to it, whose
//! positions it ignores. The wheels report whole detents until the guest sets
//! their resolution multipliers, as one that does not would take each part of
//! a detent for a whole. A device says whether the guest reads its first
//! interface, which a host without it captures the pointer for. The host's
//! input queues reports,
//! which each endpoint returns in order; between changes it has nothing to
//! send. Motion folds into a queued report with the same buttons, so a guest
//! polling slower than the host's pointer moves sees where it is now, not a
//! backlog that grows as long as the motion lasts.
use super::{Descriptors, IN, Reply, Setup, Speed, Standard, UsbDevice, Wake, reply};
use crate::{Result, device::Detents, snapshot::Snapshot};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use thufur_vmm_protocol::DETENT;

/// Told whether the guest reads a device's first interface.
pub type Reading = Arc<dyn Fn(bool) + Send + Sync>;

const GET_REPORT: u8 = 0x01;
const GET_IDLE: u8 = 0x02;
const GET_PROTOCOL: u8 = 0x03;
const SET_REPORT: u8 = 0x09;
const SET_IDLE: u8 = 0x0a;
const SET_PROTOCOL: u8 = 0x0b;
const HID: u8 = 0x21;
const REPORT: u8 = 0x22;
/// A feature report's type, in the high byte of a report request's value.
const FEATURE: u16 = 3;
/// Reports kept for a guest that is not polling.
const QUEUE: usize = 64;
/// The bytes of an interface in the configuration descriptor: its own, its
/// HID descriptor and its endpoint.
const INTERFACE: usize = 9 + 9 + 7;

pub trait Model: Clone + Default + DeserializeOwned + Send + Serialize + 'static {
    /// Each interface's report descriptor. Interface `n` has interrupt IN
    /// endpoint `n + 1`.
    const INTERFACES: &'static [&'static [u8]];
    const ID: u16;
    const PRODUCT: &'static str;
    const SERIAL: &'static str;
    /// Interface subclass and protocol.
    const BOOT: (u8, u8);
    /// The report `interface` would send now.
    fn report(&self, interface: usize) -> Vec<u8>;
    /// The interface that reports the last change.
    fn active(&self) -> usize {
        0
    }
    /// Clears relative motion once a report carries it.
    fn settle(&mut self) {}
    /// Folds `newer` into `older`, both of `interface` and `older` not yet
    /// sent, when sending the result says what sending both in turn would.
    fn merge(_interface: usize, _older: &mut [u8], _newer: &[u8]) -> bool {
        false
    }
    /// The feature report of an `interface` that has one, zero after a reset.
    fn feature(&self, _interface: usize) -> Option<u8> {
        None
    }
    fn set_feature(&mut self, _interface: usize, _value: u8) {}
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State<M> {
    standard: Standard,
    report_protocol: bool,
    idle: u8,
    model: M,
    /// Reports with the interface each is from.
    queue: VecDeque<(usize, Vec<u8>)>,
    /// Whether the guest polled the first interface since the last reset.
    reading: bool,
}

pub struct Hid<M> {
    descriptors: Descriptors,
    state: Mutex<State<M>>,
    wake: Mutex<Option<Wake>>,
    reading: Mutex<Option<Reading>>,
}

impl<M: Model> Default for Hid<M> {
    fn default() -> Self {
        let mut interfaces = Vec::new();
        for (number, report) in (0..).zip(M::INTERFACES) {
            interfaces.extend([9, 4, number, 0, 1, 3, M::BOOT.0, M::BOOT.1, 0]);
            // HID 1.11 with one report descriptor.
            interfaces.extend([9, HID, 0x11, 0x01, 0, 1, REPORT]);
            interfaces.extend((report.len() as u16).to_le_bytes());
            // Its endpoint IN, interrupt, 8 bytes every millisecond, as fast as
            // a full-speed device goes: a frame shows the pointer where it
            // was at most a poll before.
            interfaces.extend([7, 5, 0x81 + number, 3, 8, 0, 1]);
        }
        Self {
            descriptors: Descriptors {
                vendor: 0x0627,
                product: M::ID,
                strings: ["Thufur", M::PRODUCT, M::SERIAL],
                interfaces,
                interface_count: M::INTERFACES.len() as u8,
                super_speed: false,
                platform: None,
            },
            state: Mutex::new(State {
                report_protocol: true,
                ..State::default()
            }),
            wake: Mutex::default(),
            reading: Mutex::default(),
        }
    }
}

impl<M: Model> Hid<M> {
    /// Calls `reading` with whether the guest reads the first interface,
    /// now and whenever that changes.
    pub fn on_reading(&self, reading: Reading) {
        reading(self.reading());
        *self.reading.lock().unwrap() = Some(reading);
    }

    pub fn reading(&self) -> bool {
        self.state.lock().unwrap().reading
    }

    fn tell_reading(&self, reading: bool) {
        if let Some(tell) = &*self.reading.lock().unwrap() {
            tell(reading);
        }
    }

    /// Changes the model and queues its report if that changed it or
    /// `always`.
    fn update(&self, always: bool, change: impl FnOnce(&mut M)) {
        {
            let mut guard = self.state.lock().unwrap();
            let state = &mut *guard;
            let before: Vec<_> = (0..M::INTERFACES.len())
                .map(|interface| state.model.report(interface))
                .collect();
            change(&mut state.model);
            let interface = state.model.active();
            let report = state.model.report(interface);
            state.model.settle();
            if report == before[interface] && !always {
                return;
            }
            let merged = state.queue.back_mut().is_some_and(|(last, older)| {
                *last == interface && M::merge(interface, older, &report)
            });
            if !merged {
                if state.queue.len() == QUEUE {
                    state.queue.pop_back();
                }
                state.queue.push_back((interface, report));
            }
        }
        // The controller takes the device's lock again to poll.
        if let Some(wake) = &*self.wake.lock().unwrap() {
            wake();
        }
    }

    fn request(&self, setup: &Setup, data: &mut [u8]) -> Option<usize> {
        let mut state = self.state.lock().unwrap();
        if let Some(result) = state.standard.handle(&self.descriptors, setup, data) {
            return result;
        }
        // Requests to an interface name it in the index.
        let interface = usize::from(setup.index);
        let report = *M::INTERFACES.get(interface)?;
        match (setup.request_type, setup.request) {
            (0x81, super::GET_DESCRIPTOR) => match setup.value >> 8 {
                0x21 => reply(
                    &self.descriptors.interfaces[INTERFACE * interface..][9..18],
                    data,
                ),
                0x22 => reply(report, data),
                _ => None,
            },
            (0xa1, GET_REPORT) if setup.value >> 8 == FEATURE => {
                reply(&[state.model.feature(interface)?], data)
            }
            (0xa1, GET_REPORT) => reply(&state.model.report(interface), data),
            (0xa1, GET_IDLE) => reply(&[state.idle], data),
            (0xa1, GET_PROTOCOL) => reply(&[u8::from(state.report_protocol)], data),
            (0x21, SET_REPORT) if setup.value >> 8 == FEATURE => {
                state.model.feature(interface)?;
                state.model.set_feature(interface, *data.first()?);
                Some(data.len())
            }
            // An output report, the keyboard's LEDs, has nothing on the host
            // to light, and is taken as sent.
            (0x21, SET_REPORT) => Some(data.len()),
            (0x21, SET_IDLE) => {
                state.idle = (setup.value >> 8) as u8;
                Some(0)
            }
            (0x21, SET_PROTOCOL) => {
                state.report_protocol = setup.value != 0;
                Some(0)
            }
            _ => None,
        }
    }

    /// Takes the next report for interrupt IN `endpoint`, if any.
    fn next_report(&self, endpoint: u8, data: &mut [u8]) -> Option<usize> {
        let mut state = self.state.lock().unwrap();
        if state.standard.configuration == 0 {
            return None;
        }
        if endpoint == 1 && !state.reading {
            state.reading = true;
            drop(state);
            self.tell_reading(true);
            state = self.state.lock().unwrap();
        }
        let from = |&(interface, _): &(usize, Vec<u8>)| interface + 1 == usize::from(endpoint);
        let at = state.queue.iter().position(from)?;
        let (_, report) = state.queue.remove(at)?;
        reply(&report, data)
    }
}

impl<M: Model> UsbDevice for Hid<M> {
    fn speed(&self) -> Speed {
        Speed::Full
    }

    fn control(&self, setup: &Setup, data: &mut [u8]) -> Reply {
        self.request(setup, data).into()
    }

    fn transfer(&self, address: u8, data: &mut [u8]) -> Reply {
        match address.checked_sub(IN) {
            Some(endpoint) => self
                .next_report(endpoint, data)
                .map_or(Reply::Pending, Reply::Done),
            None => Reply::Stall,
        }
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        let (mut model, reading) = (state.model.clone(), state.reading);
        for interface in 0..M::INTERFACES.len() {
            model.set_feature(interface, 0);
        }
        *state = State {
            report_protocol: true,
            model,
            ..State::default()
        };
        drop(state);
        if reading {
            self.tell_reading(false);
        }
    }

    fn set_wake(&self, wake: Wake) {
        *self.wake.lock().unwrap() = Some(wake);
    }
}

impl<M: Model> Snapshot for Hid<M> {
    type State = State<M>;

    fn save(&self) -> State<M> {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State<M>) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

/// The keys held down, as HID keyboard usages.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Keys {
    modifiers: u8,
    keys: Vec<u8>,
}

pub type Keyboard = Hid<Keys>;

impl Model for Keys {
    const INTERFACES: &'static [&'static [u8]] = &[&[
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // Generic desktop keyboard.
        0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, // Modifiers,
        0x75, 0x01, 0x95, 0x08, 0x81, 0x02, // eight bits,
        0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // then a reserved byte.
        0x95, 0x05, 0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, // Five LEDs,
        0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x01, // padded to a byte.
        0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x26, 0xff, 0x00, // Six keys
        0x05, 0x07, 0x19, 0x00, 0x2a, 0xff, 0x00, 0x81, 0x00, // of any usage.
        0xc0,
    ]];
    const ID: u16 = 0x0001;
    const PRODUCT: &'static str = "Thufur USB Keyboard";
    const SERIAL: &'static str = "keyboard";
    const BOOT: (u8, u8) = (1, 1);

    fn report(&self, _: usize) -> Vec<u8> {
        let mut report = vec![self.modifiers, 0, 0, 0, 0, 0, 0, 0];
        if self.keys.len() > 6 {
            // Too many keys at once: ErrorRollOver in every slot.
            report[2..].fill(0x01);
        } else {
            report[2..2 + self.keys.len()].copy_from_slice(&self.keys);
        }
        report
    }
}

impl Keyboard {
    /// Presses or releases the key with HID keyboard `usage`.
    pub fn key(&self, usage: u8, down: bool) {
        self.update(false, |keys| {
            if let 0xe0..=0xe7 = usage {
                let bit = 1 << (usage - 0xe0);
                keys.modifiers = if down {
                    keys.modifiers | bit
                } else {
                    keys.modifiers & !bit
                };
            } else if usage != 0 {
                keys.keys.retain(|&key| key != usage);
                if down {
                    keys.keys.push(usage);
                }
            }
        });
    }
}

/// The pointer position, buttons and pending wheel and relative motion;
/// with `WITH_MOUSE`, it has the interface for the motion.
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Pointer<const WITH_MOUSE: bool> {
    /// The buttons held, and above them a [`fine`] bit for each wheel, which
    /// older saves have as zeros.
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
    pan: i8,
    /// Whether the mouse interface holds the buttons, as it moved last.
    relative: bool,
    dx: i16,
    dy: i16,
    /// The vertical and horizontal turns short of a detent.
    #[serde(skip)]
    turned: [Detents; 2],
}

/// The pointer's interfaces.
const ABSOLUTE: usize = 0;
const RELATIVE: usize = 1;

const BUTTONS: u8 = 0b111;

/// The bit of [`Pointer::buttons`] that says whether `interface` reports parts
/// of a detent on `axis`, 0 for its wheel and 1 for its pan.
const fn fine(interface: usize, axis: usize) -> u8 {
    1 << (4 + 2 * interface + axis)
}

/// A tablet, where the board has a PS/2 mouse for motion.
pub type Tablet = Hid<Pointer<false>>;
/// A tablet with a mouse interface, where the board has no other mouse.
pub type TabletMouse = Hid<Pointer<true>>;

/// The report descriptor of a mouse whose X and Y the items given describe.
macro_rules! pointer {
    ($($axes:literal),* $(,)?) => {
        &[
            0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, // A mouse
            0x09, 0x01, 0xa1, 0x00, // whose pointer has
            0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, // three buttons
            0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01, // padded,
            0x05, 0x01, 0x09, 0x30, 0x09, 0x31, $($axes,)* // X and Y,
            0xa1, 0x02, // a wheel with a
            0x09, 0x48, 0x15, 0x00, 0x25, 0x01, 0x35, 0x01, 0x45, 0x78, // multiplier of 120
            0x75, 0x02, 0x95, 0x01, 0xb1, 0x02, // as a feature
            0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x35, 0x00, 0x45, 0x00, // and
            0x75, 0x08, 0x81, 0x06, 0xc0, // relative turns,
            0xa1, 0x02, // and a pan with
            0x09, 0x48, 0x15, 0x00, 0x25, 0x01, 0x35, 0x01, 0x45, 0x78, // its own,
            0x75, 0x02, 0xb1, 0x02, 0x35, 0x00, 0x45, 0x00, 0x75, 0x04, 0xb1, 0x01, // padded.
            0x05, 0x0c, 0x0a, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x81, 0x06, 0xc0,
            0xc0, 0xc0,
        ]
    };
}

const TABLET: &[u8] = pointer![
    0x15, 0x00, 0x26, 0xff, 0x7f, 0x35, 0x00, 0x46, 0xff, 0x7f, // Positive
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // and absolute.
];

const MOUSE: &[u8] = pointer![
    0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, // Signed
    0x75, 0x10, 0x95, 0x02, 0x81, 0x06, // and relative.
];

impl<const WITH_MOUSE: bool> Model for Pointer<WITH_MOUSE> {
    const INTERFACES: &'static [&'static [u8]] = if WITH_MOUSE {
        &[TABLET, MOUSE]
    } else {
        &[TABLET]
    };
    /// Each layout its own, so that a guest which knew one installs the
    /// other as a new device.
    const ID: u16 = if WITH_MOUSE { 0x0002 } else { 0x0003 };
    const PRODUCT: &'static str = "Thufur USB Tablet";
    const SERIAL: &'static str = "tablet";
    const BOOT: (u8, u8) = (0, 0);

    fn report(&self, interface: usize) -> Vec<u8> {
        let (x, y) = match interface {
            ABSOLUTE => (self.x, self.y),
            _ => (self.dx as u16, self.dy as u16),
        };
        // The interface that moved last holds the buttons and the wheels.
        let (buttons, wheel, pan) = match interface == self.active() {
            true => (self.buttons & BUTTONS, self.wheel, self.pan),
            false => (0, 0, 0),
        };
        let mut report = vec![buttons];
        report.extend(x.to_le_bytes());
        report.extend(y.to_le_bytes());
        report.extend([wheel as u8, pan as u8]);
        report
    }

    fn active(&self) -> usize {
        match self.relative {
            true => RELATIVE,
            false => ABSOLUTE,
        }
    }

    fn settle(&mut self) {
        (self.wheel, self.pan, self.dx, self.dy) = (0, 0, 0, 0);
    }

    /// With the same buttons, the tablet's later position stands, and the
    /// mouse's motion and both wheels add up while they fit.
    fn merge(interface: usize, older: &mut [u8], newer: &[u8]) -> bool {
        if older[0] != newer[0] {
            return false;
        }
        let axis = |report: &[u8], at: usize| i16::from_le_bytes([report[at], report[at + 1]]);
        let (x, y) = match interface {
            ABSOLUTE => (Some(axis(newer, 1)), Some(axis(newer, 3))),
            _ => (
                axis(older, 1).checked_add(axis(newer, 1)),
                axis(older, 3).checked_add(axis(newer, 3)),
            ),
        };
        let wheel = |at: usize| {
            let sum = i16::from(older[at] as i8) + i16::from(newer[at] as i8);
            (sum.abs() <= DETENT).then_some(sum as i8)
        };
        let (Some(x), Some(y), Some(wheel), Some(pan)) = (x, y, wheel(5), wheel(6)) else {
            return false;
        };
        older[1..3].copy_from_slice(&x.to_le_bytes());
        older[3..5].copy_from_slice(&y.to_le_bytes());
        (older[5], older[6]) = (wheel as u8, pan as u8);
        true
    }

    /// Each wheel's multiplier in two bits, set or not.
    fn feature(&self, interface: usize) -> Option<u8> {
        let set = |axis| u8::from(self.buttons & fine(interface, axis) != 0);
        Some(set(0) | set(1) << 2)
    }

    fn set_feature(&mut self, interface: usize, value: u8) {
        for axis in 0..2 {
            let bit = fine(interface, axis);
            self.buttons &= !bit;
            if value >> (2 * axis) & 0b11 != 0 {
                self.buttons |= bit;
            }
        }
        self.turned = Default::default();
    }
}

impl<const WITH_MOUSE: bool> Hid<Pointer<WITH_MOUSE>> {
    /// Moves the pointer to `x` and `y` in 0..=0x7fff with `buttons` held,
    /// left, right and middle from bit 0.
    pub fn pointer(&self, x: u16, y: u16, buttons: u8) {
        self.hand_over(false);
        self.update(false, |pointer| {
            pointer.relative = false;
            (pointer.x, pointer.y) = (x.min(0x7fff), y.min(0x7fff));
            pointer.hold(buttons);
        });
    }

    /// Releases the buttons in the interface that moved last before the other
    /// takes over, so that no press stays held in one that stopped reporting.
    /// The switch itself rides on the other's next report, so the tablet's
    /// first one after motion is already at its new position.
    fn hand_over(&self, relative: bool) {
        let held = {
            let state = self.state.lock().unwrap();
            state.model.relative != relative && state.model.buttons & BUTTONS != 0
        };
        if held {
            self.update(false, |pointer| pointer.hold(0));
        }
    }

    /// Scrolls by `vertical` (positive away from the user) and `horizontal`
    /// (positive to the right) parts of a [`DETENT`]. A report turns a wheel by
    /// one detent at most, for programs that count messages.
    pub fn scroll(&self, vertical: i16, horizontal: i16) {
        let [mut wheel, mut pan] = {
            let pointer = &mut self.state.lock().unwrap().model;
            [pointer.turn(0, vertical), pointer.turn(1, horizontal)]
        };
        // Each interface has a wheel, so scrolling leaves the pointer alone.
        while wheel != 0 || pan != 0 {
            let [up, right] = [wheel, pan].map(|turn| turn.clamp(-DETENT, DETENT));
            self.update(true, |pointer| {
                (pointer.wheel, pointer.pan) = (up as i8, right as i8);
            });
            (wheel, pan) = (wheel - up, pan - right);
        }
    }
}

impl<const WITH_MOUSE: bool> Pointer<WITH_MOUSE> {
    fn hold(&mut self, buttons: u8) {
        self.buttons = self.buttons & !BUTTONS | buttons & BUTTONS;
    }

    /// What a turn of the wheel on `axis` reports, in the units the guest set.
    fn turn(&mut self, axis: usize, turn: i16) -> i16 {
        match self.buttons & fine(self.active(), axis) != 0 {
            true => turn,
            false => self.turned[axis].add(turn),
        }
    }
}

impl TabletMouse {
    /// Moves the mouse by `dx` and `dy` with `buttons` held, in as many reports
    /// as the motion takes.
    pub fn motion(&self, dx: i32, dy: i32, buttons: u8) {
        self.hand_over(true);
        let (mut dx, mut dy) = (dx, dy);
        loop {
            let step = |d: i32| d.clamp(-0x7fff, 0x7fff);
            let (x, y) = (step(dx), step(dy));
            self.update(false, |pointer| {
                pointer.relative = true;
                (pointer.dx, pointer.dy) = (x as i16, y as i16);
                pointer.hold(buttons);
            });
            (dx, dy) = (dx - x, dy - y);
            if dx == 0 && dy == 0 {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_reports_relative_and_hands_buttons_over() {
        let tablet = TabletMouse::default();
        tablet.pointer(10, 20, 1);
        tablet.motion(0x7fff + 3, -2, 1);
        tablet.scroll(DETENT, 0);
        tablet.pointer(11, 20, 0);
        let reports: Vec<_> = tablet.state.lock().unwrap().queue.iter().cloned().collect();
        let absolute = |buttons| (ABSOLUTE, vec![buttons, 10, 0, 20, 0, 0, 0]);
        let relative = |report: [u8; 7]| (RELATIVE, report.to_vec());
        assert_eq!(
            reports,
            [
                absolute(1),
                // The press moves to the mouse, which takes the motion in
                // reports of 16 bits a part.
                absolute(0),
                relative([1, 0xff, 0x7f, 0xfe, 0xff, 0, 0]),
                // The mouse scrolls with its own wheel, in the report it
                // has not sent yet.
                relative([1, 3, 0, 0, 0, 1, 0]),
                relative([0, 0, 0, 0, 0, 0, 0]),
                // The tablet's first report is at its new position.
                (ABSOLUTE, vec![0, 11, 0, 20, 0, 0, 0]),
            ]
        );
        // Each endpoint returns its own interface's reports, in order.
        tablet.state.lock().unwrap().standard.configuration = 1;
        let mut report = [0; 8];
        assert_eq!(tablet.transfer(IN | 2, &mut report), Reply::Done(7));
        assert_eq!(report[..7], [1, 0xff, 0x7f, 0xfe, 0xff, 0, 0]);
        assert_eq!(tablet.transfer(IN | 1, &mut report), Reply::Done(7));
        assert_eq!(report[..3], [1, 10, 0]);
    }

    #[test]
    fn wheels_report_parts_of_a_detent_once_the_guest_asks() {
        let tablet = TabletMouse::default();
        tablet.state.lock().unwrap().standard.configuration = 1;
        let request = |request_type, request| Setup {
            request_type,
            request,
            value: FEATURE << 8,
            index: ABSOLUTE as u16,
            length: 1,
        };
        let wheels = || {
            let mut reports = Vec::new();
            let mut report = [0; 8];
            while tablet.transfer(IN | 1, &mut report) == Reply::Done(7) {
                reports.push((report[0], report[5] as i8, report[6] as i8));
            }
            reports
        };
        tablet.pointer(0, 0, 1);
        tablet.scroll(100, 0);
        assert_eq!(wheels(), [(1, 0, 0)]);
        tablet.scroll(20, -DETENT);
        assert_eq!(wheels(), [(1, 1, -1)]);

        // The wheel alone, so the pan still counts detents.
        assert_eq!(
            tablet.control(&request(0x21, SET_REPORT), &mut [0b0001]),
            Reply::Done(1)
        );
        tablet.scroll(-7, 130);
        tablet.scroll(-290, 0);
        assert_eq!(
            wheels(),
            [(1, -7, 1), (1, -120, 0), (1, -120, 0), (1, -50, 0)]
        );

        // The guest's choice outlives a save, and a reset takes it back.
        let restored = TabletMouse::default();
        restored.restore(tablet.save()).unwrap();
        let feature = |tablet: &TabletMouse| {
            let mut value = [0xff];
            tablet.control(&request(0xa1, GET_REPORT), &mut value);
            value[0]
        };
        assert_eq!(feature(&restored), 0b0001);
        restored.reset();
        assert_eq!(feature(&restored), 0);
    }

    #[test]
    fn the_guest_reads_the_tablet_once_it_polls_its_positions() {
        let tablet = TabletMouse::default();
        let told = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&told);
        tablet.on_reading(Arc::new(move |reading| {
            record.lock().unwrap().push(reading)
        }));
        tablet.state.lock().unwrap().standard.configuration = 1;
        let mut report = [0; 8];
        // The mouse interface alone is not the tablet.
        tablet.transfer(IN | 2, &mut report);
        tablet.transfer(IN | 1, &mut report);
        tablet.transfer(IN | 1, &mut report);
        tablet.reset();
        assert_eq!(*told.lock().unwrap(), [false, true, false]);
    }
}
