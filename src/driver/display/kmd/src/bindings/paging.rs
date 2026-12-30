//! PASSIVE paging-buffer construction. No GPU waits or early segment stores.
use super::{execution, objects, raw::*};
use crate::protocol::node::Node;
use crate::{
    mmu::{Error, LEAF_BITS, Pte},
    page_table::{Entries, Entry, Patch, Update},
    paging::Instruction,
    protocol::{paging::Paging, registers::*},
};
use core::sync::atomic::{AtomicBool, Ordering};
pub(super) mod aperture;
static FIRST_FAILURE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Source<'a> {
    entries: &'a [DXGK_PTE],
    repeat: bool,
    level: u32,
}

impl Entries for Source<'_> {
    fn entry(&self, index: u32) -> Result<Entry, Error> {
        let p = self
            .entries
            .get(if self.repeat { 0 } else { index as usize })
            .ok_or(Error::Invalid)?;
        // SAFETY: WDK PTE unions are plain integer/bitfield views of the same
        // OS-owned, immutable flags and physical-address storage.
        let (f, page) = unsafe {
            (
                p.__bindgen_anon_1.__bindgen_anon_1,
                p.__bindgen_anon_2.PageAddress,
            )
        };
        // A page that reads zero and drops writes is what an unmapped one does.
        if f.Valid() == 0 || f.Zero() != 0 {
            return Ok(Entry {
                page: Pte::Invalid,
                pages64k: false,
            });
        }
        // WDDM supplies the high 52 address bits, i.e. a 4 KiB page number.
        let address = page.checked_mul(4096).ok_or(Error::Invalid)?;
        if f.NoExecute() != 0
            || f.LargePage() != 0
            || f.PhysicalAdapterIndex() != 0
            || f.BlockAccessMode() != 0
            || f.Reserved() != 0
            || f.PageTablePageSize() > 1
        {
            return Err(Error::Invalid);
        }
        let writable = f.ReadOnly() == 0;
        let page = match f.Segment() {
            0 => Pte::System { address, writable },
            1 => Pte::Local { address, writable },
            2 => Pte::Aperture { address, writable },
            _ => return Err(Error::Invalid),
        };
        Ok(Entry {
            page,
            pages64k: self.level == 1 && f.PageTablePageSize() != 0,
        })
    }
}

fn error(e: Error) -> NTSTATUS {
    match e {
        Error::Buffer => THUFUR_DMA_SPACE,
        Error::Invalid => THUFUR_INVALID,
    }
}

/// # Safety
/// OS pointers describe the WDK update for the duration of this callback.
unsafe fn source(p: &DXGK_BUILDPAGINGBUFFER_UPDATEPAGETABLE) -> Result<Source<'_>, NTSTATUS> {
    // SAFETY: Flags select Repeat and the only page-size mode advertised; all
    // PTE elements are supplied by the OS, never copied from a guest DMA.
    unsafe {
        let flags = p.Flags;
        if flags.Reserved() != 0 || p.PageTableLevel > 1 || p.Reserved0 != 0 {
            return Err(THUFUR_INVALID);
        }
        let capacity = 1u32
            << if p.PageTableLevel == 0 && flags.Use64KBPages() != 0 {
                LEAF_BITS - 4
            } else {
                LEAF_BITS
            };
        if p.NumPageTableEntries == 0
            || p.StartIndex
                .checked_add(p.NumPageTableEntries)
                .is_none_or(|end| end > capacity)
            || p.pPageTableEntries.is_null()
            || !p.pPageTableEntries.is_aligned()
        {
            return Err(THUFUR_INVALID);
        }
        let count = if flags.Repeat() != 0 {
            1
        } else {
            p.NumPageTableEntries as usize
        };
        Ok(Source {
            entries: core::slice::from_raw_parts(p.pPageTableEntries, count),
            repeat: flags.Repeat() != 0,
            level: p.PageTableLevel,
        })
    }
}

/// # Safety
/// Output is the live DMA buffer described by this WDK call.
unsafe fn buffer(args: &mut DXGKARG_BUILDPAGINGBUFFER) -> Result<&mut [u8], NTSTATUS> {
    if args.pDmaBuffer.is_null() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: The OS provides this writable, nonoverlapping byte range.
    unsafe {
        Ok(core::slice::from_raw_parts_mut(
            args.pDmaBuffer.cast(),
            args.DmaSize as usize,
        ))
    }
}

