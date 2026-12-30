//! Modern virtio 1.x over PCI using INTx (ARM64 boards do not deliver
//! MSI/MSI-X).
pub mod fs;
mod queue;

use crate::{
    bus::Device,
    device::pci::{Dma, Identity, Link, Vendor},
};
use queue::{Chain, Queue};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard};

const VENDOR: u16 = 0x1af4;
const VERSION_1: u64 = 1 << 32;
const INDIRECT: u64 = 1 << 28;

const COMMON: u64 = 0x0000;
const COMMON_SIZE: u64 = 0x38;
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const NOTIFY_STRIDE: u32 = 4;
pub const BAR_SIZE: u64 = 0x4000;

const FEATURES_OK: u8 = 8;

const NO_VECTOR: u16 = 0xffff;

pub const fn identity(id: u16, class: u32) -> Identity {
    Identity {
        vendor: VENDOR,
        device: 0x1040 + id,
        revision: 1,
        class,
        subsystem_vendor: VENDOR,
        subsystem: 0x1100,
    }
}

pub struct Capabilities;

impl Capabilities {
    fn bytes() -> [u8; 0x44] {
        // Kind, offset, length and the next capability's position; the
        // notify capability carries its stride after the common fields.
        const LIST: [(u8, u32, u32, u8); 4] = [
            (1, COMMON as u32, COMMON_SIZE as u32, 0x50),
            (2, NOTIFY as u32, 0x1000, 0x64),
            (3, ISR as u32, 1, 0x74),
            (4, DEVICE as u32, 0x1000, 0),
        ];
        let mut bytes = [0; 0x44];
        let mut at = 0;
        for (kind, offset, length, next) in LIST {
            let size = if kind == 2 { 20 } else { 16 };
            let cap = &mut bytes[at..at + size];
            cap[..4].copy_from_slice(&[0x09, next, size as u8, kind]);
            cap[8..12].copy_from_slice(&offset.to_le_bytes());
            cap[12..16].copy_from_slice(&length.to_le_bytes());
            if kind == 2 {
                cap[16..20].copy_from_slice(&NOTIFY_STRIDE.to_le_bytes());
            }
            at += size;
        }
        bytes
    }
}

impl Vendor for Capabilities {
    fn read_vendor(&self, offset: u16) -> u32 {
        let at = usize::from(offset - 0x40);
        Self::bytes()
            .get(at..at + 4)
            .map_or(0, |dword| u32::from_le_bytes(dword.try_into().unwrap()))
    }

