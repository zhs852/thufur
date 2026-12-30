//! Planes interleave in VRAM (plane N in byte N of each dword) so chained
//! modes and linear framebuffers see plain bytes.
use crate::{
    Result,
    bus::Device,
    device::{reply, value},
    memory::{Bytes, GuestAddress, Memory},
    snapshot::Snapshot,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const PORTS: u64 = 0x3b0;
pub const PORTS_SIZE: u64 = 0x30;
pub const VBE_PORTS: u64 = 0x1ce;
pub const VBE_PORTS_SIZE: u64 = 4;
pub const WINDOW: u64 = 0xa_0000;
pub const WINDOW_SIZE: u64 = 0x2_0000;

const VBE_ID: u16 = 0xb0c5;
const VBE_INDEX_ID: usize = 0;
const VBE_XRES: usize = 1;
const VBE_YRES: usize = 2;
const VBE_BPP: usize = 3;
const VBE_ENABLE: usize = 4;
const VBE_BANK: usize = 5;
const VBE_VIRT_WIDTH: usize = 6;
const VBE_VIRT_HEIGHT: usize = 7;
const VBE_X_OFFSET: usize = 8;
const VBE_Y_OFFSET: usize = 9;
const VBE_MEMORY_64K: usize = 10;
const VBE_REGISTERS: usize = 11;
const VBE_ENABLED: u16 = 1 << 0;
const VBE_CAPABILITIES: u16 = 1 << 1;
const VBE_8BIT_DAC: u16 = 1 << 5;
const VBE_NO_CLEAR: u16 = 1 << 7;
const VBE_MAX_X: u16 = 16000;
const VBE_MAX_Y: u16 = 12000;
const VBE_MAX_BPP: u16 = 32;

const SR_MAP_MASK: usize = 2;
const SR_CHAR_MAP: usize = 3;
const SR_MEMORY: usize = 4;
const GR_SET_RESET: usize = 0;
const GR_ENABLE: usize = 1;
const GR_COMPARE: usize = 2;
const GR_ROTATE: usize = 3;
const GR_READ_MAP: usize = 4;
const GR_MODE: usize = 5;
const GR_MISC: usize = 6;
const GR_DONT_CARE: usize = 7;
const GR_BIT_MASK: usize = 8;
const AR_MODE: usize = 0x10;
const AR_PLANE: usize = 0x12;
const AR_COLOR: usize = 0x14;
const CR_HDISPLAY: usize = 1;
const CR_OVERFLOW: usize = 7;
const CR_MAX_SCAN: usize = 9;
const CR_CURSOR_START: usize = 0x0a;
const CR_CURSOR_END: usize = 0x0b;
const CR_START_HIGH: usize = 0x0c;
const CR_START_LOW: usize = 0x0d;
const CR_CURSOR_HIGH: usize = 0x0e;
const CR_CURSOR_LOW: usize = 0x0f;
const CR_VDISPLAY: usize = 0x12;
const CR_OFFSET: usize = 0x13;
const CR_MODE: usize = 0x17;

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    misc: u8,
    sr_index: u8,
    sr: [u8; 8],
    gr_index: u8,
    gr: [u8; 16],
    cr_index: u8,
    cr: Vec<u8>,
    ar_index: u8,
    ar: Vec<u8>,
    ar_data: bool,
    feature: u8,
    latch: u32,
    dac_mask: u8,
    dac_read: u8,
    dac_write: u8,
    dac_part: u8,
    dac_reading: bool,
    palette: Vec<u8>,
    retrace: u8,
    vbe_index: u16,
    vbe: [u16; VBE_REGISTERS],
}

impl Default for State {
    fn default() -> Self {
        let mut vbe = [0; VBE_REGISTERS];
        vbe[VBE_INDEX_ID] = VBE_ID;
        Self {
            misc: 0,
            sr_index: 0,
            sr: [0; 8],
            gr_index: 0,
            gr: [0; 16],
            cr_index: 0,
            cr: vec![0; 0x40],
            ar_index: 0,
            ar: vec![0; 0x20],
            ar_data: false,
            feature: 0,
            latch: 0,
            dac_mask: 0xff,
            dac_read: 0,
            dac_write: 0,
            dac_part: 0,
            dac_reading: false,
            palette: vec![0; 768],
            retrace: 0,
            vbe_index: 0,
            vbe,
        }
    }
}

#[derive(Default, Eq, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

