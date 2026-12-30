use crate::bindings::{device, execution::Kernel, raw::*, resource};
use core::{mem::size_of, ptr};

const PIPELINE_BYTES: usize = size_of::<THUFUR_UMD_PIPELINE_STATISTICS>();

#[derive(Clone, Copy)]
pub(super) struct Native {
    pub(super) id: u32,
    pub(super) allocation: u32,
    pub(super) kind: u32,
    pub(super) flags: u32,
}

impl Native {
    /// # Safety
    /// Runtime callbacks and native objects belong to this retained device.
    pub(super) unsafe fn create(
        device: D3D10DDI_HDEVICE,
        kind: u32,
        flags: u32,
    ) -> Result<Self, HRESULT> {
        // SAFETY: Only a successfully queued descriptor publishes its ID. On
        // failure the new result allocation remains privately owned for cleanup.
        unsafe {
            let bytes = match kind {
                3 => (PIPELINE_BYTES + 4).next_multiple_of(16) as u32,
                2 | 5 | 8..=11 => 32,
                _ => 16,
            };
            let (allocation, mob) = resource::internal_buffer(device, bytes)?;
            let mut locked = false;
            let result = device::execute(device, |kernel, execution| {
                let data = kernel.lock(allocation)?;
                locked = true;
                ptr::write_bytes(data, 0, bytes as usize);
                kernel.unlock(allocation)?;
                locked = false;
                let id = execution.object_id(device, kernel, 9)?;
                execution.append_many(
                    kernel,
                    &[
                        (1165, &[id, kind, flags]),
                        (1167, &[id, mob]),
                        (1168, &[id, 0]),
                    ],
                    &[allocation],
                )?;
                execution.publish_object(9, id);
                Ok(Self {
                    id,
                    allocation,
                    kind,
                    flags,
                })
            });
            if result.is_err() {
                device::execute(device, |kernel, _| {
                    kernel.free_allocation(allocation, locked)
                })?;
            }
            result
        }
    }

    pub(super) fn bytes(self) -> usize {
        match self.kind {
            3 => PIPELINE_BYTES,
            2 | 5 | 8..=11 => 16,
            1 | 7 => 8,
            _ => 4,
        }
    }

    /// # Safety
    /// The owning execution fence has completed every GPU use of this result.
    pub(super) unsafe fn read(self, kernel: Kernel) -> Result<[u8; PIPELINE_BYTES], HRESULT> {
        // SAFETY: Lock2 supplies a full allocation mapping; copy before unlock.
        // The packed native count follows a four-byte publication state.
        unsafe {
            let data = kernel.lock(self.allocation)?;
            let state = ptr::read_unaligned(data.cast::<u32>());
            let mut value = [0; PIPELINE_BYTES];
            let bytes = if self.kind == 2 { 12 } else { self.bytes() };
            ptr::copy_nonoverlapping(data.add(4), value.as_mut_ptr(), bytes);
            kernel.unlock(self.allocation)?;
            match state {
                1 => Ok(value),
                0 => Err(THUFUR_STILL_DRAWING),
                _ => Err(THUFUR_DEVICE_REMOVED),
            }
        }
    }

    /// # Safety
    /// The runtime destroys this published query exactly once.
    pub(super) unsafe fn destroy(self, device: D3D10DDI_HDEVICE) -> Result<(), HRESULT> {
        // SAFETY: Execution owns the result allocation after the destroy packet
        // queues, so an earlier asynchronous End cannot write freed storage.
        unsafe {
            device::execute(device, |kernel, execution| {
                execution.append_owned(
                    kernel,
                    1166,
                    &[self.id],
                    &[self.allocation],
                    super::super::execution::Owned::Allocation(self.allocation),
                    &[],
                )?;
                execution.release_object(9, self.id);
                Ok(())
            })
        }
    }
}
