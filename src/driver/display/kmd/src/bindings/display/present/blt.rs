use super::super::super::{allocations, objects, raw::*};
use crate::{
    aperture,
    present::{DESTINATION_VIRTUAL, SOURCE_VIRTUAL, frames},
    protocol::{
        allocation::{self, Description},
        kernel::{Blt, BltOperation, Rect},
    },
};

/// A copy whose destination starts left of or above its allocation loses that
/// edge on both sides.
fn mapping(args: &DXGKARG_PRESENT) -> Result<(Rect, Rect), NTSTATUS> {
    let size = |r: &RECT| {
        let width = r.right.checked_sub(r.left).filter(|&n| n > 0)?;
        let height = r.bottom.checked_sub(r.top).filter(|&n| n > 0)?;
        Some((width, height))
    };
    let (source, destination) = (&args.SrcRect, &args.DstRect);
    let (width, height) = size(source).ok_or(THUFUR_INVALID)?;
    let to = size(destination).ok_or(THUFUR_INVALID)?;
    let (cut_x, cut_y) = (
        destination.left.saturating_neg().max(0),
        destination.top.saturating_neg().max(0),
    );
    if (cut_x, cut_y) != (0, 0) && to != (width, height) {
        return Err(THUFUR_ILLEGAL_INSTRUCTION);
    }
    if source.left < 0 || source.top < 0 || cut_x >= width || cut_y >= height {
        return Err(THUFUR_INVALID);
    }
    let rect = |r: &RECT, (width, height): (i32, i32)| Rect {
        x: r.left.saturating_add(cut_x) as u32,
        y: r.top.saturating_add(cut_y) as u32,
        width: (width - cut_x) as u32,
        height: (height - cut_y) as u32,
    };
    Ok((rect(source, (width, height)), rect(destination, to)))
}

fn rectangle(
    p: &Blt,
    source: Description,
    destination: Description,
    r: RECT,
) -> Result<Rect, NTSTATUS> {
    if r.left < 0 || r.top < 0 || r.right <= r.left || r.bottom <= r.top {
        return Err(THUFUR_INVALID);
    }
    let r = Rect {
        x: r.left as u32,
        y: r.top as u32,
        width: (r.right - r.left) as u32,
        height: (r.bottom - r.top) as u32,
    };
    let whole = |d: Description| Rect {
        x: 0,
        y: 0,
        width: d.width,
        height: d.height,
    };
    if !r.inside(p.to) || !r.inside(whole(destination)) || !p.reads(r).inside(whole(source)) {
        return Err(THUFUR_INVALID);
    }
    Ok(r)
}

/// # Safety
/// Dxgkrnl retains its context, OS allocation list, rectangles and DMA output.
pub(super) unsafe fn build(context: HANDLE, args: &mut DXGKARG_PRESENT) -> Result<(), NTSTATUS> {
    // SAFETY: Every pointer is an OS-owned argument of this PASSIVE callback;
    // device-specific handles are validated against their owning typed device.
    unsafe {
        if args.PrivateDriverDataSize != 0 {
            return Err(THUFUR_INVALID);
        }
        let list = args.__bindgen_anon_1.pAllocationInfo;
        if list.is_null() || !list.is_aligned() {
            return Err(THUFUR_INVALID);
        }
        let device = objects::context_device(context)?;
        let src = &*list.add(THUFUR_PRESENT_SOURCE as usize);
        let dst = &*list.add(THUFUR_PRESENT_DESTINATION as usize);
        let source = allocations::present_description(device, src.hDeviceSpecificAllocation)?;
        let destination = allocations::present_description(device, dst.hDeviceSpecificAllocation)?;
        if ![21, 22, 32].contains(&source.format) || ![21, 22, 32].contains(&destination.format) {
            return Err(THUFUR_ILLEGAL_INSTRUCTION);
        }
        let (from, to) = mapping(args)?;
        // System images are reached through their GPU virtual address.
        let address =
            |entry: &DXGK_PRESENTALLOCATIONINFO, d: Description| -> Result<(u64, bool), NTSTATUS> {
                if entry.PhysicalAdapterIndex != 0 {
                    return Err(THUFUR_INVALID);
                }
                let system = d.flags & allocation::SYSTEM != 0;
                match u32::from(entry.SegmentId) {
                    0 => Ok((entry.AllocationVirtualAddress, true)),
                    aperture::SEGMENT if system => Ok((entry.AllocationVirtualAddress, true)),
                    1 if !system => u64::try_from(entry.PhysicalAddress.QuadPart)
                        .map(|n| (n, false))
                        .map_err(|_| THUFUR_INVALID),
                    _ => Err(THUFUR_INVALID),
                }
            };
        let (source_address, source_virtual) = address(src, source)?;
        let (destination_address, destination_virtual) = address(dst, destination)?;
        let p = Blt {
            source: source_address,
            destination: destination_address,
            source_pitch: source.pitch,
            destination_pitch: destination.pitch,
            operation: if (source.format == 32) != (destination.format == 32) {
                BltOperation::SwapRedBlue
            } else {
                BltOperation::Copy
            },
            source_system: source.flags & allocation::SYSTEM != 0,
            destination_system: destination.flags & allocation::SYSTEM != 0,
            rectangles: 0,
            from,
            to,
        };
        let count = args.SubRectCnt.max(1);
        if args.SubRectCnt != 0 && (args.pDstSubRects.is_null() || !args.pDstSubRects.is_aligned())
        {
            return Err(THUFUR_INVALID);
        }
        let at = |i: u32| {
            if args.SubRectCnt == 0 {
                RECT {
                    left: to.x as i32,
                    top: to.y as i32,
                    right: args.DstRect.right,
                    bottom: args.DstRect.bottom,
                }
            } else {
                *args.pDstSubRects.add(i as usize)
            }
        };
        // A late invalid rectangle must not leave a partially built packet.
        for i in 0..count {
            rectangle(&p, source, destination, at(i))?;
        }
        let kinds = if source_virtual { SOURCE_VIRTUAL } else { 0 }
            | if destination_virtual {
                DESTINATION_VIRTUAL
            } else {
                0
            };
        if args.pDmaBuffer.is_null() || !(args.pDmaBuffer as usize).is_multiple_of(4) {
            return Err(THUFUR_INVALID);
        }
        let output =
            core::slice::from_raw_parts_mut(args.pDmaBuffer.cast::<u8>(), args.DmaSize as usize);
        let (used, next) = frames(
            p,
            kinds,
            count,
            |i| rectangle(&p, source, destination, at(i)).expect("a checked rectangle"),
            args.MultipassOffset,
            output,
        )
        .map_err(|_| THUFUR_INVALID)?;
        args.pDmaBuffer = args.pDmaBuffer.cast::<u8>().add(used).cast();
        match next {
            None => {
                args.MultipassOffset = count;
                Ok(())
            }
            Some(next) => {
                args.MultipassOffset = next;
                Err(THUFUR_DMA_SPACE)
            }
        }
    }
}
