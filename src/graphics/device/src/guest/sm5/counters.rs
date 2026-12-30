//! Append/consume UAV counters live on the GPU and sync to the UAV table only
//! on guest readback.
use super::{Sm5, UAV_ENTRY};
use crate::{
    backend::{Handle, ShaderModel5},
    base::Io,
    guest::wire::{DxUav, Wire},
};

/// The UAV flags of a buffer with an append or a structure counter.
const COUNTED: [u32; 2] = [2, 4];

fn entry(uavs: &mut [u8], id: u32) -> Option<&mut [u8]> {
    let at = (id as usize).checked_mul(UAV_ENTRY)?;
    uavs.get_mut(at..at.checked_add(UAV_ENTRY)?)
}

impl Sm5 {
    fn counter(&mut self, cid: u32, id: u32, reset: Option<u32>) -> Io<Handle> {
        let api: &dyn ShaderModel5 = &*self.backend;
        let context = self.contexts.get_mut(&cid).ok_or(-libc::EINVAL)?;
        let bytes = entry(&mut context.uavs, id).ok_or(-libc::EINVAL)?;
        let mut uav = DxUav::read(bytes);
        let view = uav.view;
        if view.format != 0
            || !view.is_buffer()
            || !COUNTED.contains(&view.range[2])
            || view.elements() == 0
        {
            return Err(-libc::EINVAL);
        }
        let count = reset.unwrap_or(uav.structure_count);
        let handle = match context.counters.get(&id) {
            Some(counter) => {
                if let Some(value) = reset {
                    api.reset_counter(counter, value)?;
                }
                counter.handle()
            }
            None => {
                let counter = api.counter(count)?;
                let handle = counter.handle();
                context.counters.insert(id, counter);
                handle
            }
        };
        if reset.is_some() {
            uav.structure_count = count;
            bytes.copy_from_slice(uav.bytes());
        }
        Ok(handle)
    }

    pub fn bound_counter(&mut self, cid: u32, id: u32) -> Io<Handle> {
        self.counter(cid, id, None)
    }

    pub fn reset_counter(&mut self, cid: u32, id: u32, value: u32) -> Io {
        self.counter(cid, id, Some(value)).map(drop)
    }

    pub fn copy_counter(&mut self, cid: u32, id: u32, buffer: Handle, offset: u32) -> Io {
        self.counter(cid, id, None)?;
        let counter = &self.contexts[&cid].counters[&id];
        self.api().copy_counter(counter, buffer, offset)
    }

    pub fn read_counters(&mut self, cid: u32) -> Io {
        let api: &dyn ShaderModel5 = &*self.backend;
        let Some(context) = self.contexts.get_mut(&cid) else {
            return Ok(());
        };
        for (&id, counter) in &context.counters {
            let bytes = entry(&mut context.uavs, id).ok_or(-libc::EINVAL)?;
            let mut uav = DxUav::read(bytes);
            uav.structure_count = api.read_counter(counter)?;
            bytes.copy_from_slice(uav.bytes());
        }
        Ok(())
    }

    pub fn remove_counter(&mut self, cid: u32, id: u32) {
        if let Some(context) = self.contexts.get_mut(&cid) {
            context.counters.remove(&id);
        }
    }
}