pub struct Vga {
    vram: Memory,
    bytes: u64,
    state: Mutex<State>,
}

fn expand(bits: u8) -> u32 {
    (0..4)
        .filter(|plane| bits & 1 << plane != 0)
        .fold(0, |mask, plane| mask | 0xff << (8 * plane))
}

fn replicate(byte: u8) -> u32 {
    u32::from(byte) * 0x0101_0101
}

impl State {
    fn vbe_on(&self) -> bool {
        self.vbe[VBE_ENABLE] & VBE_ENABLED != 0
    }

    fn window(&self, offset: u64) -> Option<u64> {
        let (start, size) = match self.gr[GR_MISC] >> 2 & 3 {
            0 => (0, 0x2_0000),
            1 => (0, 0x1_0000),
            2 => (0x1_0000, 0x8000),
            _ => (0x1_8000, 0x8000),
        };
        let at = offset.checked_sub(start).filter(|&at| at < size)?;
        let bank = if self.vbe_on() {
            u64::from(self.vbe[VBE_BANK]) << 16
        } else {
            0
        };
        Some(at + bank)
    }

    fn vertical_display(&self) -> u32 {
        let overflow = u32::from(self.cr[CR_OVERFLOW]);
        let high = (overflow >> 1 & 1) << 8 | (overflow >> 6 & 1) << 9;
        (u32::from(self.cr[CR_VDISPLAY]) | high) + 1
    }

    fn color(&self, index: u8) -> u32 {
        let mode = self.ar[AR_MODE];
        let mut value = self.ar[usize::from(index & 0xf)];
        if mode & 0x80 != 0 {
            value = value & 0xf | (self.ar[AR_COLOR] & 0xf) << 4;
        } else {
            value = value & 0x3f | (self.ar[AR_COLOR] & 0xc) << 4;
        }
        self.dac(value)
    }

    fn dac(&self, index: u8) -> u32 {
        let at = usize::from(index) * 3;
        let eight = self.vbe[VBE_ENABLE] & VBE_8BIT_DAC != 0;
        let channel = |value: u8| {
            let value = u32::from(value);
            if eight {
                value
            } else {
                (value << 2 | value >> 4) & 0xff
            }
        };
        channel(self.palette[at]) << 16
            | channel(self.palette[at + 1]) << 8
            | channel(self.palette[at + 2])
    }
}