    fn write_vendor(&self, _: u16, _: u32, _: u32) {}
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct State {
    status: u8,
    device_select: u32,
    driver_select: u32,
    driver_features: u64,
    queue_select: u16,
    queues: Vec<Queue>,
    isr: u8,
    /// Counts the guest's resets, so work begun before one ends unseen.
    resets: u32,
}

impl State {
    fn new(queues: usize, resets: u32) -> Self {
        Self {
            status: 0,
            device_select: 0,
            driver_select: 0,
            driver_features: 0,
            queue_select: 0,
            queues: vec![Queue::default(); queues],
            isr: 0,
            resets,
        }
    }
}

pub struct Transport {
    dma: Dma,
    link: Arc<Link>,
    features: u64,
    config: Vec<u8>,
    notified: Box<dyn Fn(u16) + Send + Sync>,
    state: Mutex<State>,
}

impl Transport {
    pub fn new(
        dma: Dma,
        link: Arc<Link>,
        features: u64,
        queues: u16,
        config: Vec<u8>,
        notified: Box<dyn Fn(u16) + Send + Sync>,
    ) -> Self {
        Self {
            dma,
            link,
            features: features | VERSION_1 | INDIRECT,
            config,
            notified,
            state: Mutex::new(State::new(usize::from(queues), 0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn resets(&self) -> u32 {
        self.lock().resets
    }

    pub fn pop(&self, queue: u16) -> Option<Chain> {
        let mut state = self.lock();
        let resets = state.resets;
        let indirect = state.driver_features & INDIRECT != 0;
        let queue = state.queues.get_mut(usize::from(queue))?;
        queue.pop(&self.dma, indirect, resets)
    }

    pub fn push(&self, queue: u16, chain: &Chain, written: u32) {
        let mut state = self.lock();
        if chain.resets != state.resets {
            return;
        }
        let Some(queue) = state.queues.get_mut(usize::from(queue)) else {
            return;
        };
        if queue.push(&self.dma, chain.head, written) {
            state.isr |= 1;
            self.link.interrupt(true);
        }
    }

    pub fn dma(&self) -> &Dma {
        &self.dma
    }

    pub fn save(&self) -> State {
        self.lock().clone()
    }

    pub fn restore(&self, state: State) {
        let level = state.isr != 0;
        *self.lock() = state;
        self.link.interrupt(level);
    }

    fn reset(&self, state: &mut State) {
        *state = State::new(state.queues.len(), state.resets.wrapping_add(1));
        self.link.interrupt(false);
    }

    fn common(&self, state: &State) -> [u8; COMMON_SIZE as usize] {
        let mut bytes = [0; COMMON_SIZE as usize];
        let mut put = |at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        let half = |value: u64, select: u32| match select {
            0 => value as u32,
            1 => (value >> 32) as u32,
            _ => 0,
        };
        put(0x00, &state.device_select.to_le_bytes());
        put(
            0x04,
            &half(self.features, state.device_select).to_le_bytes(),
        );
        put(0x08, &state.driver_select.to_le_bytes());
        put(
            0x0c,
            &half(state.driver_features, state.driver_select).to_le_bytes(),
        );
        put(0x10, &NO_VECTOR.to_le_bytes());
        put(0x12, &(state.queues.len() as u16).to_le_bytes());
        put(0x14, &[state.status, 0]);
        put(0x16, &state.queue_select.to_le_bytes());
        if let Some(queue) = state.queues.get(usize::from(state.queue_select)) {
            put(0x18, &queue.size.to_le_bytes());
            put(0x1a, &NO_VECTOR.to_le_bytes());
            put(0x1c, &u16::from(queue.enabled).to_le_bytes());
            put(0x1e, &state.queue_select.to_le_bytes());
            put(0x20, &queue.descriptors.to_le_bytes());
            put(0x28, &queue.available.to_le_bytes());
            put(0x30, &queue.used.to_le_bytes());
        }
        bytes
    }

    fn write_common(&self, offset: u64, data: &[u8]) {
        let mut state = self.lock();
        let mut bytes = self.common(&state);
        let at = offset as usize;
        let Some(field) = bytes.get_mut(at..at + data.len()) else {
            return;
        };
        field.copy_from_slice(data);
        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        match at {
            0x00 => state.device_select = u32_at(0x00),
            0x08 => state.driver_select = u32_at(0x08),
            0x0c => {
                let value = u64::from(u32_at(0x0c));
                state.driver_features = match state.driver_select {
                    0 => state.driver_features & !0xffff_ffff | value,
                    1 => state.driver_features & 0xffff_ffff | value << 32,
                    _ => state.driver_features,
                };
            }
            0x14 => {
                let mut status = bytes[0x14];
                if status == 0 {
                    self.reset(&mut state);
                    return;
                }
                let features = state.driver_features;
                if status & FEATURES_OK != 0
                    && state.status & FEATURES_OK == 0
                    && (features & !self.features != 0 || features & VERSION_1 == 0)
                {
                    status &= !FEATURES_OK;
                }
                state.status = status;
            }
            0x16 => state.queue_select = u16_at(0x16),
            0x18..0x38 => {
                let select = usize::from(state.queue_select);
                let Some(queue) = state.queues.get_mut(select) else {
                    return;
                };
                // A queue's layout is the driver's until it enables it.
                if queue.enabled && at != 0x1c {
                    return;
                }
                match at {
                    0x18 => queue.size = u16_at(0x18).min(queue::MAX_SIZE),
                    0x1c => queue.enabled = u16_at(0x1c) == 1,
                    0x20 | 0x24 => queue.descriptors = u64_at(0x20),
                    0x28 | 0x2c => queue.available = u64_at(0x28),
                    0x30 | 0x34 => queue.used = u64_at(0x30),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

impl Device for Transport {
    fn read(&self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        let end = offset + data.len() as u64;
        match offset {
            COMMON..ISR if end <= COMMON + COMMON_SIZE => {
                let bytes = self.common(&self.lock());
                let at = (offset - COMMON) as usize;
                data.copy_from_slice(&bytes[at..at + data.len()]);
            }
            ISR => {
                let mut state = self.lock();
                data[0] = std::mem::take(&mut state.isr);
                self.link.interrupt(false);
            }
            DEVICE..NOTIFY => {
                let at = (offset - DEVICE) as usize;
                for (index, byte) in data.iter_mut().enumerate() {
                    *byte = self.config.get(at + index).copied().unwrap_or(0);
                }
            }
            _ => {}
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let end = offset + data.len() as u64;
        match offset {
            COMMON..ISR if end <= COMMON + COMMON_SIZE => self.write_common(offset - COMMON, data),
            NOTIFY.. => {
                let queue = (offset - NOTIFY) / u64::from(NOTIFY_STRIDE);
                if let Ok(queue) = u16::try_from(queue) {
                    (self.notified)(queue);
                }
            }
            _ => {}
        }
    }
}
