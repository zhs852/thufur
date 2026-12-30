use super::super::raw::*;
use super::{Execution, Kernel};
use crate::protocol::{
    pipeline::{Class, Kind, Needed, class},
    registers::*,
};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    shaders: [u32; super::super::stage::COUNT],
    targets: [[u32; 4]; 9],
    states: [u32; 3],
    topology: u32,
    viewport: [bool; 2],
    stream: Option<u32>,
    capture: bool,
    statistics: bool,
    kind: Kind,
}

impl Key {
    /// Whether the key names an object by an ID its table can give out again.
    fn names(&self, kind: usize, id: u32) -> bool {
        match kind {
            4..=6 => self.states[kind - 4] == id,
            8 => self.stream == Some(id),
            _ => false,
        }
    }
}

pub(super) struct Pipelines {
    states: [u32; 3],
    topology: u32,
    viewport: [bool; 2],
    slots: HashMap<Key, u32>,
    /// When each slot last drew, or zero once its key is gone.
    used: Vec<u64>,
    clock: u64,
    batch: u64,
    /// The pending batch holds a command that ends the device's scan.
    stopped: bool,
    selected: Option<u32>,
}

impl Default for Pipelines {
    fn default() -> Self {
        Self {
            states: [u32::MAX; 3],
            topology: 0,
            viewport: [false, true],
            slots: HashMap::new(),
            used: Vec::new(),
            clock: 0,
            batch: 0,
            stopped: false,
            selected: None,
        }
    }
}

impl Pipelines {
    pub(super) fn observe(&mut self, opcode: u32, words: &[u32]) {
        self.stopped |= class(opcode) == Class::Stop;
        match opcode {
            1162..=1164 if !words.is_empty() => {
                self.states[(opcode - 1162) as usize] = words[0];
            }
            1160 if words.len() == 1 => self.topology = words[0],
            1174 if words.first() == Some(&0) => {
                self.viewport = if words.len() >= 7 {
                    [
                        words[5] != 0 || words[6] != 1.0f32.to_bits(),
                        f32::from_bits(words[3]) == 0.0 || f32::from_bits(words[4]) == 0.0,
                    ]
                } else {
                    [false, true]
                };
            }
            _ => {}
        }
    }

    pub(super) fn flushed(&mut self) {
        (self.batch, self.stopped) = (self.clock, false);
    }

    /// Keep unrelated slots: games release shaders and states during play, and
    /// re-preparing pipelines stalls the GPU.
    pub(super) fn release(&mut self, kind: usize, id: u32) {
        self.forget(|key| key.names(kind, id));
    }

    /// The kernel reuses freed allocation handles, so a new shader would
    /// otherwise draw with the pipeline prepared for this one.
    pub(super) fn release_shader(&mut self, allocation: u32) {
        self.forget(|key| key.shaders.contains(&allocation));
    }

    fn forget(&mut self, named: impl Fn(&Key) -> bool) {
        let (used, selected) = (&mut self.used, &mut self.selected);
        self.slots.retain(|key, slot| {
            let named = named(key);
            if named {
                used[*slot as usize] = 0;
                if *selected == Some(*slot) {
                    *selected = None;
                }
            }
            !named
        });
    }
}

