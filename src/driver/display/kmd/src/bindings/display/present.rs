use super::super::{allocations, objects, raw::*, record};
use crate::protocol::allocation::PRIMARY;
mod blt;

pub(in crate::bindings) unsafe extern "C" fn present(
    context: HANDLE,
    args: *mut DXGKARG_PRESENT,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl retains the context, device-specific allocation list and
    // output for this PASSIVE callback. No guest command supplies these handles.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_mut().ok_or(THUFUR_INVALID)?;
            let mut supported: DXGK_PRESENTFLAGS = core::mem::zeroed();
            supported.__bindgen_anon_1.__bindgen_anon_1.set_Blt(1);
            if args.Flags.__bindgen_anon_1.Value == supported.__bindgen_anon_1.Value {
                return blt::build(context, args);
            }
            supported.__bindgen_anon_1.Value = 0;
            supported.__bindgen_anon_1.__bindgen_anon_1.set_Flip(1);
            let flip = supported.__bindgen_anon_1.Value;
            supported
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_FlipWithNoWait(1);
            if args.Flags.__bindgen_anon_1.Value != flip
                && args.Flags.__bindgen_anon_1.Value != supported.__bindgen_anon_1.Value
            {
                return Err(THUFUR_ILLEGAL_INSTRUCTION);
            }
            if !args.pDmaBuffer.is_null()
                || args.MultipassOffset != 0
                || args.PrivateDriverDataSize != 0
            {
                return Err(THUFUR_INVALID);
            }
            let list = args.__bindgen_anon_1.pAllocationInfo;
            if list.is_null() || !list.is_aligned() {
                return Err(THUFUR_INVALID);
            }
            let device = objects::context_device(context)?;
            let source = (*list.add(THUFUR_PRESENT_SOURCE as usize)).hDeviceSpecificAllocation;
            let description = allocations::present_description(device, source)?;
            if description.flags & PRIMARY == 0
                || description.pitch & 255 != 0
                || ![
                    _D3DDDIFORMAT_D3DDDIFMT_A8R8G8B8,
                    _D3DDDIFORMAT_D3DDDIFMT_X8R8G8B8,
                    _D3DDDIFORMAT_D3DDDIFMT_A8B8G8R8,
                ]
                .contains(&(description.format as D3DDDIFORMAT))
            {
                return Err(THUFUR_INVALID);
            }
            // The OS orders rendering before the later MMIO address callback.
            // No DMA completion or VSync is manufactured by validation.
            Ok(())
        })();
        let status = result.err().unwrap_or(THUFUR_SUCCESS);
        if status < 0 && status != THUFUR_DMA_SPACE {
            record("PresentStatus", status as u32);
            if let Some(args) = args.as_ref() {
                record("PresentFlags", args.Flags.__bindgen_anon_1.Value);
                record("PresentSources", args.NumSrcAllocations);
                record("PresentDestinations", args.NumDstAllocations);
            }
        }
        status
    }
}
