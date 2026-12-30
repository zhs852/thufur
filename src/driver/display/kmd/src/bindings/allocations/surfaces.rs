//! Native definitions retain IDs across eviction and adapter recovery.
use super::*;
use crate::protocol::node::Node;
use crate::{
    bindings::execution::Owner,
    protocol::{registers::*, svga::Command},
};

fn encode(a: &Allocation, out: &mut [u8]) -> Result<usize, NTSTATUS> {
    let mut used = Command::EmptyMob(a.mob.id)
        .encode(out)
        .ok_or(THUFUR_INVALID)?;
    if let Some(surface) = &a.surface {
        let d = surface.definition;
        used += Command::DefineSurface {
            id: surface.id,
            flags: d.flags,
            format: d.format,
            levels: d.levels,
            dimensions: d.dimensions,
            layers: d.layers,
            samples: d.samples,
            buffer_stride: d.buffer_stride,
            sample_pattern: d.sample_pattern,
        }
        .encode(&mut out[used..])
        .ok_or(THUFUR_INVALID)?;
        used += Command::BindSurface {
            id: surface.id,
            mob: a.mob.id,
            pitch: d.pitch,
        }
        .encode(&mut out[used..])
        .ok_or(THUFUR_INVALID)?;
        if surface.placed {
            used += Command::PlaceSurface(surface.id)
                .encode(&mut out[used..])
                .ok_or(THUFUR_INVALID)?;
        }
    }
    Ok(used)
}

/// Defines every allocation that has an owner. A UMD surface gets its owner
/// from its creating open, which defines it in the same packet.
///
/// # Safety
/// Every pointer is retained by the unpublished transaction or Level Three replay.
pub(super) unsafe fn define(
    execution: &Owner,
    allocations: &[*mut Allocation],
    restarting: bool,
) -> Result<(), NTSTATUS> {
    // SAFETY: Metadata is immutable; the caller owns these handles throughout
    // both ordered packets and holds no interrupt state lock across waits.
    unsafe {
        let result = (|| {
            for &p in allocations {
                let a = &*p;
                if (*a.owner.get()).is_none() {
                    continue;
                }
                execution.internal_wait(execution.internal_mode(0, restarting, |out| {
                    let used = encode(a, out)?;
                    Ok(used + sharing::encode_restore(a, &mut out[used..])?)
                })?)?;
            }
            Ok(())
        })();
        if result.is_err() {
            execution.fail_global_objects();
        }
        result
    }
}

pub(super) fn define_owned(
    execution: &Owner,
    a: &Allocation,
    owner: impl FnOnce(&mut [u8]) -> Result<usize, NTSTATUS>,
) -> Result<(), NTSTATUS> {
    let result = (|| {
        execution.internal_wait(execution.internal(0, |out| {
            let used = encode(a, out)?;
            Ok(used + owner(&mut out[used..])?)
        })?)
    })();
    if result.is_err() {
        execution.fail_global_objects();
    }
    result
}

/// # Safety
/// WDDM has quiesced these live handles and the allocation transaction retains them.
pub(super) unsafe fn destroy(execution: &Owner, rows: &[HANDLE]) -> Result<(), NTSTATUS> {
    if execution.with(Node::Render, |s| s.host_state_lost()) {
        return Ok(());
    }
    if !execution.with(Node::Render, |s| s.running()) {
        return Err(THUFUR_BUSY);
    }
    // SAFETY: A surface goes before its MOB, which the device requires, and
    // WDDM has retired every paging operation on these allocations. Both IDs
    // return to their pools only after this packet retires.
    unsafe {
        for chunk in rows.chunks(MAX_DMA_BYTES as usize / 32) {
            let defined = |h: &&HANDLE| (*(*h.cast::<Allocation>()).owner.get()).is_some();
            if !chunk.iter().any(|h| defined(&h)) {
                continue;
            }
            execution.internal_wait(execution.internal(0, |out| {
                let mut used = 0;
                for handle in chunk.iter().filter(defined) {
                    let a = &*handle.cast::<Allocation>();
                    if let Some(surface) = &a.surface {
                        used += Command::DestroySurface(surface.id)
                            .encode(&mut out[used..])
                            .ok_or(THUFUR_INVALID)?;
                    }
                    used += Command::DestroyMob(a.mob.id)
                        .encode(&mut out[used..])
                        .ok_or(THUFUR_INVALID)?;
                }
                Ok(used)
            })?)?;
        }
        Ok(())
    }
}

/// # Safety
/// RestartFromTimeout excludes normal DDIs at WDDM synchronization Level Three.
pub(in crate::bindings) unsafe fn restore(execution: &Owner) -> Result<(), NTSTATUS> {
    // SAFETY: The surviving allocation registry cannot change during replay;
    // each iteration performs only bounded state reads under the spin lock.
    unsafe {
        let mut p = execution.with(Node::Render, |s| s.shared.allocations);
        while !p.is_null() {
            define(execution, core::slice::from_ref(&p), true)?;
            p = *(*p).next.get();
        }
        Ok(())
    }
}

/// # Safety
/// Power transition admission excludes every allocation/sharing mutation.
/// Native OTable import already recreated the objects with their saved backing.
pub(in crate::bindings) unsafe fn restore_permissions(execution: &Owner) -> Result<(), NTSTATUS> {
    // SAFETY: The quiescent allocation registry owns these handles until D0.
    unsafe {
        let mut p = execution.with(Node::Render, |s| s.shared.allocations);
        while !p.is_null() {
            if (*(*p).owner.get()).is_some() {
                execution.internal_wait(
                    execution.internal_mode(0, true, |out| sharing::encode_restore(&*p, out))?,
                )?;
            }
            p = *(*p).next.get();
        }
        Ok(())
    }
}