impl Execution {
    /// Waits in this thread for PIPELINE_SCAN builds to finish so a batch
    /// blocked at the head of the render node does not stall every packet
    /// behind it until Windows resets the engine.
    ///
    /// # Safety
    /// The runtime retains this context's objects through the call.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn send_scan(
        &mut self,
        kernel: Kernel,
        scan: &[u32],
        building: impl Fn() -> Result<u64, HRESULT>,
    ) -> Result<(), HRESULT> {
        // The device follows a scan only at the start of a batch, and each
        // state with its mark stands alone, so a long one splits between
        // marks into packets of at most a page.
        const WORDS: usize = (PAGE_BYTES / 4) as usize - 2;
        // SAFETY: Ending a batch only submits work already recorded.
        unsafe {
            self.flush(kernel)?;
            let (mut start, mut state, mut at) = (0, 0, 0);
            while let &[opcode, bytes, ..] = &scan[at..] {
                at += 2 + bytes as usize / 4;
                if opcode != PIPELINE_NEEDED {
                    continue;
                }
                if at - start > WORDS {
                    self.append(kernel, PIPELINE_SCAN, &scan[start..state], &[])?;
                    self.flush(kernel)?;
                    start = state;
                }
                state = at;
            }
            if start < scan.len() {
                self.append(kernel, PIPELINE_SCAN, &scan[start..], &[])?;
                self.flush(kernel)?;
            }
            // The device has followed every scan once they retired.
            self.finish(kernel)?;
        }
        let began = std::time::Instant::now();
        // Cap the wait so a stuck build falls back to blocking at the batch head.
        while building()? != 0 && began.elapsed() < std::time::Duration::from_secs(120) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    }

    /// Asks the device for the pipeline the bound state describes before
    /// this batch runs; a D3D12 queue's draws then find it cached.
    ///
    /// # Safety
    /// The runtime retains this context's objects through the call.
    pub(in crate::bindings) unsafe fn need_pipeline(
        &mut self,
        kernel: Kernel,
        slot: u32,
        kind: Kind,
    ) -> Result<(), HRESULT> {
        // SAFETY: Ending the batch only submits work already recorded.
        unsafe {
            if self.pipelines.stopped {
                self.flush(kernel)?;
            }
            self.append(kernel, PIPELINE_NEEDED, &Needed { slot, kind }.words(), &[])
        }
    }

    /// # Safety
    /// The runtime retains every bound object and allocation through this DDI.
    pub(in crate::bindings) unsafe fn prepare_pipeline(
        &mut self,
        kernel: Kernel,
        kind: Kind,
    ) -> Result<(), HRESULT> {
        // SAFETY: Only immutable view metadata enters the memoization key.
        unsafe {
            let mut targets = [[0; 4]; 9];
            for (out, view) in targets[..8].iter_mut().zip(self.targets) {
                if let Some(view) = view.as_ref() {
                    *out = view.pipeline_description();
                }
            }
            if let Some(depth) = self.depth.as_ref() {
                targets[8] = depth.pipeline_description();
            }
            let mut key = Key {
                shaders: self.shaders,
                targets,
                states: self.pipelines.states,
                topology: self.pipelines.topology,
                viewport: self.pipelines.viewport,
                stream: self.stream_output,
                capture: self.stream_targets.iter().any(|p| !p.is_null()),
                statistics: self.pipeline_statistics != 0,
                kind,
            };
            if matches!(kind, Kind::Dispatch | Kind::DispatchIndirect) {
                key.shaders[..5].fill(0);
                key.targets = [[0; 4]; 9];
                key.states = [0; 3];
                key.topology = 0;
                key.viewport = [false; 2];
                key.stream = None;
                key.capture = false;
                key.statistics = false;
            } else {
                key.shaders[5] = 0;
            }
            self.pipelines.clock = self.pipelines.clock.saturating_add(1);
            let clock = self.pipelines.clock;
            let slot = if let Some(&slot) = self.pipelines.slots.get(&key) {
                slot
            } else {
                let slot = if self.pipelines.used.len() < PIPELINE_SLOTS as usize {
                    self.pipelines
                        .used
                        .try_reserve(1)
                        .map_err(|_| THUFUR_OUTOFMEMORY)?;
                    self.pipelines.used.len()
                } else {
                    (0..self.pipelines.used.len())
                        .min_by_key(|&slot| self.pipelines.used[slot])
                        .unwrap()
                } as u32;
                self.pipelines
                    .slots
                    .try_reserve(1)
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                // The device prepares a batch's slots before it runs, so a
                // slot this batch already drew with waits for the next.
                if self.pipelines.used.get(slot as usize) > Some(&self.pipelines.batch) {
                    self.flush(kernel)?;
                }
                self.need_pipeline(kernel, slot, kind)?;
                self.pipelines.slots.retain(|_, held| *held != slot);
                self.pipelines.slots.insert(key, slot);
                if slot as usize == self.pipelines.used.len() {
                    self.pipelines.used.push(clock);
                }
                self.pipelines.selected = None;
                slot
            };
            self.pipelines.used[slot as usize] = clock;
            if self.pipelines.selected != Some(slot) {
                self.append(kernel, SET_PIPELINE, &[slot], &[])?;
                self.pipelines.selected = Some(slot);
            }
            Ok(())
        }
    }
}
