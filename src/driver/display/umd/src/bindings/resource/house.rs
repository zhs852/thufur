//! Small constant buffers the CPU never maps share segment pages.
//!
//! An allocation takes at least one segment page, and a game can keep tens of
//! thousands of constant buffers of a few dozen bytes: Rise of the Tomb Raider
//! fills a 4 GiB segment that way. A default or immutable constant buffer of
//! at most `LARGEST` bytes instead takes slots of a shared page. Binding names
//! the page with an offset, as a ring slice does, and every write reaches the
//! page through a copy in command order, so a freed slot is taken again at
//! once: the copy that fills it runs after every draw that read it before.
use super::super::raw::*;
use super::{Resource, allocate, allocation, device, metadata, release};
use crate::protocol::registers::PAGE_BYTES;
use core::ptr;

const SLOT_BYTES: u32 = 256;
const SLOTS: u32 = PAGE_BYTES as u32 / SLOT_BYTES;
/// At most 16 slots, so a run lies within one word of a page's map.
const LARGEST: u64 = 4096;
const OTHER_BINDS: u64 = 1 << 20
    | 1 << 21
    | 1 << 23
    | 1 << 24
    | 1 << 25
    | 1 << 26
    | metadata::BIND_UAV
    | metadata::DYNAMIC
    | metadata::RAW_VIEWS
    | metadata::STRUCTURED
    | metadata::INDIRECT_ARGUMENTS;

struct Page {
    allocation: u32,
    id: u32,
    mob: u32,
    used: [u64; (SLOTS / 64) as usize],
}

impl Page {
    /// The first run of `count` free slots.
    fn find(&self, count: u32) -> Option<u32> {
        self.used.iter().enumerate().find_map(|(word, used)| {
            let mut starts = !used;
            // Shifting in used bits keeps a run from leaving its word.
            for _ in 1..count {
                starts &= starts >> 1;
            }
            (starts != 0).then(|| word as u32 * 64 + starts.trailing_zeros())
        })
    }

    fn mark(&mut self, first: u32, count: u32, used: bool) {
        let bits = (u64::MAX >> (64 - count)) << (first % 64);
        let word = &mut self.used[(first / 64) as usize];
        if used {
            *word |= bits;
        } else {
            *word &= !bits;
        }
    }
}

#[derive(Default)]
pub(in crate::bindings) struct House {
    pages: Vec<Page>,
}

impl House {
    fn take(&mut self, count: u32) -> Option<(&Page, u32)> {
        let (index, first) = self
            .pages
            .iter()
            .enumerate()
            .find_map(|(index, page)| Some((index, page.find(count)?)))?;
        let page = &mut self.pages[index];
        page.mark(first, count, true);
        Some((page, first * SLOT_BYTES))
    }

    pub(in crate::bindings) fn free(&mut self, resource: &Resource) {
        let Some(offset) = resource.slot else {
            return;
        };
        if let Some(page) = self
            .pages
            .iter_mut()
            .find(|page| page.allocation == resource.allocation)
        {
            page.mark(
                offset / SLOT_BYTES,
                slots(resource.metadata.description.bytes),
                false,
            );
        }
    }

    pub(in crate::bindings) fn allocations(&self) -> impl Iterator<Item = u32> + '_ {
        self.pages.iter().map(|page| page.allocation)
    }
}

fn slots(bytes: u64) -> u32 {
    bytes.div_ceil(u64::from(SLOT_BYTES)) as u32
}

/// A constant buffer only shaders read, small enough to share a page.
pub(super) fn eligible(args: &D3D11DDIARG_CREATERESOURCE, requested: &metadata::Resource) -> bool {
    let surface = requested.surface;
    surface.format == 37
        && surface.flags & (1 << 22) != 0
        && surface.flags & OTHER_BINDS == 0
        && matches!(args.Usage, 0 | THUFUR_UMD_IMMUTABLE)
        && args.MapFlags == 0
        && args.MiscFlags == 0
        && args.pPrimaryDesc.is_null()
        && (1..=LARGEST).contains(&requested.description.bytes)
}

/// Slots for a new buffer, or None to give it an allocation of its own.
///
/// # Safety
/// The runtime retains the device and the resource handle.
pub(super) unsafe fn take(
    device: D3D10DDI_HDEVICE,
    runtime: HANDLE,
    requested: metadata::Resource,
) -> Result<Option<Resource>, HRESULT> {
    let count = slots(requested.description.bytes);
    // SAFETY: A page is internal storage no runtime resource owns; the device
    // frees it at cleanup, after context destruction retires its users.
    unsafe {
        loop {
            let slot = device::execute(device, |_, execution| {
                Ok(execution
                    .house
                    .take(count)
                    .map(|(page, offset)| (page.allocation, page.id, page.mob, offset)))
            })?;
            if let Some((allocation, id, mob, offset)) = slot {
                return Ok(Some(Resource::new(
                    runtime,
                    allocation,
                    metadata::Resource {
                        id,
                        mob,
                        ..requested
                    },
                    Some(offset),
                )));
            }
            let page = metadata::Resource {
                description: allocation::Description {
                    bytes: PAGE_BYTES,
                    ..Default::default()
                },
                surface: metadata::Surface {
                    flags: 1 << 12 | 1 << 22,
                    format: 37,
                    levels: 1,
                    dimensions: [PAGE_BYTES as u32, 1, 1],
                    layers: 0,
                    pitch: 0,
                    samples: 1,
                    buffer_stride: 0,
                    sample_pattern: 0,
                },
                mob: metadata::UNASSIGNED,
                id: metadata::UNASSIGNED,
            };
            let page = match allocate(device, ptr::null_mut(), page, None, false) {
                Ok(page) => page,
                Err(THUFUR_OUTOFMEMORY) => return Ok(None),
                Err(error) => return Err(error),
            };
            let kept = device::execute(device, |_, execution| {
                execution
                    .house
                    .pages
                    .try_reserve(1)
                    .map_err(|_| THUFUR_OUTOFMEMORY)?;
                execution.house.pages.push(Page {
                    allocation: page.allocation,
                    id: page.metadata.id,
                    mob: page.metadata.mob,
                    used: [0; (SLOTS / 64) as usize],
                });
                Ok(())
            });
            if let Err(error) = kept {
                release(device, ptr::null_mut(), page.allocation);
                return Err(error);
            }
        }
    }
}
