use super::*;
use crate::protocol::{paging::Paging, registers::*};

/// # Safety
/// VidMm retains the allocation through this paging construction callback.
pub(in crate::bindings) unsafe fn discard(
    adapter: HANDLE,
    handle: HANDLE,
    segment_id: u32,
    address: u64,
) -> Result<Option<Paging>, NTSTATUS> {
    // SAFETY: The handle is the OS-retained allocation returned by CreateAllocation.
    unsafe {
        validate_handle(adapter, handle)?;
        let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
        let segment = execution.adapter().segment().1;
        let a = &*handle.cast::<Allocation>();
        let bytes = a.size(segment).ok_or(THUFUR_INVALID)?;
        if a.description.flags & allocation::SYSTEM != 0 {
            // Aperture pages are guest RAM VidMm owns; the device keeps no copy.
            return if segment_id == crate::aperture::SEGMENT
                && execution.aperture().holds(address, bytes)
            {
                Ok(None)
            } else {
                Err(THUFUR_INVALID)
            };
        }
        if segment_id != 1
            || address & (PAGE_BYTES - 1) != 0
            || address.checked_add(bytes).is_none_or(|end| end > segment)
        {
            return Err(THUFUR_INVALID);
        }
        Ok(Some(Paging {
            command: PAGING_DISCARD,
            offset: address,
            bytes,
            ..Paging::default()
        }))
    }
}

/// # Safety
/// VidMm retains the allocation while constructing its paging operation.
pub(in crate::bindings) unsafe fn notify(
    adapter: HANDLE,
    p: &DXGK_BUILDPAGINGBUFFER_NOTIFYRESIDENCY,
) -> Result<Paging, NTSTATUS> {
    // SAFETY: The OS supplied a typed allocation and initialized WDK flags.
    unsafe {
        let a = p.hAllocation.cast::<Allocation>();
        if a.is_null() || (*a).adapter != adapter.cast() {
            return Err(THUFUR_INVALID_HANDLE);
        }
        let flags = p.__bindgen_anon_1;
        // The WDK declares these bitfields in a union, so its Reserved()
        // accessor overlaps Resident. Validate the unused bits directly.
        if flags._bitfield_1.get_const::<1, 31>() != 0 || p.PhysicalAddress.Padding != 0 {
            return Err(THUFUR_INVALID);
        }
        let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
        let (base, segment) = execution.adapter().segment();
        if flags.Resident() == 0 {
            if p.PhysicalAddress.SegmentId != 0 || p.PhysicalAddress.SegmentOffset != 0 {
                return Err(THUFUR_INVALID);
            }
            return Ok(Paging {
                command: PAGING_REMAP_MOB,
                id: (*a).mob.id,
                flags: 7,
                ..Paging::default()
            });
        }
        let offset = p.PhysicalAddress.SegmentOffset;
        let bytes = (*a).size(segment).ok_or(THUFUR_INVALID)?;
        if p.PhysicalAddress.SegmentId != 1
            || offset & (PAGE_BYTES - 1) != 0
            || offset.checked_add(bytes).is_none_or(|end| end > segment)
        {
            return Err(THUFUR_INVALID);
        }
        let physical = u64::try_from(base.QuadPart).map_err(|_| THUFUR_INVALID)?;
        Ok(Paging {
            command: PAGING_REMAP_MOB,
            id: (*a).mob.id,
            flags: 3,
            offset: physical.checked_add(offset).ok_or(THUFUR_INVALID)? / 4096,
            bytes,
            ..Paging::default()
        })
    }
}
