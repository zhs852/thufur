use super::{CONTEXTS, Context, DISPLAYS, Display, ENGINES, Mapping, Node, interrupts};
use crate::base::*;
use std::{ffi::CStr, sync::Arc};
use thufur_driver_protocol::{display::Mode, registers as ext};

impl Field for Node {
    fn transfer(&mut self, f: &mut Stream) {
        f.field(&mut self.result);
        f.field(&mut self.args);
        for value in [
            &mut self.ring_base,
            &mut self.fence_base,
            &mut self.record_base,
            &mut self.accepted,
            &mut self.completed,
        ] {
            f.field(value);
        }
        let words = [
            &mut self.ring_entries,
            &mut self.ring_head,
            &mut self.ring_tail,
            &mut self.record_entries,
            &mut self.record_head,
            &mut self.record_tail,
            &mut self.preempt_id,
        ];
        for value in words {
            f.field(value);
        }
        f.field(&mut self.preempt);
    }
}

impl Field for Context {
    fn transfer(&mut self, f: &mut Stream) {
        f.field(&mut self.root);
        f.field(&mut self.space);
        f.field(&mut self.node);
        f.field(&mut self.defined);
        f.field(&mut self.stopped);
    }
}

fn source_state(f: &mut Stream, d: &mut Display) -> Io {
    for value in [
        &mut d.preferred,
        &mut d.mode,
        &mut d.pitch,
        &mut d.pending,
        &mut d.effective,
    ] {
        f.field(value);
    }
    f.field(&mut d.visible);
    f.field(&mut d.frozen);
    f.status()
}

impl State {
    fn mappings_save(&self, f: &mut Stream) -> Io {
        let mappings = &self.ext().mappings;
        f.put(mappings.len() as u64, 4);
        for m in mappings {
            f.put(m.space.into(), 4);
            f.put(m.flags.into(), 4);
            f.put(m.va, 8);
            f.put(m.offset, 8);
        }
        f.status()
    }

    fn mappings_load(&mut self, f: &mut Stream) -> Io {
        let count = f.get32();
        if count > ext::MAX_MAPPINGS {
            return Err(-libc::EINVAL);
        }
        let e = self.ext_mut();
        e.mappings.clear();
        for _ in 0..count {
            let (space, flags) = (f.get32(), f.get32());
            let m = Mapping {
                space,
                flags,
                va: f.get(8),
                offset: f.get(8),
            };
            let ordered = e
                .mappings
                .last()
                .is_none_or(|previous| (previous.space, previous.va) < (m.space, m.va));
            let page = ext::PAGE_BYTES - 1;
            if m.space >= CONTEXTS as u32
                || m.flags == 0
                || m.flags & !3 != 0
                || (m.va | m.offset) & page != 0
                || m.va > u64::MAX - ext::PAGE_BYTES
                || m.offset >= e.bytes
                || !ordered
            {
                return Err(-libc::EINVAL);
            }
            e.mappings.push(m);
        }
        f.status()
    }

    fn extension_valid(&mut self) -> bool {
        let e = self.ext();
        let negotiated = e.negotiated;
        if e.segment.is_null()
            || e.cursor_result > ext::RESULT_INVALID
            || negotiated && (!e.objects_loaded || !e.display_loaded)
        {
            return false;
        }
        if negotiated && !self.extension_channels() {
            return false;
        }
        for node in 0..ENGINES {
            let n = self.ext().nodes[node];
            let causes = self.interrupts().with(|c| c.status[node] | c.mask[node]);
            if n.completed > n.accepted
                || causes & !interrupts::sources(node) != 0
                || n.ring_tail.wrapping_sub(n.ring_head) > n.ring_entries
                || n.record_tail.wrapping_sub(n.record_head) > n.record_entries
                || n.preempt
                || negotiated
                    && (n.ring_head != n.ring_tail || !self.extension_fence(node, n.completed))
            {
                return false;
            }
        }
        let e = self.ext();
        e.contexts.iter().all(|c| {
            c.space < CONTEXTS as u32
                && c.node < ENGINES as u32
                && c.root & (ext::PAGE_BYTES - 1) == 0
                && c.root < e.bytes
                && (c.defined || c.space == 0 && c.root == 0 && !c.stopped && c.node == 0)
        })
    }

