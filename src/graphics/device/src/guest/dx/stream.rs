use crate::guest::wire::*;
use crate::{backend::Handle, base::*};
use std::ptr;
use thufur_svga::queries;
use thufur_svga::slots;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const SO_BINDABLE: u32 = 1 << 26;
const TARGETS: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct Cursor {
    mask: u32,
    exists: u32,
    targets: [CursorTarget; TARGETS],
    counts: [u8; 64],
}

#[repr(C)]
#[derive(Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct CursorTarget {
    length: u32,
    offset: u32,
    cursor: u64,
}

impl Wire for Cursor {}
impl Wire for CursorTarget {}
const _: () = assert!(size_of::<Cursor>() == 136 && size_of::<CursorTarget>() == 16);

impl State {
    pub fn stream_sync(&mut self) -> bool {
        if self.stream_pending {
            if !self.stream().sync() {
                return false;
            }
            // A residency callback can retire older GPU work while the parked
            // draw still has input reads or SO writes left to encode.
            if !self.draw_pending {
                self.stream_pending = false;
                self.stream_written = false;
                self.stream_generation += 1;
            }
        }
        true
    }

    /// The native driver's dynamic buffers, its constant ring among them:
    /// the CPU writes only bytes no reader still uses (`WRITE_NO_OVERWRITE`,
    /// a version renamed for `WRITE_DISCARD`, a fresh ring slice) and the GPU
    /// never writes them, so their updates need no order with GPU work.
    pub fn surface_dynamic(&mut self, slot: u32) -> bool {
        let surface = self.surface(slot);
        let dynamic =
            surface.format == SVGA3D_BUFFER && surface.flags & SVGA3D_SURFACE_HINT_DYNAMIC != 0;
        dynamic && self.extension_enabled()
    }

    /// CPU-only buffers and unused renamed versions cannot alias GPU fetches.
    /// Other resources keep the established global stream synchronization.
    pub fn stream_surface_sync(&mut self, slot: u32) -> bool {
        if slot >= self.surface_capacity() || !self.surface(slot).defined {
            return false;
        }
        let surface = self.surface(slot);
        (surface.format == SVGA3D_BUFFER && surface.stream_user <= self.stream_generation)
            || self.surface_dynamic(slot)
            || self.stream_sync()
    }

    /// CPU reads can overlap GPU input fetches; CPU writes still wait for
    /// both input readers and stream-output writers through `stream_sync`.
    pub fn stream_read_sync(&mut self) -> bool {
        !self.stream_written || self.stream_sync()
    }

    /// Every GPU user takes a buffer through `stream_buffer`, so a
    /// CPU read of one buffer waits only while the open batch may still write
    /// it.
    pub fn stream_surface_read_sync(&mut self, slot: u32) -> bool {
        self.surface(slot).stream_user <= self.stream_generation
            || self.surface_dynamic(slot)
            || self.stream_read_sync()
    }

    pub fn dx_stream_cursor(&mut self, cid: u32) -> R<Handle> {
        let stream = self.dx(cid).stream;
        if !stream.is_null() {
            return Ok(stream);
        }
        let Some(cursor) = self.stream().context(&queries::StreamState::zeroed()) else {
            return Err(c"DX stream-output context allocation failed");
        };
        self.dx_mut(cid).stream = cursor;
        Ok(cursor)
    }

    pub fn dx_stream_bind(&mut self, cid: u32, w: &[u32]) -> R {
        if w.is_empty() || w.len() > 13 || !(w.len() - 1).is_multiple_of(3) {
            return Err(c"invalid DX stream-output target array");
        }
        // pad0 is unused; the Windows DDI 10 producer leaves it uninitialized.
        let mut ids = [INVALID; TARGETS];
        let mut buffers = [ptr::null_mut(); TARGETS];
        let mut targets = ThufurStreamTargets::zeroed();
        let mut slots = Vec::new();
        for (i, target) in w[1..].chunks(3).enumerate() {
            let [id, offset, bytes] = target[..] else {
                unreachable!()
            };
            ids[i] = id;
            if id == INVALID {
                continue;
            }
            let slot = self.slot_of(id);
            let entry = self.resident::<SurfaceEntry>(id);
            let bindable = entry.is_some_and(|entry| entry.flags & SO_BINDABLE != 0);
            let slot = slot.filter(|&slot| self.buffer(slot).is_some() && bindable);
            let Some(slot) = slot else {
                return Err(c"DX stream-output target requires an SO-bindable buffer");
            };
            let end = thufur_svga::stream::target_end(self.surface(slot).width, offset, bytes)?;
            targets.mask |= 1 << i;
            targets.lengths[i] = end;
            targets.offsets[i] = offset;
            slots.push((i, slot));
        }
        for (i, slot) in slots {
            self.stream_ready(slot)?;
            buffers[i] = self.buffer(slot).native();
        }
        self.dx_stream_cursor_bind(cid, &targets, buffers)?;
        let c = self.dx_mut(cid);
        c.stream_targets = targets;
        c.state.stream_targets = ids;
        Ok(())
    }

