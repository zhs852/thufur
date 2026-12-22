//! Transfers of a level's rectangles: the device's plan names each by its
//! bytes in the level as packed rows and slices, and its pixels lie packed
//! one rectangle after another.
use super::{
    ALLOCATION, INVALID, RENDERER, Vulkan,
    commands::Staging,
    depth_state,
    images::{Image, block, level_bytes},
};
use crate::backend::*;
use ash::vk;
use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
};
use thufur_svga::transfer::Plan;

const WORKSPACE_BYTES: usize = 8 << 20;

/// The host bytes the device stages image transfers through, made on first
/// use and lent to one user at a time.
#[derive(Default)]
pub struct Workspace {
    bytes: RefCell<Vec<u8>>,
    lent: Cell<bool>,
}

impl ImageWorkspace for Vulkan {
    fn bytes(&self) -> usize {
        WORKSPACE_BYTES
    }

    fn lend(&self) -> Option<NonNull<u8>> {
        let workspace = &self.workspace;
        if workspace.lent.get() {
            return None;
        }
        let mut bytes = workspace.bytes.borrow_mut();
        // Sized once, so the lent pointer stays valid.
        if bytes.is_empty() {
            bytes.resize(WORKSPACE_BYTES, 0);
        }
        workspace.lent.set(true);
        NonNull::new(bytes.as_mut_ptr())
    }

    fn release(&self) {
        self.workspace.lent.set(false);
    }
}

/// Packed rows may include the last compressed block's padding. Vulkan
/// takes only the texels inside the mip, and whole blocks elsewhere.
pub(super) fn span(origin: u32, count: u32, limit: u32, side: u32) -> Option<u32> {
    let end = origin.checked_add(count)?;
    (origin < limit
        && count != 0
        && origin.is_multiple_of(side)
        && (end == limit || (end.is_multiple_of(side) && end <= limit.next_multiple_of(side))))
    .then(|| count.min(limit - origin))
}

pub(super) struct Copies {
    image: vk::Image,
    /// Whole NV12 levels put UV immediately after Y in the same buffer.
    chroma: Option<vk::Image>,
    regions: Vec<vk::BufferImageCopy>,
    packed: usize,
    depth: Option<depth_state::Layout>,
}

impl Copies {
    fn new(
        image: &Image,
        mut regions: Vec<vk::BufferImageCopy>,
        mut packed: usize,
        words: bool,
    ) -> Option<Self> {
        if image.samples != vk::SampleCountFlags::TYPE_1 || packed == 0 {
            return None;
        }
        let depth = if image.aspect == vk::ImageAspectFlags::COLOR {
            None
        } else {
            if words && image.layers != 1 {
                return None;
            }
            if words && thufur_svga::pixels::depth::planes::unit(image.svga) == 2 {
                packed = packed.checked_mul(2)?;
            }
            Some(depth_state::Layout::new(
                image,
                &mut regions,
                packed,
                words,
            )?)
        };
        Some(Self {
            image: image.image,
            chroma: None,
            regions,
            packed,
            depth,
        })
    }

    pub(super) fn level(image: &Image, face: u32, level: u32, words: bool) -> Option<Self> {
        let layers = image.layers_of(face, level)?;
        let extent = image.level_extent(level);
        let bytes = level_bytes(image.svga, extent)?;
        let region = vk::BufferImageCopy::default()
            .image_subresource(layers)
            .image_extent(extent);
        let mut copies = Self::new(image, vec![region], bytes, words)?;
        if let Some(uv) = image.chroma.as_deref() {
            copies.chroma = Some(uv.image);
            copies
                .regions
                .push(region.buffer_offset(bytes as u64).image_extent(uv.extent));
            copies.packed = bytes.checked_add(level_bytes(uv.svga, uv.extent)?)?;
        }
        Some(copies)
    }

    /// Puts the rows `texels` apart in the buffer.
    pub(super) fn spaced(mut self, texels: u32) -> Self {
        for region in &mut self.regions {
            region.buffer_row_length = texels;
        }
        self
    }

