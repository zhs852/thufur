//! Bounded diagnostics; only the two TDR reasons permit a PASSIVE state copy.
use super::{execution, raw::*};
use crate::protocol::{node::Node, registers::NODE_COUNT};
use crate::scheduler::Fault;
use core::{
    mem::{offset_of, size_of},
    ptr,
};

const ADAPTER_TIMEOUT: u32 = 0x117;
const ENGINE_TIMEOUT: u32 = 0x141;
const REPORT_BYTES: usize = 72;
const TOTAL_BYTES: usize = REPORT_BYTES * NODE_COUNT as usize;
const MAGIC: u32 = u32::from_le_bytes(*b"ThDb");
const VERSION: u32 = 1;
const HAS_STATE: u32 = 1;
const HAS_FAULT: u32 = 2;
const HAS_PACKET: u32 = 4;
const HAS_OFFSET: u32 = 8;

const _: () = {
    assert!(size_of::<DXGKARG_COLLECTDBGINFO_EXT>() == 32);
    assert!(offset_of!(DXGKARG_COLLECTDBGINFO_EXT, BucketingKey) == 0);
    assert!(offset_of!(DXGKARG_COLLECTDBGINFO_EXT, CurrentDmaBufferOffset) == 4);
    assert!(offset_of!(DXGKARG_COLLECTDBGINFO_EXT, Reserved2) == 8);
    assert!(offset_of!(DXGKARG_COLLECTDBGINFO_EXT, Reserved7) == 28);
};

struct Snapshot {
    pending: u32,
    retired: u64,
    epoch: u64,
    phase: u32,
    fault: Option<Fault>,
    offset: Option<u32>,
}

fn report(reason: u32, node: Node, snapshot: Option<Snapshot>) -> [u8; REPORT_BYTES] {
    let mut words = [0u32; REPORT_BYTES / 4];
    words[..4].copy_from_slice(&[MAGIC, VERSION, REPORT_BYTES as u32, reason]);
    words[17] = node.ordinal();
    if let Some(s) = snapshot {
        words[4] = HAS_STATE;
        words[5] = s.phase;
        words[6] = s.pending;
        words[8] = s.retired as u32;
        words[9] = (s.retired >> 32) as u32;
        words[10] = s.epoch as u32;
        words[11] = (s.epoch >> 32) as u32;
        if let Some(fault) = s.fault {
            words[4] |= HAS_FAULT;
            words[7] = fault.reason;
            if let Some(packet) = fault.packet {
                words[4] |= HAS_PACKET;
                words[12] = packet.serial as u32;
                words[13] = (packet.serial >> 32) as u32;
                words[14] = packet.os_id;
                words[15] = packet.context;
                if let Some(offset) = s.offset {
                    words[4] |= HAS_OFFSET;
                    words[16] = offset;
                }
            }
        }
    }
    let mut bytes = [0; REPORT_BYTES];
    for (out, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        out.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

pub(super) unsafe extern "C" fn collect(
    adapter: HANDLE,
    args: *const DXGKARG_COLLECTDBGINFO,
) -> NTSTATUS {
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: The OS retains these output ranges through the callback. A
    // short buffer is rejected before any write, including the extension.
    unsafe {
        let args = &*args;
        if args.pBuffer.is_null() || args.BufferSize < TOTAL_BYTES as SIZE_T {
            return THUFUR_UNSUCCESSFUL;
        }
        for node in Node::ALL {
            let snapshot = if matches!(args.Reason, ADAPTER_TIMEOUT | ENGINE_TIMEOUT) {
                // These two reasons guarantee PASSIVE_LEVEL and level-zero
                // synchronization. Other reasons must not touch runtime or locks.
                execution(adapter).map(|execution| {
                    execution.with(node, |s| {
                        let (phase, fault, offset) = s.debug_state();
                        Snapshot {
                            pending: s.engine.queue.pending() as u32,
                            retired: s.engine.queue.retired(),
                            epoch: s.engine.queue.epoch(),
                            phase,
                            fault,
                            offset,
                        }
                    })
                })
            } else {
                None
            };
            let bytes = report(args.Reason, node, snapshot);
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                args.pBuffer
                    .cast::<u8>()
                    .add(node.ordinal() as usize * REPORT_BYTES),
                bytes.len(),
            );
        }
        if !args.pExtension.is_null() {
            // A retained fault offset is historical, not a known execution
            // offset in the current DMA. Both optional fields remain absent.
            ptr::write_bytes(args.pExtension, 0, 1);
        }
        THUFUR_SUCCESS
    }
}