    pub fn dx_stream_cursor_bind(
        &mut self,
        cid: u32,
        targets: &ThufurStreamTargets,
        mut buffers: [Handle; TARGETS],
    ) -> R {
        let stream = if targets.mask != 0 {
            self.dx_stream_cursor(cid)?
        } else {
            self.dx(cid).stream
        };
        if !stream.is_null() && !self.stream().bind(stream, targets, &mut buffers) {
            return Err(c"DX stream-output target binding failed");
        }
        Ok(())
    }

    fn stream_cursor_state(&mut self, stream: Handle) -> R<queries::StreamState> {
        let mut state = queries::StreamState::zeroed();
        if self.stream().state(stream, &mut state) {
            Ok(state)
        } else {
            Err(c"DX stream-output context readback failed")
        }
    }

    /// The context's reserved tail owns the native cursor state. These are
    /// bounded guest fields, independent of the trusted migration serializers.
    pub fn dx_stream_export(&mut self, cid: u32) -> R {
        let c = self.dx(cid);
        let (stream, targets) = (c.stream, c.stream_targets);
        let mut cursor = Cursor::empty();
        if !stream.is_null() {
            let state = self.stream_cursor_state(stream)?;
            cursor.mask = targets.mask;
            cursor.exists = 1;
            for (i, target) in cursor.targets.iter_mut().enumerate() {
                let (length, offset) = (targets.lengths[i], targets.offsets[i]);
                *target = CursorTarget {
                    length,
                    offset,
                    cursor: state.cursor[i],
                };
            }
            cursor.counts = state.guest_counts();
        }
        self.dx_mut(cid)
            .state
            .stream_cursor
            .copy_from_slice(cursor.bytes());
        Ok(())
    }

    fn import_target(&mut self, id: u32, target: &CursorTarget) -> bool {
        self.surface_lookup(id).is_some_and(|slot| {
            let surface = self.surface(slot);
            surface.format == SVGA3D_BUFFER
                && surface.flags & SO_BINDABLE != 0
                && target.length <= surface.width
                && target.cursor <= surface.width.into()
                && (target.offset == INVALID || target.offset <= target.length)
        })
    }

    pub fn dx_stream_import(&mut self, cid: u32, input: &DxState) -> R {
        let cursor = Cursor::read(&input.stream_cursor);
        let mut targets = ThufurStreamTargets::zeroed();
        targets.mask = cursor.mask;
        let mut state = queries::StreamState::zeroed();
        let exists = cursor.exists;
        if cursor.mask > 15
            || exists > 1
            || !state.set_guest_counts(&cursor.counts)
            || (exists == 0 && !cursor.is_empty())
        {
            return Err(c"DX context import has invalid stream-output state");
        }
        for (i, target) in cursor.targets.iter().enumerate() {
            let id = input.stream_targets[i];
            targets.lengths[i] = target.length;
            targets.offsets[i] = target.offset;
            state.cursor[i] = target.cursor;
            let bound = cursor.mask & 1 << i != 0;
            if bound != (id != INVALID) || target.cursor > u32::MAX.into() || (bound && exists == 0)
            {
                return Err(c"DX context import has inconsistent stream-output bindings");
            }
            if id != INVALID && !self.import_target(id, target) {
                return Err(c"DX context import has an invalid stream-output target range");
            }
        }
        let stream = (exists != 0)
            .then(|| self.stream().context(&state))
            .flatten();
        if exists != 0 && stream.is_none() {
            return Err(c"DX stream-output context import failed");
        }
        let previous = self.dx(cid).stream;
        if !previous.is_null() {
            self.stream().release_context(previous);
        }
        let c = self.dx_mut(cid);
        c.stream = stream.unwrap_or(ptr::null_mut());
        c.stream_targets = targets;
        // Imported totals already belong to the published active-query results.
        if exists != 0 && c.query_counters.is_none() {
            c.query_counters = Some(Default::default());
        }
        if let Some(counters) = &c.query_counters {
            counters.snapshot(Some(&state), None);
        }
        Ok(())
    }