    pub(super) fn copy(&self, vk: &Vulkan, buffer: vk::Buffer, upload: bool) {
        if let Some(uv) = self.chroma {
            vk.copy_buffer_image(buffer, self.image, &self.regions[..1], upload);
            vk.copy_buffer_image(buffer, uv, &self.regions[1..], upload);
        } else {
            vk.copy_buffer_image(buffer, self.image, &self.regions, upload);
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.depth.as_ref().map_or(self.packed, |depth| depth.bytes)
    }

    pub(super) fn write(&self, vk: &Vulkan, data: &[u8]) -> i32 {
        if self.packed != data.len() {
            return INVALID;
        }
        self.upload(vk, |buffer| {
            if let Some(depth) = &self.depth {
                depth.upload(&self.regions, data, buffer)
            } else {
                buffer.copy_from_slice(data);
                true
            }
        })
    }

    fn upload(&self, vk: &Vulkan, fill: impl FnOnce(&mut [u8]) -> bool) -> i32 {
        let Some(mut staging) = vk.staging(self.bytes()) else {
            return ALLOCATION;
        };
        if !fill(staging.bytes_mut()) {
            staging.free(vk.device());
            return INVALID;
        }
        self.copy(vk, staging.buffer, true);
        vk.commands.borrow_mut().retire(staging);
        0
    }

    /// Reads into `data`, after the work before.
    pub(super) fn read(self, vk: &Vulkan, data: &mut [u8]) -> i32 {
        if self.packed != data.len() {
            return INVALID;
        }
        match self.start(vk) {
            Ok(read) if vk.flush() => read.finish(vk, data),
            Ok(read) => {
                read.discard(vk);
                RENDERER
            }
            Err(failure) => failure,
        }
    }

    /// Records the copies, whose pixels land in staging.
    pub(super) fn start(self, vk: &Vulkan) -> Result<Started, i32> {
        let staging = vk.staging(self.bytes()).ok_or(ALLOCATION)?;
        self.copy(vk, staging.buffer, false);
        Ok(Started {
            copies: self,
            staging,
        })
    }
}

/// Copies out of an image whose commands are recorded.
pub(super) struct Started {
    copies: Copies,
    staging: Staging,
}

impl Started {
    pub(super) fn bytes(&self) -> usize {
        self.copies.packed
    }

    /// Packs what the copies read into `data`, once they ran.
    pub(super) fn finish(self, vk: &Vulkan, data: &mut [u8]) -> i32 {
        let read = data.len() == self.copies.packed;
        if let Some(depth) = self.copies.depth.as_ref().filter(|_| read) {
            depth.read(&self.copies.regions, self.staging.bytes(), data);
        } else if read {
            data.copy_from_slice(self.staging.bytes());
        }
        self.staging.free(vk.device());
        if read { 0 } else { INVALID }
    }

    /// Drops the pixels of copies that may still run.
    pub(super) fn discard(self, vk: &Vulkan) {
        vk.commands.borrow_mut().retire(self.staging);
    }
}

impl Vulkan {
    /// Copies between a transfer buffer and single-sample image subresources.
    pub(super) fn copy_buffer_image(
        &self,
        buffer: vk::Buffer,
        image: vk::Image,
        copies: &[vk::BufferImageCopy],
        upload: bool,
    ) {
        self.record(|device, commands| {
            // SAFETY: The caller keeps both resources alive through the copies,
            // each of which names one aspect and lies in both resources.
            unsafe {
                if upload {
                    device.cmd_copy_buffer_to_image(
                        commands,
                        buffer,
                        image,
                        vk::ImageLayout::GENERAL,
                        copies,
                    );
                } else {
                    device.cmd_copy_image_to_buffer(
                        commands,
                        image,
                        vk::ImageLayout::GENERAL,
                        buffer,
                        copies,
                    );
                }
            }
        });
    }

