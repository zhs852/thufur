use crate::{
    bus::Device,
    device::{reply, value},
    irq::Msi,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

const CAPABILITY_ID: u32 = 0x11;
const ENABLE: u16 = 1 << 15;
const FUNCTION_MASK: u16 = 1 << 14;
const VECTOR_MASKED: u32 = 1;
const ENTRY: u64 = 16;

#[derive(Clone, Copy)]
pub struct Layout {
    pub bar: u8,
    pub table: u32,
    pub pending: u32,
    pub vectors: u16,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    control: u16,
    entries: Vec<[u32; 4]>,
    pending: Vec<bool>,
}

impl State {
    fn masked(&self, index: usize) -> bool {
        self.entries[index][3] & VECTOR_MASKED != 0
    }
}

pub struct Vectors {
    layout: Layout,
    sink: Arc<dyn Msi>,
    state: Mutex<State>,
}

impl Vectors {
    pub fn new(layout: Layout, sink: Arc<dyn Msi>) -> Arc<Self> {
        let count = usize::from(layout.vectors);
        Arc::new(Self {
            layout,
            sink,
            state: Mutex::new(State {
                control: 0,
                entries: vec![[0, 0, 0, VECTOR_MASKED]; count],
                pending: vec![false; count],
            }),
        })
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn enabled(&self) -> bool {
        self.state.lock().unwrap().control & ENABLE != 0
    }

    /// Signals `vector`: its message now, or its pending bit while it or
    /// the function is masked or the function may not master the bus.
    pub fn notify(&self, vector: u16, master: bool) {
        let mut state = self.state.lock().unwrap();
        let index = usize::from(vector);
        if state.control & ENABLE == 0 || index >= state.entries.len() {
            return;
        }
        if !master || state.control & FUNCTION_MASK != 0 || state.masked(index) {
            state.pending[index] = true;
        } else {
            self.send(&state, index);
        }
    }

    fn send(&self, state: &State, index: usize) {
        let [low, high, data, _] = state.entries[index];
        self.sink.send(u64::from(high) << 32 | u64::from(low), data);
    }

    fn release(&self, state: &mut State) {
        if state.control & (ENABLE | FUNCTION_MASK) != ENABLE {
            return;
        }
        for index in 0..state.entries.len() {
            if state.pending[index] && !state.masked(index) {
                state.pending[index] = false;
                self.send(state, index);
            }
        }
    }

    pub fn read_capability(&self, offset: u16) -> u32 {
        let layout = self.layout;
        match offset {
            0 => {
                let control = self.state.lock().unwrap().control | (layout.vectors - 1);
                u32::from(control) << 16 | CAPABILITY_ID
            }
            4 => layout.table | u32::from(layout.bar),
            8 => layout.pending | u32::from(layout.bar),
            _ => 0,
        }
    }

    pub fn write_capability(&self, offset: u16, value: u32, mask: u32) {
        if offset != 0 {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let old = u32::from(state.control) << 16;
        state.control = ((old & !mask | value & mask) >> 16) as u16 & (ENABLE | FUNCTION_MASK);
        self.release(&mut state);
    }

    pub fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn restore(&self, saved: State) {
        let count = usize::from(self.layout.vectors);
        if saved.entries.len() == count && saved.pending.len() == count {
            *self.state.lock().unwrap() = saved;
        }
    }
}

/// MSI-X table accesses must be aligned dwords or quadwords.
impl Device for Vectors {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let state = self.state.lock().unwrap();
        let (table, pending) = (u64::from(self.layout.table), u64::from(self.layout.pending));
        let entries = state.entries.len() as u64;
        let value = if (table..table + entries * ENTRY).contains(&offset) {
            let at = offset - table;
            let entry = state.entries[(at / ENTRY) as usize];
            let word = |index: u64| u64::from(entry[index as usize]);
            let index = at % ENTRY / 4;
            match data.len() {
                8 if index.is_multiple_of(2) => word(index) | word(index + 1) << 32,
                _ => word(index) >> (8 * (at % 4)),
            }
        } else if (pending..pending + entries.div_ceil(64) * 8).contains(&offset) {
            let bits = (state.pending.iter().enumerate())
                .filter(|&(_, &set)| set)
                .fold(0u128, |bits, (index, _)| bits | 1 << index);
            (bits >> (8 * (offset - pending))) as u64
        } else {
            0
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let table = u64::from(self.layout.table);
        let mut state = self.state.lock().unwrap();
        let entries = state.entries.len() as u64;
        if !(table..table + entries * ENTRY).contains(&offset) || !offset.is_multiple_of(4) {
            return;
        }
        let at = offset - table;
        let (entry, first) = ((at / ENTRY) as usize, (at % ENTRY / 4) as usize);
        let value = value(data);
        let words = [value as u32, (value >> 32) as u32];
        for (index, &word) in (first..4).zip(&words[..data.len() / 4]) {
            state.entries[entry][index] = match index {
                3 => word & VECTOR_MASKED,
                _ => word,
            };
        }
        self.release(&mut state);
    }
}
