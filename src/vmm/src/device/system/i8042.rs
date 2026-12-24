//! The i8042 keyboard controller at ports 0x60 and 0x64, with a PS/2
//! keyboard on IRQ 1 and a PS/2 mouse on IRQ 12. Host keys arrive as USB HID
//! usages and leave as scan set 2, translated to set 1 where the controller
//! or the guest asks. Its output port carries the A20 gate and the CPU reset.
use crate::{
    Result,
    bus::Device,
    device::{Detents, Platform, reply},
    irq::Line,
    snapshot::Snapshot,
    tree::{Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub const DATA: u64 = 0x60;
pub const COMMAND: u64 = 0x64;

const STATUS_OBF: u8 = 1 << 0;
const STATUS_SYS: u8 = 1 << 2;
const STATUS_CMD: u8 = 1 << 3;
const STATUS_UNLOCKED: u8 = 1 << 4;
const STATUS_AUX: u8 = 1 << 5;

const MODE_KBD_INT: u8 = 1 << 0;
const MODE_AUX_INT: u8 = 1 << 1;
const MODE_SYS: u8 = 1 << 2;
const MODE_DISABLE_KBD: u8 = 1 << 4;
const MODE_DISABLE_AUX: u8 = 1 << 5;
const MODE_XLATE: u8 = 1 << 6;

const OUTPUT_RESET: u8 = 1 << 0;
const OUTPUT_A20: u8 = 1 << 1;

const ACK: u8 = 0xfa;
/// The most bytes either device queues.
const QUEUE: usize = 256;

/// What the output port reaches.
pub trait Outputs: Send + Sync {
    fn a20(&self, enabled: bool);
    fn reset(&self);
}

/// The controller's translation of scan set 2 to set 1.
const TRANSLATE: [u8; 128] = [
    0xff, 0x43, 0x41, 0x3f, 0x3d, 0x3b, 0x3c, 0x58, 0x64, 0x44, 0x42, 0x40, 0x3e, 0x0f, 0x29, 0x59,
    0x65, 0x38, 0x2a, 0x70, 0x1d, 0x10, 0x02, 0x5a, 0x66, 0x71, 0x2c, 0x1f, 0x1e, 0x11, 0x03, 0x5b,
    0x67, 0x2e, 0x2d, 0x20, 0x12, 0x05, 0x04, 0x5c, 0x68, 0x39, 0x2f, 0x21, 0x14, 0x13, 0x06, 0x5d,
    0x69, 0x31, 0x30, 0x23, 0x22, 0x15, 0x07, 0x5e, 0x6a, 0x72, 0x32, 0x24, 0x16, 0x08, 0x09, 0x5f,
    0x6b, 0x33, 0x25, 0x17, 0x18, 0x0b, 0x0a, 0x60, 0x6c, 0x34, 0x35, 0x26, 0x27, 0x19, 0x0c, 0x61,
    0x6d, 0x73, 0x28, 0x74, 0x1a, 0x0d, 0x62, 0x6e, 0x3a, 0x36, 0x1c, 0x1b, 0x75, 0x2b, 0x63, 0x76,
    0x55, 0x56, 0x77, 0x78, 0x79, 0x7a, 0x0e, 0x7b, 0x7c, 0x4f, 0x7d, 0x4b, 0x47, 0x7e, 0x7f, 0x6f,
    0x52, 0x53, 0x50, 0x4c, 0x4d, 0x48, 0x01, 0x45, 0x57, 0x4e, 0x51, 0x4a, 0x37, 0x46, 0x54, 0x80,
];

/// F7's set 2 code, the one beyond the table.
const F7: u8 = 0x83;
const EXTENDED: u16 = 0x100;

/// The set 2 code of HID usage `usage`, extended ones with [`EXTENDED`].
fn scan_code(usage: u8) -> Option<u16> {
    const LETTERS: [u8; 26] = [
        0x1c, 0x32, 0x21, 0x23, 0x24, 0x2b, 0x34, 0x33, 0x43, 0x3b, 0x42, 0x4b, 0x3a, 0x31, 0x44,
        0x4d, 0x15, 0x2d, 0x1b, 0x2c, 0x3c, 0x2a, 0x1d, 0x22, 0x35, 0x1a,
    ];
    const DIGITS: [u8; 10] = [0x16, 0x1e, 0x26, 0x25, 0x2e, 0x36, 0x3d, 0x3e, 0x46, 0x45];
    const FUNCTIONS: [u8; 12] = [
        0x05, 0x06, 0x04, 0x0c, 0x03, 0x0b, F7, 0x0a, 0x01, 0x09, 0x78, 0x07,
    ];
    const KEYPAD: [u8; 10] = [0x69, 0x72, 0x7a, 0x6b, 0x73, 0x74, 0x6c, 0x75, 0x7d, 0x70];
    let code = match usage {
        0x04..=0x1d => LETTERS[usize::from(usage - 0x04)].into(),
        0x1e..=0x27 => DIGITS[usize::from(usage - 0x1e)].into(),
        0x28 => 0x5a,
        0x29 => 0x76,
        0x2a => 0x66,
        0x2b => 0x0d,
        0x2c => 0x29,
        0x2d => 0x4e,
        0x2e => 0x55,
        0x2f => 0x54,
        0x30 => 0x5b,
        0x31 | 0x32 => 0x5d,
        0x33 => 0x4c,
        0x34 => 0x52,
        0x35 => 0x0e,
        0x36 => 0x41,
        0x37 => 0x49,
        0x38 => 0x4a,
        0x39 => 0x58,
        0x3a..=0x45 => FUNCTIONS[usize::from(usage - 0x3a)].into(),
        0x46 => EXTENDED | 0x7c,
        0x47 => 0x7e,
        0x49 => EXTENDED | 0x70,
        0x4a => EXTENDED | 0x6c,
        0x4b => EXTENDED | 0x7d,
        0x4c => EXTENDED | 0x71,
        0x4d => EXTENDED | 0x69,
        0x4e => EXTENDED | 0x7a,
        0x4f => EXTENDED | 0x74,
        0x50 => EXTENDED | 0x6b,
        0x51 => EXTENDED | 0x72,
        0x52 => EXTENDED | 0x75,
        0x53 => 0x77,
        0x54 => EXTENDED | 0x4a,
        0x55 => 0x7c,
        0x56 => 0x7b,
        0x57 => 0x79,
        0x58 => EXTENDED | 0x5a,
        0x59..=0x62 => KEYPAD[usize::from(usage - 0x59)].into(),
        0x63 => 0x71,
        0x64 => 0x61,
        0x65 => EXTENDED | 0x2f,
        0xe0 => 0x14,
        0xe1 => 0x12,
        0xe2 => 0x11,
        0xe3 => EXTENDED | 0x1f,
        0xe4 => EXTENDED | 0x14,
        0xe5 => 0x59,
        0xe6 => EXTENDED | 0x11,
        0xe7 => EXTENDED | 0x27,
        _ => return None,
    };
    Some(code)
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    mode: u8,
    status: u8,
    output: u8,
    /// The controller command waiting for its data byte.
    pending: Option<u8>,
    keyboard: VecDeque<u8>,
    mouse: VecDeque<u8>,
    /// The keyboard command waiting for its argument.
    keyboard_command: Option<u8>,
    keyboard_on: bool,
    scan_set: u8,
    /// The mouse command waiting for its argument.
    mouse_command: Option<u8>,
    mouse_on: bool,
    mouse_rate: u8,
    mouse_resolution: u8,
    /// The last three sample rates, which switch on the wheel.
    rates: [u8; 3],
    wheel: bool,
    #[serde(skip)]
    turned: Detents,
}

pub struct I8042 {
    state: Mutex<State>,
    keyboard_line: Box<dyn Line>,
    mouse_line: Box<dyn Line>,
    outputs: Box<dyn Outputs>,
}

impl I8042 {
    pub fn new(
        keyboard_line: Box<dyn Line>,
        mouse_line: Box<dyn Line>,
        outputs: Box<dyn Outputs>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                mode: MODE_KBD_INT | MODE_AUX_INT,
                status: STATUS_CMD | STATUS_UNLOCKED,
                output: OUTPUT_RESET | OUTPUT_A20,
                keyboard_on: true,
                scan_set: 2,
                mouse_rate: 100,
                mouse_resolution: 2,
                ..State::default()
            }),
            keyboard_line,
            mouse_line,
            outputs,
        })
    }

    /// Moves the next byte into the output buffer and drives the lines.
    fn update(&self, state: &mut State) {
        if state.status & STATUS_OBF == 0 {
            if !state.keyboard.is_empty() && state.mode & MODE_DISABLE_KBD == 0 {
                state.status |= STATUS_OBF;
                state.status &= !STATUS_AUX;
            } else if !state.mouse.is_empty() && state.mode & MODE_DISABLE_AUX == 0 {
                state.status |= STATUS_OBF | STATUS_AUX;
            }
        }
        let full = state.status & STATUS_OBF != 0;
        let aux = state.status & STATUS_AUX != 0;
        self.keyboard_line
            .set(full && !aux && state.mode & MODE_KBD_INT != 0);
        self.mouse_line
            .set(full && aux && state.mode & MODE_AUX_INT != 0);
    }

    fn push_keyboard(&self, state: &mut State, bytes: &[u8]) {
        if state.keyboard.len() + bytes.len() <= QUEUE {
            state.keyboard.extend(bytes);
        }
        self.update(state);
    }

    fn push_mouse(&self, state: &mut State, bytes: &[u8]) {
        if state.mouse.len() + bytes.len() <= QUEUE {
            state.mouse.extend(bytes);
        }
        self.update(state);
    }

    /// Moves the mouse by `dx` and `dy`, `dy` growing downward, and its
    /// wheel by `wheel` detents away from the user, with `buttons` held
    /// (left, right and middle from bit 0), while the guest has it report:
    /// in as many packets as the motion takes, each moving at most 255 and
    /// the wheel at most 7.
    pub fn mouse(&self, dx: i32, dy: i32, wheel: i32, buttons: u8) {
        let mut state = self.state.lock().unwrap();
        if !state.mouse_on {
            return;
        }
        // PS/2 counts Y upward and the wheel toward the user.
        let (mut dx, mut dy, mut dz) = (dx, -dy, if state.wheel { -wheel } else { 0 });
        loop {
            let (x, y, z) = (dx.clamp(-255, 255), dy.clamp(-255, 255), dz.clamp(-8, 7));
            let signs = u8::from(x < 0) << 4 | u8::from(y < 0) << 5;
            let mut packet = vec![0x08 | signs | buttons & 0b111, x as u8, y as u8];
            if state.wheel {
                packet.push(z as u8);
            }
            self.push_mouse(&mut state, &packet);
            (dx, dy, dz) = (dx - x, dy - y, dz - z);
            if dx == 0 && dy == 0 && dz == 0 {
                break;
            }
        }
    }

    /// Turns the wheel as [`Mouse`](crate::control::Mouse) does, though PS/2
    /// carries only whole detents.
    pub fn scroll(&self, turn: i16) {
        let detents = self.state.lock().unwrap().turned.add(turn);
        if detents != 0 {
            self.mouse(0, 0, detents.into(), 0);
        }
    }

    pub fn key(&self, usage: u8, down: bool) {
        let Some(code) = scan_code(usage) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if !state.keyboard_on {
            return;
        }
        let mut bytes = Vec::with_capacity(3);
        if code & EXTENDED != 0 {
            bytes.push(0xe0);
        }
        let code = code as u8;
        if state.mode & MODE_XLATE != 0 || state.scan_set == 1 {
            let translated = match code {
                F7 => 0x41,
                code => TRANSLATE[usize::from(code)],
            };
            bytes.push(if down { translated } else { translated | 0x80 });
        } else {
            if !down {
                bytes.push(0xf0);
            }
            bytes.push(code);
        }
        self.push_keyboard(&mut state, &bytes);
    }

    fn keyboard_write(&self, state: &mut State, value: u8) {
        if let Some(command) = state.keyboard_command.take() {
            let mut answer = vec![ACK];
            if command == 0xf0 {
                match value {
                    0 => answer.push(state.scan_set),
                    1..=3 => state.scan_set = value,
                    _ => {}
                }
            }
            return self.push_keyboard(state, &answer);
        }
        match value {
            0xed | 0xf0 | 0xf3 => {
                state.keyboard_command = Some(value);
                self.push_keyboard(state, &[ACK]);
            }
            0xee => self.push_keyboard(state, &[0xee]),
            0xf2 => {
                let second = if state.mode & MODE_XLATE != 0 {
                    0x41
                } else {
                    0x83
                };
                self.push_keyboard(state, &[ACK, 0xab, second]);
            }
            0xf4 => {
                state.keyboard_on = true;
                self.push_keyboard(state, &[ACK]);
            }
            0xf5 => {
                state.keyboard_on = false;
                state.scan_set = 2;
                self.push_keyboard(state, &[ACK]);
            }
            0xf6 => {
                state.keyboard_on = true;
                state.scan_set = 2;
                self.push_keyboard(state, &[ACK]);
            }
            0xff => {
                state.keyboard_on = true;
                state.scan_set = 2;
                state.keyboard.clear();
                self.push_keyboard(state, &[ACK, 0xaa]);
            }
            _ => self.push_keyboard(state, &[0xfe]),
        }
    }

    fn mouse_write(&self, state: &mut State, value: u8) {
        if let Some(command) = state.mouse_command.take() {
            match command {
                0xe8 => state.mouse_resolution = value,
                _ => {
                    state.mouse_rate = value;
                    state.rates = [state.rates[1], state.rates[2], value];
                    if state.rates == [200, 100, 80] {
                        state.wheel = true;
                    }
                }
            }
            return self.push_mouse(state, &[ACK]);
        }
        match value {
            0xe8 | 0xf3 => {
                state.mouse_command = Some(value);
                self.push_mouse(state, &[ACK]);
            }
            0xe9 => {
                let enabled = u8::from(state.mouse_on) << 5;
                let (resolution, rate) = (state.mouse_resolution, state.mouse_rate);
                self.push_mouse(state, &[ACK, enabled, resolution, rate]);
            }
            0xf2 => {
                let id = if state.wheel { 3 } else { 0 };
                self.push_mouse(state, &[ACK, id]);
            }
            0xeb => self.push_mouse(state, &[ACK, 0x08, 0, 0]),
            0xf4 => {
                state.mouse_on = true;
                self.push_mouse(state, &[ACK]);
            }
            0xf5 => {
                state.mouse_on = false;
                self.push_mouse(state, &[ACK]);
            }
            0xf6 | 0xff => {
                (state.mouse_on, state.wheel) = (false, false);
                (state.mouse_rate, state.mouse_resolution) = (100, 2);
                state.mouse.clear();
                if value == 0xff {
                    self.push_mouse(state, &[ACK, 0xaa, 0]);
                } else {
                    self.push_mouse(state, &[ACK]);
                }
            }
            _ => self.push_mouse(state, &[ACK]),
        }
    }

    fn set_output(&self, state: &mut State, value: u8) {
        let changed = state.output ^ value;
        state.output = value;
        if changed & OUTPUT_A20 != 0 {
            self.outputs.a20(value & OUTPUT_A20 != 0);
        }
        if value & OUTPUT_RESET == 0 {
            self.outputs.reset();
        }
    }

    fn command(&self, state: &mut State, value: u8) {
        match value {
            0x20 => {
                let mode = state.mode;
                self.reply(state, mode);
            }
            0x60 | 0xd1 | 0xd2 | 0xd3 | 0xd4 => state.pending = Some(value),
            0xa7 => state.mode |= MODE_DISABLE_AUX,
            0xa8 => state.mode &= !MODE_DISABLE_AUX,
            0xa9 | 0xab => self.reply(state, 0),
            0xaa => {
                state.status |= STATUS_SYS;
                self.reply(state, 0x55);
            }
            0xad => state.mode |= MODE_DISABLE_KBD,
            0xae => state.mode &= !MODE_DISABLE_KBD,
            0xc0 => self.reply(state, 0x80),
            0xd0 => {
                let output = state.output;
                self.reply(state, output);
            }
            0xdd => self.set_output(state, state.output & !OUTPUT_A20),
            0xdf => self.set_output(state, state.output | OUTPUT_A20),
            0xf0..=0xff if value & 1 == 0 => self.outputs.reset(),
            _ => {}
        }
        self.update(state);
    }

    /// Puts a controller answer ahead of what the keyboard queued.
    fn reply(&self, state: &mut State, value: u8) {
        state.keyboard.push_front(value);
        if state.status & STATUS_OBF != 0 && state.status & STATUS_AUX == 0 {
            // The byte in the buffer is the queue's first; it stays first.
            state.keyboard.swap(0, 1);
        }
        let mode = state.mode;
        state.mode &= !MODE_DISABLE_KBD;
        self.update(state);
        state.mode = mode;
    }

    fn write_data(&self, state: &mut State, value: u8) {
        match state.pending.take() {
            None => self.keyboard_write(state, value),
            Some(0x60) => {
                state.mode = value;
                state.status = state.status & !STATUS_SYS | value & MODE_SYS;
            }
            Some(0xd1) => self.set_output(state, value),
            Some(0xd2) => self.push_keyboard(state, &[value]),
            Some(0xd3) => self.push_mouse(state, &[value]),
            Some(_) => self.mouse_write(state, value),
        }
        self.update(state);
    }

    fn read_data(&self, state: &mut State) -> u8 {
        let queue = if state.status & STATUS_AUX != 0 {
            &mut state.mouse
        } else {
            &mut state.keyboard
        };
        let full = state.status & STATUS_OBF != 0;
        let value = match full {
            true => queue.pop_front().unwrap_or(0),
            false => queue.front().copied().unwrap_or(0),
        };
        state.status &= !(STATUS_OBF | STATUS_AUX);
        // The next byte needs a rising edge of its own.
        self.keyboard_line.set(false);
        self.mouse_line.set(false);
        self.update(state);
        value
    }
}

/// The data and status ports, as offsets from port 0x60: one device serves
/// both windows.
impl Device for I8042 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            0 => self.read_data(&mut state),
            _ => state.status,
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.state.lock().unwrap();
        match offset {
            0 => self.write_data(&mut state, data[0]),
            _ => self.command(&mut state, data[0]),
        }
    }
}

pub struct Control(pub Arc<I8042>);

impl Device for Control {
    fn read(&self, _: u64, data: &mut [u8]) {
        self.0.read(1, data);
    }

    fn write(&self, _: u64, data: &[u8]) {
        self.0.write(1, data);
    }
}

impl Snapshot for I8042 {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        *state = saved;
        self.update(&mut state);
        Ok(())
    }
}

impl Platform for I8042 {
    const NAME: &'static str = "i8042";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![
            (0, 1, Arc::clone(self) as _),
            (COMMAND - DATA, 1, Arc::new(Control(Arc::clone(self)))),
        ]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