impl Vga {
    pub fn new(vram: Memory, bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            vram,
            bytes,
            state: Mutex::default(),
        })
    }

    fn load(&self, address: u64) -> u8 {
        self.vram.read_obj(GuestAddress(address)).unwrap_or(0xff)
    }

    fn store(&self, address: u64, value: u8) {
        let _ = self.vram.write_obj(value, GuestAddress(address));
    }

    fn load32(&self, address: u64) -> u32 {
        self.vram
            .read_obj(GuestAddress(address))
            .unwrap_or(u32::MAX)
    }

    fn store32(&self, address: u64, value: u32) {
        let _ = self.vram.write_obj(value, GuestAddress(address));
    }

    fn read_window(&self, state: &mut State, offset: u64) -> u8 {
        let Some(address) = state.window(offset) else {
            return 0xff;
        };
        if state.sr[SR_MEMORY] & 8 != 0 {
            return self.load(address);
        }
        if state.gr[GR_MODE] & 0x10 != 0 {
            let plane = u64::from(state.gr[GR_READ_MAP] & 2) | address & 1;
            return self.load((address & !1) << 1 | plane);
        }
        state.latch = self.load32(address * 4);
        if state.gr[GR_MODE] & 8 == 0 {
            let plane = state.gr[GR_READ_MAP] & 3;
            return (state.latch >> (8 * plane)) as u8;
        }
        let compare = expand(state.gr[GR_COMPARE]);
        let care = expand(state.gr[GR_DONT_CARE]);
        let same = !(state.latch ^ compare) & care | !care;
        let folded = same & same >> 16;
        !(!(folded & folded >> 8) as u8)
    }

    fn write_window(&self, state: &mut State, offset: u64, value: u8) {
        let Some(address) = state.window(offset) else {
            return;
        };
        if state.sr[SR_MEMORY] & 8 != 0 {
            if state.sr[SR_MAP_MASK] & 1 << (address & 3) != 0 {
                self.store(address, value);
            }
            return;
        }
        if state.sr[SR_MEMORY] & 4 == 0 {
            let plane = u64::from(state.gr[GR_READ_MAP] & 2) | address & 1;
            if state.sr[SR_MAP_MASK] & 1 << plane != 0 {
                self.store((address & !1) << 1 | plane, value);
            }
            return;
        }
        let rotate = u32::from(state.gr[GR_ROTATE] & 7);
        let rotated = value.rotate_right(rotate);
        let mut mask = state.gr[GR_BIT_MASK];
        let mode = state.gr[GR_MODE] & 3;
        let mut data = match mode {
            0 => {
                let enable = expand(state.gr[GR_ENABLE]);
                replicate(rotated) & !enable | expand(state.gr[GR_SET_RESET]) & enable
            }
            1 => state.latch,
            2 => expand(value),
            _ => {
                mask &= rotated;
                expand(state.gr[GR_SET_RESET])
            }
        };
        if mode != 1 {
            let latch = state.latch;
            data = match state.gr[GR_ROTATE] >> 3 & 3 {
                0 => data,
                1 => data & latch,
                2 => data | latch,
                _ => data ^ latch,
            };
            let mask = replicate(mask);
            data = data & mask | latch & !mask;
        }
        let planes = expand(state.sr[SR_MAP_MASK]);
        let at = address * 4;
        self.store32(at, self.load32(at) & !planes | data & planes);
    }

    fn read_port(&self, state: &mut State, port: u64) -> u8 {
        let mono = state.misc & 1 == 0;
        match port {
            0x3b4 | 0x3b5 | 0x3ba if !mono => 0xff,
            0x3d4 | 0x3d5 | 0x3da if mono => 0xff,
            0x3c0 => state.ar_index,
            0x3c1 => state.ar[usize::from(state.ar_index & 0x1f)],
            0x3c2 => 0,
            0x3c4 => state.sr_index,
            0x3c5 => state.sr[usize::from(state.sr_index & 7)],
            0x3c6 => state.dac_mask,
            0x3c7 => {
                if state.dac_reading {
                    0
                } else {
                    3
                }
            }
            0x3c8 => state.dac_write,
            0x3c9 => {
                let at = usize::from(state.dac_read) * 3 + usize::from(state.dac_part);
                let value = state.palette[at];
                state.dac_part += 1;
                if state.dac_part == 3 {
                    state.dac_part = 0;
                    state.dac_read = state.dac_read.wrapping_add(1);
                }
                value
            }
            0x3ca => state.feature,
            0x3cc => state.misc,
            0x3ce => state.gr_index,
            0x3cf => state.gr[usize::from(state.gr_index & 0xf)],
            0x3b4 | 0x3d4 => state.cr_index,
            0x3b5 | 0x3d5 => state.cr[usize::from(state.cr_index & 0x3f)],
            0x3ba | 0x3da => {
                // Display and vertical retrace toggle so that polls end.
                state.ar_data = false;
                state.retrace ^= 0x09;
                state.retrace
            }
            _ => 0xff,
        }
    }

    fn write_port(&self, state: &mut State, port: u64, value: u8) {
        let mono = state.misc & 1 == 0;
        match port {
            0x3b4 | 0x3b5 | 0x3ba if !mono => {}
            0x3d4 | 0x3d5 | 0x3da if mono => {}
            0x3c0 if !state.ar_data => {
                state.ar_index = value & 0x3f;
                state.ar_data = true;
            }
            0x3c0 => {
                state.ar[usize::from(state.ar_index & 0x1f)] = value;
                state.ar_data = false;
            }
            0x3c2 => state.misc = value,
            0x3c4 => state.sr_index = value,
            0x3c5 => state.sr[usize::from(state.sr_index & 7)] = value,
            0x3c6 => state.dac_mask = value,
            0x3c7 => {
                state.dac_read = value;
                state.dac_part = 0;
                state.dac_reading = true;
            }
            0x3c8 => {
                state.dac_write = value;
                state.dac_part = 0;
                state.dac_reading = false;
            }
            0x3c9 => {
                let at = usize::from(state.dac_write) * 3 + usize::from(state.dac_part);
                state.palette[at] = value;
                state.dac_part += 1;
                if state.dac_part == 3 {
                    state.dac_part = 0;
                    state.dac_write = state.dac_write.wrapping_add(1);
                }
            }
            0x3ce => state.gr_index = value,
            0x3cf => state.gr[usize::from(state.gr_index & 0xf)] = value,
            0x3b4 | 0x3d4 => state.cr_index = value,
            0x3b5 | 0x3d5 => {
                let index = usize::from(state.cr_index & 0x3f);
                // CR0–7 are locked by CR11's top bit, but for line compare.
                if state.cr[0x11] & 0x80 != 0 && index <= 7 {
                    if index == CR_OVERFLOW {
                        state.cr[index] = state.cr[index] & !0x10 | value & 0x10;
                    }
                    return;
                }
                state.cr[index] = value;
            }
            0x3ba | 0x3da => state.feature = value & 0x10,
            _ => {}
        }
    }

    fn read_vbe(&self, state: &State) -> u16 {
        let index = usize::from(state.vbe_index);
        if index == VBE_MEMORY_64K {
            return (self.bytes >> 16).min(0xffff) as u16;
        }
        let capabilities = state.vbe[VBE_ENABLE] & VBE_CAPABILITIES != 0;
        match index {
            VBE_XRES if capabilities => VBE_MAX_X,
            VBE_YRES if capabilities => VBE_MAX_Y,
            VBE_BPP if capabilities => VBE_MAX_BPP,
            _ => state.vbe.get(index).copied().unwrap_or(0),
        }
    }

    /// Sets the VGA registers a linear mode implies, so that the window
    /// shows plain bytes.
    fn enter_vbe(&self, state: &mut State) {
        let bpp = u32::from(state.vbe[VBE_BPP]).div_ceil(8).max(1);
        let width = u32::from(state.vbe[VBE_XRES]);
        state.vbe[VBE_VIRT_WIDTH] = width as u16;
        state.vbe[VBE_VIRT_HEIGHT] = state.vbe[VBE_YRES];
        (state.vbe[VBE_X_OFFSET], state.vbe[VBE_Y_OFFSET]) = (0, 0);
        state.vbe[VBE_BANK] = 0;
        state.gr[GR_MISC] = state.gr[GR_MISC] & !0x0c | 0x05;
        state.gr[GR_MODE] = state.gr[GR_MODE] & !0x60 | 0x40;
        state.sr[SR_MEMORY] |= 0x08;
        state.sr[SR_MAP_MASK] = 0x0f;
        state.cr[CR_MODE] |= 3;
        state.cr[CR_OFFSET] = ((width * bpp) >> 3) as u8;
    }

    fn write_vbe(&self, state: &mut State, value: u16) {
        let index = usize::from(state.vbe_index);
        match index {
            VBE_INDEX_ID => state.vbe[index] = value,
            VBE_ENABLE => {
                let was = state.vbe[index] & VBE_ENABLED != 0;
                state.vbe[index] = value;
                if value & VBE_ENABLED != 0 && !was {
                    self.enter_vbe(state);
                    if value & VBE_NO_CLEAR == 0 {
                        let bytes = u64::from(state.vbe[VBE_XRES])
                            * u64::from(state.vbe[VBE_YRES])
                            * u64::from(state.vbe[VBE_BPP]).div_ceil(8);
                        let zeros = vec![0; bytes.min(self.bytes) as usize];
                        let _ = self.vram.write_slice(&zeros, GuestAddress(0));
                    }
                }
            }
            VBE_XRES..VBE_MEMORY_64K => state.vbe[index] = value,
            _ => {}
        }
    }

    pub fn render(&self, frame: &mut Frame) {
        let state = self.state.lock().unwrap().clone();
        if state.vbe_on() {
            self.render_vbe(&state, frame);
        } else if state.ar_index & 0x20 == 0 {
            // The palette is being programmed: the screen blanks.
            frame.pixels.fill(0);
        } else if state.gr[GR_MISC] & 1 == 0 {
            self.render_text(&state, frame);
        } else {
            self.render_graphics(&state, frame);
        }
    }

    fn resize(frame: &mut Frame, width: u32, height: u32) {
        if (frame.width, frame.height) != (width, height) {
            (frame.width, frame.height) = (width, height);
            frame.pixels = vec![0; width as usize * height as usize];
        }
    }

    /// Shows a mode no larger than the maxima the device reports, with no
    /// more rows than VRAM holds, as QEMU's Bochs VBE fixes up the guest's.
    fn render_vbe(&self, state: &State, frame: &mut Frame) {
        let bpp = match u32::from(state.vbe[VBE_BPP]) {
            0 => 8,
            bpp => bpp,
        };
        let bytes = bpp.div_ceil(8) as usize;
        let width = state.vbe[VBE_XRES].clamp(1, VBE_MAX_X);
        let rows = self.bytes / (u64::from(width) * bytes as u64);
        let height = u64::from(state.vbe[VBE_YRES].clamp(1, VBE_MAX_Y)).min(rows.max(1));
        let (width, height) = (u32::from(width), height as u32);
        Self::resize(frame, width, height);
        let stride = usize::from(state.vbe[VBE_VIRT_WIDTH]) * bytes;
        let start = usize::from(state.vbe[VBE_Y_OFFSET]) * stride
            + usize::from(state.vbe[VBE_X_OFFSET]) * bytes;
        let mut line = vec![0u8; width as usize * bytes];
        for (y, row) in frame.pixels.chunks_mut(width as usize).enumerate() {
            let at = (start + y * stride) as u64;
            if self.vram.read_slice(&mut line, GuestAddress(at)).is_err() {
                row.fill(0);
                continue;
            }
            for (pixel, data) in row.iter_mut().zip(line.chunks(bytes)) {
                *pixel = match bpp {
                    8 => state.dac(data[0]),
                    15 => {
                        let v = u32::from(u16::from_le_bytes([data[0], data[1]]));
                        (v >> 10 & 31) << 19 | (v >> 5 & 31) << 11 | (v & 31) << 3
                    }
                    16 => {
                        let v = u32::from(u16::from_le_bytes([data[0], data[1]]));
                        (v >> 11 & 31) << 19 | (v >> 5 & 63) << 10 | (v & 31) << 3
                    }
                    24 => u32::from_le_bytes([data[0], data[1], data[2], 0]),
                    32 => u32::from_le_bytes([data[0], data[1], data[2], 0]),
                    _ => 0,
                };
            }
        }
    }

    pub fn text(&self, columns: usize, rows: usize) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        if state.gr[GR_MISC] & 1 != 0 {
            return None;
        }
        let start = u64::from(state.cr[CR_START_HIGH]) << 8 | u64::from(state.cr[CR_START_LOW]);
        let mut planes = vec![0u8; columns * rows * 4];
        self.vram
            .read_slice(&mut planes, GuestAddress(start * 4))
            .ok()?;
        Some(planes.into_iter().step_by(4).collect())
    }

    fn render_text(&self, state: &State, frame: &mut Frame) {
        let columns = u32::from(state.cr[CR_HDISPLAY]) + 1;
        let cell_height = u32::from(state.cr[CR_MAX_SCAN] & 0x1f) + 1;
        let cell_width = match (state.sr[1] & 1 != 0, state.sr[1] & 8 != 0) {
            (_, true) => 16,
            (true, false) => 8,
            (false, false) => 9,
        };
        let rows = state.vertical_display() / cell_height;
        if columns == 0 || rows == 0 {
            return Self::resize(frame, 640, 400);
        }
        Self::resize(frame, columns * cell_width, rows * cell_height);
        let width = frame.width as usize;
        let start = u64::from(state.cr[CR_START_HIGH]) << 8 | u64::from(state.cr[CR_START_LOW]);
        let stride = u64::from(state.cr[CR_OFFSET]) * 8;
        let map = state.sr[SR_CHAR_MAP];
        let select = |bits: u8| u64::from(bits & 1) << 2 | u64::from(bits >> 1 & 3);
        let fonts = [
            select(map >> 4 & 1 | (map & 3) << 1),
            select(map >> 5 & 1 | (map >> 2 & 3) << 1),
        ];
        let cursor = u64::from(state.cr[CR_CURSOR_HIGH]) << 8 | u64::from(state.cr[CR_CURSOR_LOW]);
        let (cursor_start, cursor_end) = (
            u32::from(state.cr[CR_CURSOR_START] & 0x1f),
            u32::from(state.cr[CR_CURSOR_END] & 0x1f),
        );
        let cursor_on = state.cr[CR_CURSOR_START] & 0x20 == 0;
        let blink = state.ar[AR_MODE] & 8 != 0;
        let line_graphics = state.ar[AR_MODE] & 4 != 0;
        let mut text = vec![0u8; columns as usize * 4];
        for row in 0..rows {
            let at = start * 4 + u64::from(row) * stride;
            if self.vram.read_slice(&mut text, GuestAddress(at)).is_err() {
                continue;
            }
            for (column, cell) in text.chunks(4).enumerate() {
                let (ch, attribute) = (cell[0], cell[1]);
                let font = fonts[usize::from(attribute >> 3 & 1)] * 0x2000 * 4 + 2;
                let background = if blink {
                    attribute >> 4 & 7
                } else {
                    attribute >> 4
                };
                let (foreground, background) =
                    (state.color(attribute & 0xf), state.color(background));
                let here = start + u64::from(row) * stride / 4 + column as u64;
                let under_cursor = cursor_on && here == cursor;
                for line in 0..cell_height {
                    let glyph = self.load(font + (u64::from(ch) * 32 + u64::from(line)) * 4);
                    let shown = under_cursor && (cursor_start..=cursor_end).contains(&line);
                    let y = (row * cell_height + line) as usize;
                    let x = column * cell_width as usize;
                    let pixels = &mut frame.pixels[y * width + x..][..cell_width as usize];
                    for (bit, pixel) in pixels.iter_mut().enumerate() {
                        let set = match bit / (cell_width as usize / 8).max(1) {
                            8 => line_graphics && (0xc0..=0xdf).contains(&ch) && glyph & 1 != 0,
                            bit => glyph & 0x80 >> bit != 0,
                        };
                        *pixel = if set || shown { foreground } else { background };
                    }
                }
            }
        }
    }

    fn render_graphics(&self, state: &State, frame: &mut Frame) {
        let shift = state.gr[GR_MODE] >> 5 & 3;
        let dots = (u32::from(state.cr[CR_HDISPLAY]) + 1) * 8;
        let height = state.vertical_display();
        let scan =
            u32::from(state.cr[CR_MAX_SCAN] & 0x1f) + 1 + u32::from(state.cr[CR_MAX_SCAN] >> 7);
        let width = if shift >= 2 { dots / 2 } else { dots };
        let rows = height / scan.max(1);
        if width == 0 || rows == 0 {
            return Self::resize(frame, 640, 400);
        }
        Self::resize(frame, width, rows);
        let start = u64::from(state.cr[CR_START_HIGH]) << 8 | u64::from(state.cr[CR_START_LOW]);
        let stride = u64::from(state.cr[CR_OFFSET]) * 8;
        let planes = state.ar[AR_PLANE] & 0xf;
        let mut line = vec![0u8; (dots as usize / 8 + 1) * 4 * 2];
        for (y, row) in frame.pixels.chunks_mut(width as usize).enumerate() {
            let y = y as u64;
            // The CRTC's compatibility modes interleave rows in banks.
            let mut at = start * 4 + y / 2 * stride;
            if state.cr[CR_MODE] & 1 != 0 {
                at = start * 4 + y * stride;
            } else {
                at += (y & 1) << 15;
            }
            if self.vram.read_slice(&mut line, GuestAddress(at)).is_err() {
                row.fill(0);
                continue;
            }
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = match shift {
                    0 => {
                        let cell = &line[x / 8 * 4..][..4];
                        let bit = 7 - x % 8;
                        let index = (0..4)
                            .fold(0, |index, plane| index | (cell[plane] >> bit & 1) << plane);
                        state.color(index & planes)
                    }
                    1 => {
                        let cell = &line[x / 8 * 4..][..4];
                        let byte = cell[x / 4 % 2];
                        state.color(byte >> (6 - 2 * (x % 4)) & 3)
                    }
                    _ => state.dac(line[x]),
                };
            }
        }
    }
}

pub struct Ports(pub Arc<Vga>);

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.0.state.lock().unwrap();
        for (at, byte) in (offset..).zip(data) {
            *byte = self.0.read_port(&mut state, PORTS + at);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        for (at, &byte) in (offset..).zip(data) {
            self.0.write_port(&mut state, PORTS + at, byte);
        }
    }
}

pub struct VbePorts(pub Arc<Vga>);

impl Device for VbePorts {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.0.state.lock().unwrap();
        let value = match offset {
            0 => state.vbe_index,
            _ => self.0.read_vbe(&state),
        };
        reply(data, value.into());
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        let written = value(data) as u16;
        match offset {
            0 => state.vbe_index = written,
            _ => self.0.write_vbe(&mut state, written),
        }
    }
}

pub struct Window(pub Arc<Vga>);

impl Device for Window {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.0.state.lock().unwrap();
        for (at, byte) in (offset..).zip(data) {
            *byte = self.0.read_window(&mut state, at);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut state = self.0.state.lock().unwrap();
        for (at, &byte) in (offset..).zip(data) {
            self.0.write_window(&mut state, at, byte);
        }
    }
}

impl Snapshot for Vga {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}