/// # Safety
/// The OS owns the CPU table and source PTEs throughout this callback.
unsafe fn update_cpu(
    args: &DXGKARG_BUILDPAGINGBUFFER,
    p: &DXGK_BUILDPAGINGBUFFER_UPDATEPAGETABLE,
    segment: u64,
) -> Result<(), NTSTATUS> {
    if p.NumPageTableEntries == 0 {
        return Ok(());
    }
    // SAFETY: WDDM supplies the selected CPU mapping; validation completes
    // before any store. This bootstrap does not access the powered device.
    unsafe {
        let entries = source(p)?;
        if args.MultipassOffset != 0 {
            return Err(THUFUR_INVALID);
        }
        let target = p.PageTableAddress.__bindgen_anon_1.CpuVirtual.cast::<u64>();
        if target.is_null() || !target.is_aligned() {
            return Err(THUFUR_INVALID);
        }
        Patch::new(
            entries,
            Update {
                target: 0,
                first: p.FirstPteVirtualAddress,
                count: p.NumPageTableEntries,
                cursor: 0,
                level: p.PageTableLevel,
                pages64k: p.Flags.Use64KBPages() != 0,
            },
            segment,
        )
        .map_err(error)?;
        for i in 0..p.NumPageTableEntries {
            entries.entry(i).and_then(Entry::word).map_err(error)?;
        }
        for i in 0..p.NumPageTableEntries {
            target.add((p.StartIndex + i) as usize).write_volatile(
                entries
                    .entry(i)
                    .and_then(Entry::word)
                    .map_err(error)?
                    .to_le(),
            );
        }
        Ok(())
    }
}

