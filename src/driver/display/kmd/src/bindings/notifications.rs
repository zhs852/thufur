use super::raw::*;
use crate::{
    protocol::{node::Node, registers::NODE_COUNT},
    queue::Event,
    scheduler::{Fault, Identity},
};
use core::mem::{offset_of, size_of, zeroed};

const _: () = {
    assert!(size_of::<DXGKARGCB_NOTIFY_INTERRUPT_DATA>() == THUFUR_NOTIFY_BYTES as usize);
    assert!(
        offset_of!(DXGKARGCB_NOTIFY_INTERRUPT_DATA, __bindgen_anon_1)
            == THUFUR_NOTIFY_UNION as usize
    );
    assert!(size_of::<THUFUR_DMA_PAGE_FAULT>() == THUFUR_FAULT_BYTES as usize);
    assert!(offset_of!(THUFUR_DMA_PAGE_FAULT, PageFaultFlags) == THUFUR_FAULT_FLAGS as usize);
    assert!(
        offset_of!(THUFUR_DMA_PAGE_FAULT, FaultedProcessHandle) == THUFUR_FAULT_PROCESS as usize
    );
    assert!(size_of::<THUFUR_DMA_COMPLETED>() == THUFUR_COMPLETED_BYTES as usize);
    assert!(offset_of!(THUFUR_DMA_COMPLETED, SubmissionFenceId) == THUFUR_COMPLETED_FENCE as usize);
    assert!(offset_of!(THUFUR_DMA_COMPLETED, NodeOrdinal) == THUFUR_COMPLETED_NODE as usize);
    assert!(offset_of!(THUFUR_DMA_COMPLETED, EngineOrdinal) == THUFUR_COMPLETED_ENGINE as usize);
    assert!(size_of::<THUFUR_DMA_PREEMPTED>() == THUFUR_PREEMPTED_BYTES as usize);
    assert!(
        offset_of!(THUFUR_DMA_PREEMPTED, PreemptionFenceId) == THUFUR_PREEMPTED_REQUEST as usize
    );
    assert!(
        offset_of!(THUFUR_DMA_PREEMPTED, LastCompletedFenceId) == THUFUR_PREEMPTED_FENCE as usize
    );
    assert!(offset_of!(THUFUR_DMA_PREEMPTED, NodeOrdinal) == THUFUR_PREEMPTED_NODE as usize);
    assert!(offset_of!(THUFUR_DMA_PREEMPTED, EngineOrdinal) == THUFUR_PREEMPTED_ENGINE as usize);
};

pub(super) const POLL_BUDGET: usize = 8;
const BATCH_CAPACITY: usize = POLL_BUDGET + NODE_COUNT as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Notice {
    pub node: Node,
    pub event: Event,
}

impl Notice {
    const EMPTY: Self = Self {
        node: Node::Render,
        event: Event::Retired,
    };
}

/// One bounded retirement turn, including each CPU-acknowledged preemption.
#[derive(Clone, Copy)]
pub(super) struct Batch {
    events: [Notice; BATCH_CAPACITY],
    len: usize,
}

impl Batch {
    pub const EMPTY: Self = Self {
        events: [Notice::EMPTY; BATCH_CAPACITY],
        len: 0,
    };

    pub fn push(&mut self, node: Node, event: Event) {
        if event != Event::Retired {
            self.events[self.len] = Notice { node, event };
            self.len += 1;
        }
    }

    pub fn cancel(&mut self, node: Node) {
        let mut len = 0;
        for i in 0..self.len {
            if self.events[i].node != node {
                self.events[len] = self.events[i];
                len += 1;
            }
        }
        self.len = len;
    }

    pub fn events(&self) -> &[Notice] {
        &self.events[..self.len]
    }
}

fn empty() -> DXGKARGCB_NOTIFY_INTERRUPT_DATA {
    // SAFETY: The WDK notification is a plain C value with integer, bitfield
    // and pointer storage. Zero initializes reserved bytes and null handles;
    // the selected union member is fully populated before the OS sees it.
    unsafe { zeroed() }
}

pub fn completed(node: Node, os: u32) -> DXGKARGCB_NOTIFY_INTERRUPT_DATA {
    let mut data = empty();
    data.InterruptType = _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_COMPLETED;
    data.__bindgen_anon_1.DmaCompleted = THUFUR_DMA_COMPLETED {
        SubmissionFenceId: os,
        NodeOrdinal: node.ordinal(),
        EngineOrdinal: 0,
    };
    data
}

pub fn preempted(node: Node, request: u32, completed: u32) -> DXGKARGCB_NOTIFY_INTERRUPT_DATA {
    let mut data = empty();
    data.InterruptType = _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_PREEMPTED;
    data.__bindgen_anon_1.DmaPreempted = THUFUR_DMA_PREEMPTED {
        PreemptionFenceId: request,
        LastCompletedFenceId: completed,
        NodeOrdinal: node.ordinal(),
        EngineOrdinal: 0,
    };
    data
}