    pub fn extension_state(&mut self, f: &mut Stream) -> Io {
        if f.loading() {
            self.extension_objects_clear();
            self.ext_mut()
                .contexts
                .iter_mut()
                .for_each(|c| c.process = 0);
        }
        let e = self.ext_mut();
        f.field(&mut e.negotiated);
        f.field(&mut e.cursor_result);
        for node in &mut e.nodes {
            f.field(node);
        }
        let interrupts = Arc::clone(self.interrupts());
        interrupts.with(|c| {
            for node in 0..ENGINES {
                f.field(&mut c.status[node]);
                f.field(&mut c.mask[node]);
            }
        });
        let e = self.ext_mut();
        if f.loading() {
            let tails = e.nodes.map(|n| n.record_tail);
            interrupts.with(|c| c.tails = tails);
        }
        f.field(&mut e.powered);
        for c in &mut e.contexts {
            f.field(c);
        }
        f.status()?;
        if f.loading() {
            self.mappings_load(f)
        } else {
            self.mappings_save(f)
        }?;
        if self.ext().negotiated {
            if f.loading() {
                self.display_load(f)
            } else {
                self.display_save(f)
            }?;
            if f.loading() {
                self.d3d12_load(f)
            } else {
                self.d3d12_save(f)
            }?;
            if f.loading() {
                self.objects_load(f)
            } else {
                self.objects_save(f)
            }?;
        }
        if f.loading() && !self.extension_valid() {
            return Err(-libc::EINVAL);
        }
        Ok(())
    }

    fn display_save(&mut self, f: &mut Stream) -> Io {
        let count = self.display_count as usize;
        let e = self.ext();
        f.put(count as u64, 4);
        f.put(e.vsync_mask.into(), 4);
        f.put(e.system_display.into(), 1);
        f.put(e.system_source.into(), 4);
        let blanked = e.displays[..count]
            .iter()
            .enumerate()
            .fold(0, |mask, (i, d)| mask | u64::from(d.blanked) << i);
        f.put(blanked, 4);
        for head in 0..count {
            source_state(f, &mut self.ext_mut().displays[head])?;
            if !self.scanout_sync(head) {
                return Err(-libc::EIO);
            }
            f.write(&self.ext().displays[head].pixels);
        }
        f.status()
    }

    fn display_load(&mut self, f: &mut Stream) -> Io {
        let (count, mask) = (f.get32(), f.get32());
        let (system, source, blanked) = (f.get(1), f.get32(), f.get32());
        let segment = self.ext().bytes;
        if !self.ext().negotiated
            || count != self.display_count
            || mask >> count != 0
            || system > 1
            || source >= count
            || blanked >> count != 0
        {
            return Err(-libc::EINVAL);
        }
        let budget = self.graphics_bytes();
        let mut staged: [Display; DISPLAYS] = Default::default();
        let mut total = 0;
        for (i, d) in staged[..count as usize].iter_mut().enumerate() {
            d.blanked = blanked >> i & 1 != 0;
            source_state(f, d)?;
            let bytes = u64::from(d.width()) * u64::from(d.height()) * 4;
            let mode_bytes = |mode: u64, pitch: u64, segment: u64| {
                Mode::decode(mode)
                    .and_then(|m| m.bytes(pitch, segment))
                    .unwrap_or(0)
            };
            let preferred_pitch = ((d.preferred & 0xffff) * 4 + 255) & !255;
            let primary = Mode::decode(d.mode)
                .is_some_and(|m| m.primary(d.pitch, d.effective & !0xffff, segment));
            let held = bytes * (1 + u64::from(d.blanked));
            if d.preferred != 0 && mode_bytes(d.preferred, preferred_pitch, u64::MAX) == 0
                || d.mode != 0 && mode_bytes(d.mode, d.pitch, segment) == 0
                || d.mode == 0 && (d.pitch != 0 || d.pending != 0 || d.visible)
                || d.visible && !primary
                || !d.visible && d.effective >> 16 != 0
                || total > budget
                || !thufur_svga::resource_fits(budget - total, self.resource_bytes, 0, held)
            {
                return Err(-libc::EINVAL);
            }
            total += held;
            if bytes != 0 {
                let zeroed = crate::svga3d::transfers::zeroed_bytes;
                d.pixels = zeroed(bytes).ok_or(-libc::ENOMEM)?;
                if d.blanked {
                    d.black = zeroed(bytes).ok_or(-libc::ENOMEM)?;
                }
                f.read(&mut d.pixels);
            }
        }
        f.status()?;
        if total != 0 && !self.residency().display_prepare() {
            return Err(-libc::ENOMEM);
        }
        self.cpu_replace(0, total, c"", |_| Ok::<_, &CStr>(()))
            .map_err(|_| -libc::ENOMEM)?;
        let e = self.ext_mut();
        e.displays = staged;
        (
            e.vsync_mask,
            e.system_display,
            e.system_source,
            e.display_loaded,
        ) = (mask, system == 1, source, true);
        self.extension_display_start();
        Ok(())
    }
}
