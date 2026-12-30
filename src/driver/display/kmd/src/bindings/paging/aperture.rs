use super::*;
use crate::aperture::{self, Change};
use core::{mem::size_of, ptr::NonNull, sync::atomic::AtomicU64};

pub(in crate::bindings) struct Table {
    entries: NonNull<AtomicU64>,
    pages: usize,
}

impl Table {
    pub fn new(sources: u32) -> Result<Self, NTSTATUS> {
        let pages = (aperture::bytes(sources) / 4096) as usize;
        // SAFETY: ExAllocatePool2 zero-initializes nonpaged, naturally aligned
        // storage. The table consists solely of AtomicU64s, valid when zero;
        // initializing it in place avoids a kernel-stack temporary.
        let p = unsafe {
            ExAllocatePool2(
                super::super::THUFUR_NONPAGED,
                (pages * size_of::<AtomicU64>()) as u64,
                super::super::TAG,
            )
            .cast::<AtomicU64>()
        };
        NonNull::new(p)
            .map(|entries| Self { entries, pages })
            .ok_or(THUFUR_NO_MEMORY)
    }

    pub fn get(&self) -> aperture::Table<'_> {
        // SAFETY: This owner retains its initialized entries until device RELEASE.
        let entries = unsafe { core::slice::from_raw_parts(self.entries.as_ptr(), self.pages) };
        aperture::Table::new(entries)
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        // SAFETY: Owner releases the adapter before this table, and
        // no CPU preparation or retirement callback can retain a reference.
        unsafe { ExFreePoolWithTag(self.entries.as_ptr().cast(), super::super::TAG) };
    }
}

/// # Safety
/// VidMm retains the selected operation, MDL and its trailing PFN array.
pub(super) unsafe fn build(
    args: &mut DXGKARG_BUILDPAGINGBUFFER,
    table: aperture::Table<'_>,
) -> Result<(usize, u32), NTSTATUS> {
    // SAFETY: Only the initialized union arm is read. MDL offsets/counts are
    // checked before constructing the OS-owned PFN slice or writing output.
    unsafe {
        let (first, count, pages, repeat) = match args.Operation {
            _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_MAP_APERTURE_SEGMENT => {
                let p = args.__bindgen_anon_1.MapApertureSegment;
                if p.SegmentId != aperture::SEGMENT
                    || p.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0
                    || p.pMdl.is_null()
                    || !p.pMdl.is_aligned()
                {
                    return Err(THUFUR_INVALID);
                }
                let mdl = &*p.pMdl;
                let available =
                    (u64::from(mdl.ByteOffset) + u64::from(mdl.ByteCount)).div_ceil(4096);
                if mdl.ByteOffset >= 4096
                    || mdl.ByteCount == 0
                    || u64::from(p.MdlOffset)
                        .checked_add(p.NumberOfPages)
                        .is_none_or(|end| end > available)
                {
                    return Err(THUFUR_INVALID);
                }
                table
                    .range(p.OffsetInPages, p.NumberOfPages)
                    .map_err(error)?;
                super::super::record("PagingMapPages", p.NumberOfPages as u32);
                super::super::record("PagingMapDmaBytes", args.DmaSize);
                let pfns = core::slice::from_raw_parts(
                    p.pMdl.add(1).cast::<u64>().add(p.MdlOffset as usize),
                    p.NumberOfPages as usize,
                );
                (p.OffsetInPages, p.NumberOfPages, pfns, false)
            }
            _ => {
                let p = &args.__bindgen_anon_1.UnmapApertureSegment;
                if p.SegmentId != aperture::SEGMENT
                    || p.DummyPage.QuadPart < 0
                    || p.DummyPage.QuadPart as u64 & 4095 != 0
                {
                    return Err(THUFUR_INVALID);
                }
                table
                    .range(p.OffsetInPages, p.NumberOfPages)
                    .map_err(error)?;
                // Keep the borrowed dummy page in a local value below rather
                // than interpreting PHYSICAL_ADDRESS bytes as a page number.
                (p.OffsetInPages, p.NumberOfPages, &[][..], true)
            }
        };
        // Validate all PFNs before a multipass portion can change the DMA.
        if pages.iter().any(|&page| page > (u64::MAX - 4095) / 4096)
            || u64::from(args.MultipassOffset) >= count
        {
            return Err(THUFUR_INVALID);
        }
        let cursor = u64::from(args.MultipassOffset);
        let capacity = (args.DmaSize as usize / 32 * 32).saturating_sub(32) / 8;
        if capacity == 0 {
            return Err(THUFUR_DMA_SPACE);
        }
        let portion = if repeat {
            count - cursor
        } else {
            (count - cursor).min(capacity as u64)
        };
        let dummy = if repeat {
            args.__bindgen_anon_1
                .UnmapApertureSegment
                .DummyPage
                .QuadPart as u64
                / 4096
        } else {
            0
        };
        let selected = if repeat {
            core::slice::from_ref(&dummy)
        } else {
            &pages[cursor as usize..(cursor + portion) as usize]
        };
        let written = Change::encode(
            first + cursor,
            portion,
            selected.iter().copied(),
            repeat,
            buffer(args)?,
        )
        .map_err(error)?;
        Ok((
            written,
            if cursor + portion == count {
                0
            } else {
                (cursor + portion) as u32
            },
        ))
    }
}
