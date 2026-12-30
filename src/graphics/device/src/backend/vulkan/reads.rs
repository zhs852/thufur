use super::{INVALID, RENDERER, Vulkan, regions::Started};
use crate::backend::*;
use ash::vk;
use std::ffi::c_void;
use thufur_svga::transfer::Plan;

pub(super) struct Read {
    planes: Vec<Started>,
    pub value: u64,
}

#[derive(Default)]
pub struct Display {
    pub read: Option<Read>,
    pub pixels: Vec<u8>,
}

pub(super) struct Wakeup(pub Wake, pub *mut c_void);

// SAFETY: The device's data takes wakes from any thread.
unsafe impl Send for Wakeup {}

impl Wakeup {
    pub fn call(self) {
        (self.0)(self.1);
    }
}

impl Vulkan {
    pub(super) fn wake_at(&self, value: u64, wake: Wake, data: *mut c_void) {
        let wakeup = Wakeup(wake, data);
        let commands = self.commands.borrow();
        if commands.ran(value) {
            drop(commands);
            wakeup.call();
        } else {
            commands.after(value, move |_| wakeup.call());
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_read(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plans: &[Plan],
        count: u32,
        data: &mut [u8],
    ) -> Result<Read, i32> {
        let samples = self.images.borrow().get(&slot).map(|image| image.samples);
        if samples.is_some_and(|samples| samples != vk::SampleCountFlags::TYPE_1) {
            let result = Residency::read(self, slot, face, level, plans, count, data);
            let value = self.commands.borrow().submitted();
            let planes = Vec::new();
            return if result == 0 {
                Ok(Read { planes, value })
            } else {
                Err(result)
            };
        }
        let copies = plans
            .iter()
            .map(|plan| self.region_copies(slot, face, level, plan, count))
            .collect::<Option<Vec<_>>>()
            .ok_or(INVALID)?;
        let mut read = Read {
            planes: Vec::new(),
            value: 0,
        };
        let started = copies.into_iter().try_for_each(|copy| {
            read.planes.push(copy.start(self)?);
            Ok(())
        });
        let bytes: usize = read.planes.iter().map(Started::bytes).sum();
        let started = started.and_then(|()| match bytes == data.len() {
            true if self.submit() => Ok(()),
            true => Err(RENDERER),
            false => Err(INVALID),
        });
        read.value = self.commands.borrow().submitted();
        match started {
            Ok(()) => Ok(read),
            Err(failure) => {
                self.discard_read(read);
                Err(failure)
            }
        }
    }

    pub(super) fn finish_read(&self, read: &mut Option<Read>, data: &mut [u8]) -> Status {
        let Some(done) = read.take() else {
            return Status::Failed(INVALID);
        };
        let progress = self.progress(done.value);
        if progress > 0 {
            *read = Some(done);
            return Status::Pending;
        }
        if progress < 0 {
            self.discard_read(done);
            return Status::Failed(progress);
        }
        let (mut rest, mut result) = (data, 0);
        for plane in done.planes {
            let (part, after) = rest.split_at_mut(plane.bytes().min(rest.len()));
            result = plane.finish(self, part).min(result);
            rest = after;
        }
        Status::of(result)
    }

    pub(super) fn discard_read(&self, read: Read) {
        for plane in read.planes {
            plane.discard(self);
        }
    }
}