pub(super) unsafe extern "C" fn build(
    adapter: HANDLE,
    args: *mut DXGKARG_BUILDPAGINGBUFFER,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl supplies the live adapter, selected WDK operation and its
    // bounded buffers. Only the operation's initialized union view is read.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &mut *args;
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            let (segment, cleanup) = execution.with(Node::Render, |s| {
                (execution.adapter().segment().1, s.host_state_lost())
            });
            if args.Operation == _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_UPDATE_PAGE_TABLE
            {
                let p = args.__bindgen_anon_1.UpdatePageTable;
                if p.UpdateMode == _DXGK_PAGETABLEUPDATEMODE_DXGK_PAGETABLEUPDATE_CPU_VIRTUAL {
                    // VidMm rebuilds its paging address space during resume,
                    // before the adapter is ready to accept GPU work.
                    return update_cpu(args, &p, segment);
                }
            }
            if cleanup {
                // Reset already discarded device contents. Validate the OS's
                // cleanup requests without rebuilding work against lost state.
                return match args.Operation {
                    _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_DISCARD_CONTENT => {
                        let p = args.__bindgen_anon_1.DiscardContent;
                        if args.MultipassOffset != 0
                            || p.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0
                        {
                            return Err(THUFUR_INVALID);
                        }
                        super::allocations::discard(
                            adapter,
                            p.hAllocation,
                            p.SegmentId,
                            p.SegmentAddress.QuadPart as u64,
                        )?;
                        Ok(())
                    }
                    _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_TRANSFER => {
                        let p = args.__bindgen_anon_1.Transfer;
                        if p.TransferSize != 0 {
                            return Err(THUFUR_NOT_SUPPORTED);
                        }
                        if args.MultipassOffset != 0
                            || p.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0
                        {
                            return Err(THUFUR_INVALID);
                        }
                        super::allocations::validate_handle(adapter, p.hAllocation)
                    }
                    _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_NOTIFY_RESIDENCY => {
                        if args.MultipassOffset != 0 {
                            return Err(THUFUR_INVALID);
                        }
                        let p = args.__bindgen_anon_1.NotifyResidency;
                        super::allocations::notify(adapter, &p)?;
                        if p.__bindgen_anon_1.Resident() != 0 {
                            return Err(THUFUR_NOT_SUPPORTED);
                        }
                        Ok(())
                    }
                    _ => Err(THUFUR_NOT_SUPPORTED),
                };
            }
            // Building validated DMA is independent of power and admission.
            // VidMm can prepare paging work before D0 or during recovery;
            // execution still passes through the submission phase gates.
            let mut next = 0;
            let written = match args.Operation {
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_DISCARD_CONTENT => {
                    let p = args.__bindgen_anon_1.DiscardContent;
                    if args.MultipassOffset != 0
                        || p.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0
                    {
                        return Err(THUFUR_INVALID);
                    }
                    match super::allocations::discard(
                        adapter,
                        p.hAllocation,
                        p.SegmentId,
                        p.SegmentAddress.QuadPart as u64,
                    )? {
                        Some(packet) => {
                            packet.encode(&[], buffer(args)?).ok_or(THUFUR_DMA_SPACE)?
                        }
                        None => 0,
                    }
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_MAP_APERTURE_SEGMENT
                | _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_UNMAP_APERTURE_SEGMENT => {
                    // The handle is null for DMA and paging buffers, and a
                    // system allocation otherwise.
                    let handle = if args.Operation
                        == _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_MAP_APERTURE_SEGMENT
                    {
                        args.__bindgen_anon_1.MapApertureSegment.hAllocation
                    } else {
                        args.__bindgen_anon_1.UnmapApertureSegment.hAllocation
                    };
                    if !handle.is_null() {
                        super::allocations::system(adapter, handle)?;
                    }
                    let (written, cursor) = aperture::build(args, execution.aperture())?;
                    next = cursor;
                    written
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_NOTIFY_RESIDENCY => {
                    let p = args.__bindgen_anon_1.NotifyResidency;
                    if args.MultipassOffset != 0 {
                        return Err(THUFUR_INVALID);
                    }
                    let packet = super::allocations::notify(adapter, &p)?;
                    packet.encode(&[], buffer(args)?).ok_or(THUFUR_DMA_SPACE)?
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_UPDATE_PAGE_TABLE => {
                    let p = args.__bindgen_anon_1.UpdatePageTable;
                    if p.NumPageTableEntries == 0 {
                        return Ok(());
                    }
                    let entries = source(&p)?;
                    if p.UpdateMode != _DXGK_PAGETABLEUPDATEMODE_DXGK_PAGETABLEUPDATE_GPU_PHYSICAL {
                        return Err(THUFUR_NOT_SUPPORTED);
                    }
                    let target = p.PageTableAddress.__bindgen_anon_1.GpuPhysical;
                    if target.SegmentId != 1
                        || target.Padding != 0
                        || target.SegmentOffset & (PAGE_BYTES - 1) != 0
                    {
                        return Err(THUFUR_INVALID);
                    }
                    let update = Update {
                        target: target
                            .SegmentOffset
                            .checked_add(u64::from(p.StartIndex) * 8)
                            .ok_or(THUFUR_INVALID)?,
                        first: p.FirstPteVirtualAddress,
                        count: p.NumPageTableEntries,
                        cursor: args.MultipassOffset,
                        level: p.PageTableLevel,
                        pages64k: p.Flags.Use64KBPages() != 0,
                    };
                    let mut patch = Patch::new(entries, update, segment).map_err(error)?;
                    let space = objects::process_id(adapter, p.hProcess)?;
                    let n = patch.encode(space, buffer(args)?).map_err(error)?;
                    if patch.cursor() != p.NumPageTableEntries {
                        next = patch.cursor();
                    }
                    n
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_FLUSH_TLB => {
                    let p = args.__bindgen_anon_1.FlushTlb;
                    let id = objects::process_id(adapter, p.hProcess)?;
                    Paging {
                        command: PAGING_FLUSH_TLB,
                        id,
                        ..Paging::default()
                    }
                    .encode(&[], buffer(args)?)
                    .ok_or(THUFUR_DMA_SPACE)?
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_VIRTUAL_TRANSFER => {
                    let p = args.__bindgen_anon_1.TransferVirtual;
                    if p.TransferSizeInBytes == 0 {
                        return Ok(());
                    }
                    let (instruction, cursor) = Instruction::Transfer {
                        source: p.SourceVirtualAddress,
                        destination: p.DestinationVirtualAddress,
                        bytes: p.TransferSizeInBytes,
                        direction: p.TransferDirection as u32,
                    }
                    .portion(args.MultipassOffset, args.DmaSize as usize)
                    .map_err(error)?;
                    next = cursor;
                    instruction.encode(buffer(args)?).map_err(error)?
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_VIRTUAL_FILL => {
                    let p = args.__bindgen_anon_1.FillVirtual;
                    if p.FillSizeInBytes == 0 {
                        return Ok(());
                    }
                    let (instruction, cursor) = Instruction::Fill {
                        destination: p.DestinationVirtualAddress,
                        bytes: p.FillSizeInBytes,
                        pattern: p.FillPattern,
                    }
                    .portion(args.MultipassOffset, args.DmaSize as usize)
                    .map_err(error)?;
                    next = cursor;
                    instruction.encode(buffer(args)?).map_err(error)?
                }
                _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_COPY_PAGE_TABLE_ENTRIES => {
                    let p = args.__bindgen_anon_1.CopyPageTableEntries;
                    if p.NumRanges == 0 {
                        return Ok(());
                    }
                    if p.pRanges.is_null()
                        || !p.pRanges.is_aligned()
                        || p.NumRanges > 16384
                        || args.MultipassOffset >> 16 > p.NumRanges
                    {
                        return Err(THUFUR_INVALID);
                    }
                    let ranges = core::slice::from_raw_parts(p.pRanges, p.NumRanges as usize);
                    for r in ranges {
                        if r.NumPageTableEntries > 1 << LEAF_BITS
                            || r.SrcStartPteIndex
                                .checked_add(r.NumPageTableEntries)
                                .is_none_or(|end| end > 1 << LEAF_BITS)
                            || r.DstStartPteIndex
                                .checked_add(r.NumPageTableEntries)
                                .is_none_or(|end| end > 1 << LEAF_BITS)
                        {
                            return Err(THUFUR_INVALID);
                        }
                    }
                    let mut used = 0;
                    let mut i = (args.MultipassOffset >> 16) as usize;
                    let mut done = args.MultipassOffset & 0xffff;
                    while i < ranges.len() {
                        let r = &ranges[i];
                        let instruction = Instruction::CopyTable {
                            source: r
                                .SrcPageTableAddress
                                .checked_add(u64::from(r.SrcStartPteIndex) * 8)
                                .ok_or(THUFUR_INVALID)?,
                            destination: r
                                .DstPageTableAddress
                                .checked_add(u64::from(r.DstStartPteIndex) * 8)
                                .ok_or(THUFUR_INVALID)?,
                            bytes: u64::from(r.NumPageTableEntries) * 8,
                        };
                        if r.NumPageTableEntries == 0 {
                            if done != 0 {
                                return Err(THUFUR_INVALID);
                            }
                            i += 1;
                            continue;
                        }
                        match instruction.portion(done, args.DmaSize as usize - used) {
                            Ok((part, cursor)) => {
                                used += part.encode(&mut buffer(args)?[used..]).map_err(error)?;
                                if cursor != 0 {
                                    next = ((i as u32) << 16) | cursor;
                                    break;
                                }
                                i += 1;
                                done = 0;
                            }
                            Err(Error::Buffer) if used != 0 => {
                                next = ((i as u32) << 16) | done;
                                break;
                            }
                            Err(e) => return Err(error(e)),
                        }
                    }
                    used
                }
                _ => return Err(THUFUR_NOT_SUPPORTED),
            };
            args.pDmaBuffer = args.pDmaBuffer.cast::<u8>().add(written).cast();
            args.DmaSize -= written as u32;
            args.MultipassOffset = next;
            if next != 0 {
                Err(THUFUR_DMA_SPACE)
            } else {
                Ok(())
            }
        })();
        let status = result.err().unwrap_or(THUFUR_SUCCESS);
        if status < 0 && status != THUFUR_DMA_SPACE {
            if !FIRST_FAILURE.swap(true, Ordering::Relaxed) {
                super::record("PagingFirstStatus", status as u32);
                super::record("PagingFirstOperation", (*args).Operation as u32);
            }
            super::record("PagingStatus", status as u32);
            super::record("PagingOperation", (*args).Operation as u32);
            super::record("PagingDmaSize", (*args).DmaSize);
            super::record("PagingCursor", (*args).MultipassOffset);
            if (*args).Operation == _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_DISCARD_CONTENT
            {
                let p = &(*args).__bindgen_anon_1.DiscardContent;
                super::record("PagingDiscardSegment", p.SegmentId);
                super::record("PagingDiscardAddressLow", p.SegmentAddress.QuadPart as u32);
                super::record(
                    "PagingDiscardAddressHigh",
                    (p.SegmentAddress.QuadPart >> 32) as u32,
                );
            }
            if (*args).Operation
                == _DXGK_BUILDPAGINGBUFFER_OPERATION_DXGK_OPERATION_UPDATE_PAGE_TABLE
            {
                let p = &(*args).__bindgen_anon_1.UpdatePageTable;
                super::record("PagingLevel", p.PageTableLevel);
                super::record("PagingStart", p.StartIndex);
                super::record("PagingCount", p.NumPageTableEntries);
                super::record("PagingMode", p.UpdateMode as u32);
            }
        }
        status
    }
}