    /// The copies of a plan's rectangles of a face's level, with the bytes
    /// they take packed.
    pub(super) fn region_copies(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &Plan,
        count: u32,
    ) -> Option<Copies> {
        let images = self.images.borrow();
        let image = images.get(&slot)?;
        let rects = plan.rects.get(..count as usize)?;
        // The device emits one plan per plane with offsets relative to Y.
        let (image, base) = if let Some(uv) = image.chroma.as_deref() {
            if plan.surface_stride != image.extent.width {
                return None;
            }
            let y = u64::from(image.extent.width) * u64::from(image.extent.height);
            if rects.first()?.surface_offset >= y {
                (uv, y)
            } else {
                (image, 0)
            }
        } else {
            (image, 0)
        };
        let layers = image.layers_of(face, level)?;
        let (side, unit) = block(image.svga)?;
        let extent = image.level_extent(level);
        let mut packed = 0u64;
        let copies = rects.iter().map(|rect| {
            let stride = u64::from(plan.surface_stride.max(1));
            let start = rect.surface_offset.checked_sub(base)?;
            // A plan of one slice may leave its slice size zero.
            let (z, within) = match plan.surface_slice {
                0 => (0, start),
                slice => (start / slice, start % slice),
            };
            let (row, byte) = (within / stride, within % stride);
            let (x, width) = (byte / u64::from(unit), rect.row_bytes / unit);
            let offset = vk::Offset3D {
                x: u32::try_from(x).ok()?.checked_mul(side)? as i32,
                y: u32::try_from(row).ok()?.checked_mul(side)? as i32,
                z: u32::try_from(z).ok()? as i32,
            };
            let columns = width.checked_mul(side)?;
            let rows = rect.rows.checked_mul(side)?;
            let size = vk::Extent3D {
                width: span(offset.x as u32, columns, extent.width, side)?,
                height: span(offset.y as u32, rows, extent.height, side)?,
                depth: rect.depth,
            };
            if byte % u64::from(unit) != 0
                || rect.row_bytes % unit != 0
                || size.depth == 0
                || (offset.z as u32).checked_add(size.depth)? > extent.depth
            {
                return None;
            }
            let copy = vk::BufferImageCopy::default()
                .buffer_offset(packed)
                .buffer_row_length(columns)
                .buffer_image_height(rows)
                .image_subresource(layers)
                .image_offset(offset)
                .image_extent(size);
            packed = packed.checked_add(
                (u64::from(rect.row_bytes) * u64::from(rect.rows))
                    .checked_mul(u64::from(rect.depth))?,
            )?;
            Some(copy)
        });
        let copies = copies.collect::<Option<Vec<_>>>()?;
        Copies::new(image, copies, usize::try_from(packed).ok()?, false)
    }

    /// Writes a plan's rectangles from the packed bytes `fill` writes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &Plan,
        count: u32,
        bytes: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> i32 {
        let Some(copies) = self.region_copies(slot, face, level, plan, count) else {
            return INVALID;
        };
        if copies.packed != bytes {
            return INVALID;
        }
        if copies.depth.is_none() {
            return copies.upload(self, fill);
        }
        // The callback produces interleaved guest texels.
        let mut data = Vec::new();
        if data.try_reserve_exact(bytes).is_err() {
            return ALLOCATION;
        }
        data.resize(bytes, 0);
        if !fill(&mut data) {
            return INVALID;
        }
        copies.write(self, &data)
    }
}

impl ImageIo for Vulkan {
    fn transfer_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &Plan,
        count: u32,
        data: &mut [u8],
        upload: bool,
    ) -> bool {
        self.packed_regions(slot, face, level, plan, count, data, upload) == 0
    }
}

impl Vulkan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn packed_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &Plan,
        count: u32,
        data: &mut [u8],
        upload: bool,
    ) -> i32 {
        let samples = self.images.borrow().get(&slot).map(|image| image.samples);
        if samples.is_some_and(|samples| samples != vk::SampleCountFlags::TYPE_1) {
            return self.sample_regions(slot, face, level, plan, count, data, upload);
        }
        let Some(copies) = self.region_copies(slot, face, level, plan, count) else {
            return INVALID;
        };
        if upload {
            copies.write(self, data)
        } else {
            copies.read(self, data)
        }
    }

    /// Regions of a multisample image, which hold whole rows of its
    /// samples.
    #[allow(clippy::too_many_arguments)]
    fn sample_regions(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &Plan,
        count: u32,
        data: &mut [u8],
        upload: bool,
    ) -> i32 {
        let Some(rects) = plan.rects.get(..count as usize) else {
            return INVALID;
        };
        let stride = u64::from(plan.surface_stride);
        let mut offset = 0;
        for rect in rects {
            let span = rect.row_bytes as usize * rect.rows as usize;
            let Some(part) = data.get_mut(offset..offset + span) else {
                return INVALID;
            };
            if level != 0
                || stride == 0
                || rect.row_bytes != plan.surface_stride
                || rect.surface_offset % stride != 0
                || rect.depth != 1
            {
                return INVALID;
            }
            let result = Multisample::transfer(
                self,
                slot,
                face,
                (rect.surface_offset / stride) as u32,
                rect.rows,
                part,
                upload,
            );
            if result != 0 {
                return result;
            }
            offset += span;
        }
        if offset == data.len() { 0 } else { INVALID }
    }
}
