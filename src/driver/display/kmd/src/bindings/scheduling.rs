use super::{execution, objects, raw::*};
#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Event as TraceEvent, record as trace};
use crate::protocol::node::Node;
use crate::protocol::registers::*;

#[derive(Clone, Copy)]
pub(super) struct Request {
    pub address: u64,
    pub bytes: usize,
    pub flags: u32,
    pub null_context: bool,
}

fn request(args: &DXGKARG_SUBMITCOMMANDVIRTUAL) -> Result<Request, NTSTATUS> {
    // SAFETY: Flags is initialized plain WDK bitfield storage.
    let flags = unsafe { args.Flags.__bindgen_anon_1.__bindgen_anon_1 };
    if flags.Reserved() != 0
        || flags.Flip() != 0
        || flags.FlipWithNoWait() != 0
        || args.DmaBufferSize > MAX_DMA_BYTES
        || args.DmaBufferPrivateDataSize != 0
        || args.DmaBufferUmdPrivateDataSize != 0
        || (args.hContext.is_null() && flags.ContextSwitch() == 0)
        || (flags.ContextSwitch() != 0 && args.DmaBufferSize != 0)
    {
        return Err(THUFUR_INVALID);
    }
    // Source/interval are meaningful only for flips, whose display path is
    // not exposed yet. EngineOrdinal is reserved; a typed context owns its node.
    Ok(Request {
        address: args.DmaBufferVirtualAddress,
        null_context: flags.ContextSwitch() != 0,
        bytes: if flags.NullRendering() != 0 {
            0
        } else {
            args.DmaBufferSize as usize
        },
        flags: if flags.Paging() != 0 {
            FLAG_PAGING | FLAG_KERNEL
        } else if flags.Present() != 0 && flags.RedirectedPresent() == 0 {
            // Present is set by the OS for KMD-built DMA. User submissions
            // expose PresentRedirected instead and never gain kernel authority.
            FLAG_KERNEL
        } else {
            0
        } | if flags.Present() != 0 || flags.RedirectedPresent() != 0 {
            FLAG_PRESENT
        } else {
            0
        } | if flags.Resubmission() != 0 {
            FLAG_RESUBMISSION
        } else {
            0
        },
    })
}

pub(super) unsafe extern "C" fn submit_virtual(
    adapter: HANDLE,
    args: *const DXGKARG_SUBMITCOMMANDVIRTUAL,
) -> NTSTATUS {
    // SAFETY: WDDM retains the adapter, context and readable argument through
    // this PASSIVE callback. Input DMA is read only through the bounded walker.
    unsafe {
        let execution = execution(adapter).expect("WDDM retains the started submission runtime");
        let args = &*args;
        // NodeOrdinal is defined only for a null handle. Even a context-switch
        // packet with a live handle uses that context's immutable node.
        let bound = if args.hContext.is_null() {
            None
        } else {
            match objects::submission_identity(adapter, args.hContext) {
                Ok(identity) => Some(identity),
                Err(error) => return error,
            }
        };
        let node = match bound
            .map(|i| i.node)
            .or_else(|| Node::from_ordinal(args.NodeOrdinal))
        {
            Some(node) => node,
            None => return THUFUR_INVALID,
        };
        let request = request(args).and_then(|mut request| {
            if request.null_context {
                request.flags |= FLAG_KERNEL;
                if node == Node::Copy {
                    request.flags |= FLAG_PAGING;
                }
            }
            if node == Node::Copy
                && request.flags & (FLAG_KERNEL | FLAG_PAGING) != FLAG_KERNEL | FLAG_PAGING
            {
                return Err(THUFUR_INVALID);
            }
            Ok(request)
        });
        let identity = if request.as_ref().is_ok_and(|r| r.null_context) {
            None
        } else {
            bound
        };
        #[cfg(feature = "diagnostics")]
        trace(
            TraceEvent::Submit,
            u64::from(args.SubmissionFenceId) | u64::from(args.Flags.__bindgen_anon_1.Value) << 32,
            identity.map_or(u64::MAX, |i| u64::from(i.context)),
        );
        let status = execution.submit_virtual(node, identity, args.SubmissionFenceId, request);
        #[cfg(feature = "diagnostics")]
        trace(
            TraceEvent::Submitted,
            u64::from(args.SubmissionFenceId),
            status as u64,
        );
        if status != THUFUR_SUCCESS {
            super::record("SubmitVirtualStatus", status as u32);
            super::record("SubmitVirtualFlags", args.Flags.__bindgen_anon_1.Value);
            super::record("SubmitVirtualBytes", args.DmaBufferSize);
            super::record("SubmitVirtualPrivateBytes", args.DmaBufferPrivateDataSize);
            super::record("SubmitVirtualUmdBytes", args.DmaBufferUmdPrivateDataSize);
        }
        status
    }
}

pub(super) unsafe extern "C" fn preempt(
    adapter: HANDLE,
    args: *const DXGKARG_PREEMPTCOMMAND,
) -> NTSTATUS {
    // SAFETY: WDDM retains these arguments at <= DISPATCH_LEVEL. Failure is
    // reported through engine recovery, never a forbidden DDI error return.
    unsafe {
        let execution = execution(adapter).expect("WDDM retains the started preemption runtime");
        let args = &*args;
        #[cfg(feature = "diagnostics")]
        trace(TraceEvent::Preempt, u64::from(args.PreemptionFenceId), 0);
        if let Some(node) = Node::from_ordinal(args.NodeOrdinal) {
            if args.EngineOrdinal != 0 || execution.preempt(node, args.PreemptionFenceId).is_err() {
                execution.submission_recovery(node, None);
            }
        } else {
            execution.fail_global_objects();
        }
        #[cfg(feature = "diagnostics")]
        trace(TraceEvent::Preempted, u64::from(args.PreemptionFenceId), 0);
    }
    THUFUR_SUCCESS
}

// WDDM classifies the render DDI table before querying GPU-MMU capabilities.
// Physical user submissions are not exposed by this GPUVA-only driver.
pub(super) unsafe extern "C" fn render_physical(
    _context: HANDLE,
    _args: *mut DXGKARG_RENDER,
) -> NTSTATUS {
    super::record("PhysicalRenderRejected", 1);
    THUFUR_NOT_SUPPORTED
}

pub(super) unsafe extern "C" fn patch_physical(
    _adapter: HANDLE,
    _args: *const DXGKARG_PATCH,
) -> NTSTATUS {
    super::record("PhysicalPatchRejected", 1);
    THUFUR_NOT_SUPPORTED
}

pub(super) unsafe extern "C" fn submit_physical(
    _adapter: HANDLE,
    _args: *const DXGKARG_SUBMITCOMMAND,
) -> NTSTATUS {
    // The scheduler receives an explicit permitted rejection; it is never
    // reported as completed work.
    THUFUR_INVALID
}
