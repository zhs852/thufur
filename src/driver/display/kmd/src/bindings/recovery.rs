use super::{execution, raw::*};
#[cfg(feature = "diagnostics")]
use crate::diagnostics::{Event as TraceEvent, record as trace};
use crate::protocol::node::Node;

fn failure(error: NTSTATUS) -> NTSTATUS {
    // Kernel waits may return a nonnegative STATUS_TIMEOUT; an incomplete
    // recovery must never satisfy the OS's NT_SUCCESS test.
    if error < 0 {
        error
    } else {
        THUFUR_UNSUCCESSFUL
    }
}

pub(super) unsafe extern "C" fn current_fence(
    adapter: HANDLE,
    args: *mut DXGKARG_QUERYCURRENTFENCE,
) -> NTSTATUS {
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: WDDM retains these arguments through this PASSIVE query. The
    // runtime reports all newly observed work before publishing the result.
    unsafe {
        let Some(node) = Node::from_ordinal((*args).NodeOrdinal) else {
            return THUFUR_INVALID;
        };
        if (*args).EngineOrdinal != 0 {
            return THUFUR_INVALID;
        }
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        #[cfg(feature = "diagnostics")]
        trace(TraceEvent::Query, 0, 0);
        match execution.current_fence(node) {
            Ok(fence) => {
                #[cfg(feature = "diagnostics")]
                trace(TraceEvent::Queried, u64::from(fence), 0);
                (*args).CurrentFence = fence;
                THUFUR_SUCCESS
            }
            Err(error) => {
                #[cfg(feature = "diagnostics")]
                trace(TraceEvent::Queried, 0, error as u64);
                failure(error)
            }
        }
    }
}

pub(super) unsafe extern "C" fn dependent_group(
    adapter: HANDLE,
    args: *mut DXGKARG_QUERYDEPENDENTENGINEGROUP,
) -> NTSTATUS {
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: Dxgkrnl supplies a live adapter and writable WDK query at PASSIVE.
    // Every supported query succeeds and includes the node being reset.
    unsafe {
        let Some(node) = Node::from_ordinal((*args).NodeOrdinal) else {
            return THUFUR_INVALID;
        };
        if (*args).EngineOrdinal != 0 {
            return THUFUR_INVALID;
        }
        (*args).DependentNodeOrdinalMask = 1 << node.ordinal();
    }
    THUFUR_SUCCESS
}

pub(super) unsafe extern "C" fn engine_status(
    adapter: HANDLE,
    args: *mut DXGKARG_QUERYENGINESTATUS,
) -> NTSTATUS {
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: The OS retains the adapter and query through this PASSIVE call.
    // Lack of progress is reported in Responsive, never as a failed query.
    unsafe {
        let Some(node) = Node::from_ordinal((*args).NodeOrdinal) else {
            return THUFUR_INVALID;
        };
        if (*args).EngineOrdinal != 0 {
            return THUFUR_INVALID;
        }
        let responsive =
            execution(adapter).is_some_and(|execution| execution.engine_responsive(node));
        (*args).EngineStatus.__bindgen_anon_1.Value = u32::from(responsive);
    }
    THUFUR_SUCCESS
}

pub(super) unsafe extern "C" fn reset_engine(
    adapter: HANDLE,
    args: *mut DXGKARG_RESETENGINE,
) -> NTSTATUS {
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: WDDM retains these objects through the PASSIVE reset. Only a
    // completed reset may publish the locally mapped last aborted OS fence.
    unsafe {
        let Some(node) = Node::from_ordinal((*args).NodeOrdinal) else {
            return THUFUR_INVALID;
        };
        if (*args).EngineOrdinal != 0 {
            return THUFUR_INVALID;
        }
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        super::record("ResetEngineNode", node.ordinal());
        match execution.engine_reset(node) {
            Ok(fence) => {
                super::record("ResetEngineStatus", THUFUR_SUCCESS as u32);
                (*args).LastAbortedFenceId = fence;
                THUFUR_SUCCESS
            }
            Err(error) => {
                super::record("ResetEngineStatus", failure(error) as u32);
                failure(error)
            }
        }
    }
}

pub(super) unsafe extern "C" fn reset_from_timeout(adapter: HANDLE) -> NTSTATUS {
    if adapter.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: Dxgkrnl holds the adapter through this PASSIVE reset. Runtime
    // stops CPU preparation and GPU memory access before reporting success.
    unsafe {
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        execution
            .adapter_reset()
            .map_or_else(failure, |()| THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn restart_from_timeout(adapter: HANDLE) -> NTSTATUS {
    if adapter.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: The live adapter is retained at PASSIVE after OS resource
    // cleanup. Runtime restores surviving infrastructure before admission.
    unsafe {
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        execution
            .adapter_restart()
            .map_or_else(failure, |()| THUFUR_SUCCESS)
    }
}