    pub fn dx_stream_save(&mut self, f: &mut Stream) -> Io {
        let buffers: Vec<_> = (0..self.surface_capacity())
            .filter_map(|slot| Some((*self.surface(slot), self.buffer(slot).handle()?)))
            // A D3D12 window comes back with its space, its counters in guest
            // memory.
            .filter(|(surface, _)| surface.guest_id < crate::extension::d3d12::PLACED_IDS)
            .collect();
        f.put(buffers.len() as u64, 4);
        for (surface, buffer) in buffers {
            let mut filled = 0;
            if !self.stream().filled(buffer, &mut filled, false) {
                return Err(-libc::EIO);
            }
            f.put(surface.guest_id.into(), 4);
            f.put(filled, 8);
        }
        let contexts: Vec<_> = self
            .dx_ids()
            .into_iter()
            .filter(|&cid| !self.dx(cid).stream.is_null())
            .collect();
        f.put(contexts.len() as u64, 4);
        for cid in contexts {
            let c = self.dx(cid);
            let (stream, targets) = (c.stream, c.stream_targets);
            let state = self.stream_cursor_state(stream).map_err(|_| -libc::EIO)?;
            f.put(cid.into(), 4);
            f.put(targets.mask.into(), 4);
            for i in 0..TARGETS {
                f.put(targets.lengths[i].into(), 4);
                f.put(targets.offsets[i].into(), 4);
                f.put(state.cursor[i], 8);
            }
            let _ = super::queries::counts_state(&mut state.counts(), f);
        }
        f.status()
    }

    fn load_filled(&mut self, f: &mut Stream, seen: &mut [u64]) -> Io {
        let id = f.get32();
        let mut filled = f.get(8);
        let slot = self.slot_of(id).ok_or(-libc::EINVAL)?;
        let surface = *self.surface(slot);
        if !slots::update(seen, self.surface_capacity(), slot, true)
            || (self.buffer(slot).handle().is_some() && !surface.cache)
            || filled > surface.width.into()
            || self.stream_ready(slot).is_err()
            || !self
                .stream()
                .filled(self.buffer(slot).native(), &mut filled, true)
        {
            return Err(-libc::EINVAL);
        }
        Ok(())
    }

    fn load_cursor(&mut self, f: &mut Stream) -> Io {
        let cid = f.get32();
        if !self.dx_exists(cid) || !self.dx(cid).stream.is_null() {
            return Err(-libc::EINVAL);
        }
        let mut targets = ThufurStreamTargets::zeroed();
        targets.mask = f.get32();
        let mut state = queries::StreamState::zeroed();
        if targets.mask > 15 {
            return Err(-libc::EINVAL);
        }
        for i in 0..TARGETS {
            targets.lengths[i] = f.get32();
            targets.offsets[i] = f.get32();
            state.cursor[i] = f.get(8);
            let id = self.dx(cid).state.stream_targets[i];
            if (targets.mask & 1 << i != 0) != (id != INVALID) {
                return Err(-libc::EINVAL);
            }
            let Some(resource) = self.surface_lookup(id) else {
                continue;
            };
            let surface = self.surface(resource);
            if (self.buffer(resource).handle().is_none() && !surface.stream_initialized)
                || targets.lengths[i] > surface.width
                || state.cursor[i] > surface.width.into()
                || (targets.offsets[i] != INVALID && targets.offsets[i] > targets.lengths[i])
            {
                return Err(-libc::EINVAL);
            }
        }
        let mut counts = state.counts();
        if super::queries::counts_state(&mut counts, f).is_err() {
            return f.status();
        }
        state.set_counts(counts);
        let stream = self.stream().context(&state).ok_or(-libc::ENOMEM)?;
        let c = self.dx_mut(cid);
        c.stream = stream;
        c.stream_targets = targets;
        Ok(())
    }

    pub fn dx_stream_load(&mut self, f: &mut Stream) -> Io {
        let count = f.get32();
        if count > self.surface_capacity() {
            return Err(-libc::EINVAL);
        }
        let mut seen = vec![0; self.surface_capacity().div_ceil(64) as usize];
        for _ in 0..count {
            self.load_filled(f, &mut seen)?;
        }
        let count = f.get32();
        let contexts = self.dx_ids().len() as u32;
        if count > contexts {
            return Err(-libc::EINVAL);
        }
        for _ in 0..count {
            self.load_cursor(f)?;
        }
        f.status()
    }
}