pub fn event(notice: Notice) -> Option<DXGKARGCB_NOTIFY_INTERRUPT_DATA> {
    Some(match notice.event {
        Event::Completed(os) => completed(notice.node, os),
        Event::Preempted { request, completed } => preempted(notice.node, request, completed),
        Event::Fault(f) => fault(notice.node, f),
        Event::Retired => return None,
    })
}

pub fn fault(node: Node, f: Fault) -> DXGKARGCB_NOTIFY_INTERRUPT_DATA {
    let mut data = empty();
    let code = _DXGK_FAULT_ERROR_CODE__bindgen_ty_1__bindgen_ty_2 {
        _bitfield_1: _DXGK_FAULT_ERROR_CODE__bindgen_ty_1__bindgen_ty_2::new_bitfield_1(
            1, f.reason,
        ),
    };
    data.InterruptType = _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_PAGE_FAULTED;
    data.__bindgen_anon_1.DmaPageFaulted = THUFUR_DMA_PAGE_FAULT {
        FaultedFenceId: f.packet.map_or(0, |p| p.os_id),
        FaultedPrimitiveAPISequenceNumber: THUFUR_UNKNOWN_SEQUENCE,
        FaultedPipelineStage: _DXGK_RENDER_PIPELINE_STAGE_DXGK_RENDER_PIPELINE_STAGE_UNKNOWN,
        FaultedBindTableEntry: THUFUR_UNKNOWN_BIND,
        PageFaultFlags: if f.packet.is_some() {
            0
        } else {
            _DXGK_PAGE_FAULT_FLAGS_DXGK_PAGE_FAULT_FENCE_INVALID
                | _DXGK_PAGE_FAULT_FLAGS_DXGK_PAGE_FAULT_ENGINE_RESET_REQUIRED
        },
        FaultedVirtualAddress: 0,
        NodeOrdinal: node.ordinal(),
        EngineOrdinal: 0,
        PageTableLevel: 0,
        FaultErrorCode: DXGK_FAULT_ERROR_CODE {
            __bindgen_anon_1: _DXGK_FAULT_ERROR_CODE__bindgen_ty_1 {
                __bindgen_anon_2: code,
            },
        },
        FaultedProcessHandle: f.packet.map_or(0, |p| p.process) as HANDLE,
    };
    data
}

/// Load-time ABI regression, without notifying an OS with no submitted work.
pub fn self_test() -> bool {
    for node in Node::ALL {
        if event(Notice {
            node,
            event: Event::Retired,
        })
        .is_some()
        {
            return false;
        }
        for os in [u32::MAX, 0, 1, 1] {
            let data = event(Notice {
                node,
                event: Event::Completed(os),
            })
            .unwrap();
            // SAFETY: Completed selects and fully initializes DmaCompleted.
            let c = unsafe { data.__bindgen_anon_1.DmaCompleted };
            if data.InterruptType != _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_COMPLETED
                || c.SubmissionFenceId != os
                || c.NodeOrdinal != node.ordinal()
                || c.EngineOrdinal != 0
            {
                return false;
            }
            for request in [0, u32::MAX] {
                let data = event(Notice {
                    node,
                    event: Event::Preempted {
                        request,
                        completed: os,
                    },
                })
                .unwrap();
                // SAFETY: Preempted selects and fully initializes DmaPreempted.
                let p = unsafe { data.__bindgen_anon_1.DmaPreempted };
                if data.InterruptType != _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_PREEMPTED
                    || p.PreemptionFenceId != request
                    || p.LastCompletedFenceId != os
                    || p.NodeOrdinal != node.ordinal()
                    || p.EngineOrdinal != 0
                {
                    return false;
                }
            }
        }
        for packet in [
            None,
            Some(Identity {
                serial: u64::MAX,
                os_id: u32::MAX,
                context: 5,
                process: 0x1234,
            }),
        ] {
            let data = event(Notice {
                node,
                event: Event::Fault(Fault {
                    packet,
                    reason: crate::protocol::registers::FAULT_GPU,
                }),
            })
            .unwrap();
            // SAFETY: fault() initializes DmaPageFaulted and the device-specific
            // error-code view, the exact union members read below.
            let f = unsafe { data.__bindgen_anon_1.DmaPageFaulted };
            // SAFETY: Same active, initialized device-specific bitfield member.
            let code = unsafe { f.FaultErrorCode.__bindgen_anon_1.__bindgen_anon_2 };
            if data.InterruptType != _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_DMA_PAGE_FAULTED
                || f.FaultedFenceId != packet.map_or(0, |p| p.os_id)
                || f.FaultedProcessHandle as usize != packet.map_or(0, |p| p.process)
                || f.PageFaultFlags != if packet.is_some() { 0 } else { 10 }
                || f.FaultedPrimitiveAPISequenceNumber != u64::MAX
                || f.FaultedBindTableEntry != u32::MAX
                || f.FaultedVirtualAddress != 0
                || f.FaultedPipelineStage != 0
                || f.NodeOrdinal != node.ordinal()
                || f.EngineOrdinal != 0
                || f.PageTableLevel != 0
                || code.IsDeviceSpecificCodeReservedBit() != 1
                || code.DeviceSpecificCode() != 6
            {
                return false;
            }
        }
    }
    true
}
