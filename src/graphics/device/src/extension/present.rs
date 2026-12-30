use crate::{base::*, guest::residency::Cohere};
use std::slice;
use thufur_driver_protocol::{
    kernel::{Blt, BltOperation, Pages, Rect, taps},
    registers as ext,
};
use thufur_svga::{
    pixels,
    transfer::{self, Layout},
};

const SLICE: usize = 65536;

#[derive(Default)]
pub struct Blit {
    rectangle: u32,
    row: u32,
    column: u32,
    phase: u32,
    surface: u32,
    image: u64,
    scratch: Vec<u8>,
    staged: bool,
}

fn area(r: Rect) -> ThufurBlitRect {
    ThufurBlitRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

impl State {
    pub fn blit_clear(&mut self, blit: &mut Blit) {
        if !blit.scratch.is_empty() {
            let held = self.cpu_reserve(blit.scratch.len() as u64, 0);
            assert!(held.is_some(), "releasing blit scratch");
            blit.scratch = Vec::new();
            if held == Some(true) {
                self.cpu_finish(true);
            }
        }
        *blit = Blit::default();
    }

    pub fn segment_bytes(&mut self) -> &mut [u8] {
        let e = self.ext();
        // SAFETY: The backend maps the whole segment while it exists.
        unsafe { slice::from_raw_parts_mut(e.cpu, e.bytes as usize) }
    }

    fn system_read(&self, pages: Pages, at: u64, output: &mut [u8]) -> bool {
        let mut done = 0;
        pages.runs(at, output.len() as u64).all(|(address, bytes)| {
            done += bytes;
            self.extension_read_bytes(address, &mut output[done - bytes..done])
        })
    }

    fn system_write(&self, pages: Pages, at: u64, data: &[u8]) -> bool {
        let mut done = 0;
        pages.runs(at, data.len() as u64).all(|(address, bytes)| {
            done += bytes;
            self.extension_write_bytes(address, &data[done - bytes..done])
        })
    }

    pub fn extension_blt(&mut self, data: &[u8], blit: &mut Blit) -> u32 {
        let p = match Blt::decode(data, self.ext().bytes) {
            Ok(p) => p,
            Err(fault) => return fault,
        };
        let [source_pages, destination_pages] = p.pages(data);
        let rect = |i: u32| {
            let at = ext::BLT_HEADER_BYTES + i as usize * ext::BLT_RECT_BYTES;
            Rect::decode(&data[at..at + ext::BLT_RECT_BYTES]).expect("a validated rectangle")
        };
        let (source_pitch, pitch) = (u64::from(p.source_pitch), u64::from(p.destination_pitch));
        let (source_bytes, destination_bytes) =
            (0..p.rectangles)
                .map(rect)
                .fold((0, 0), |(source, destination), r| {
                    (
                        source.max(p.reads(r).bytes(p.source_pitch)),
                        destination.max(r.bytes(p.destination_pitch)),
                    )
                });
        // The bounds are the resident allocation's memory object, not the
        // whole segment, or the guest pages listed; check every rectangle
        // before the first coherence walk or write.
        if source_pages.is_none() && !self.allocation_range(p.source, source_bytes)
            || destination_pages.is_none()
                && !self.allocation_range(p.destination, destination_bytes)
        {
            return ext::FAULT_MEMORY;
        }
        if blit.rectangle == 0 && blit.row == 0 && blit.column == 0 && blit.phase == 0 {
            let readable = |pages: Option<Pages>, write| {
                pages.is_none_or(|pages| {
                    pages
                        .addresses()
                        .all(|address| self.extension_check(address, ext::BLT_SYSTEM_PAGE, write))
                })
            };
            if !readable(source_pages, false) || !readable(destination_pages, true) {
                return ext::FAULT_MEMORY;
            }
            let rects: Vec<Rect> = (0..p.rectangles).map(rect).collect();
            if !p.source_system
                && !p.destination_system
                && self.blt_native(&p, &rects, source_bytes, destination_bytes)
            {
                return 0;
            }
            // The rows below are read from the segment, so the GPU work that
            // wrote them comes first.
            match self.command_publish() {
                Status::Done => {}
                Status::Pending => return u32::MAX,
                Status::Failed(_) => return ext::FAULT_COMMAND,
            }
        }
        let deadline = self.now() + 1_000_000;
        let mut chunk = vec![0; SLICE];
        let mut blended = [Vec::new(), Vec::new()];
        let mut current: Option<(u32, Rect, Rect, bool)> = None;
        let mut steps = 0u32;
        while blit.rectangle < p.rectangles {
            let (r, read, overlap) = match current {
                Some((index, r, read, overlap)) if index == blit.rectangle => (r, read, overlap),
                _ => {
                    let r = rect(blit.rectangle);
                    let (read, overlap) = (p.reads(r), p.overlaps(r));
                    current = Some((blit.rectangle, r, read, overlap));
                    (r, read, overlap)
                }
            };
            let source = u64::from(read.y) * source_pitch + u64::from(read.x) * 4;
            let destination = u64::from(r.y) * pitch + u64::from(r.x) * 4;
            let packed = u64::from(read.width) * 4;
            let row = u64::from(blit.row);
            let column = u64::from(blit.column);
            let (rows, row_bytes) = if blit.phase & 1 == 0 {
                (read.height, packed)
            } else {
                (r.height, u64::from(r.width) * 4)
            };
            let count = (row_bytes - column).min(SLICE as u64) as usize;
            match blit.phase {
                // Finish both coherence walks before copying: realizing the
                // destination may alias source rows outside this box. System
                // pages have no realization.
                // A dirty realized source is read straight into scratch:
                // its rows need not be written back to the segment first.
                0 if blit.row == 0
                    && blit.column == 0
                    && source_pages.is_none()
                    && !overlap
                    && !p.scales()
                    && let Some(scratch) = self.blt_read(&p, read, source_bytes) =>
                {
                    (blit.scratch, blit.staged) = (scratch, true);
                    blit.column = row_bytes as u32;
                    blit.row = rows - 1;
                }
                0 | 1 => {
                    let write = blit.phase == 1;
                    let at = if write {
                        destination_pages
                            .is_none()
                            .then_some(p.destination + destination + row * pitch)
                    } else {
                        source_pages
                            .is_none()
                            .then_some(p.source + source + row * source_pitch)
                    };
                    if let Some(at) = at {
                        let pass = Cohere {
                            offset: at,
                            bytes: row_bytes,
                            invalidate: write,
                            discard: false,
                            deadline,
                        };
                        let fault = self.segment_cohere(&pass, &mut blit.surface, &mut blit.image);
                        if fault != 0 {
                            return fault;
                        }
                        (blit.surface, blit.image) = (0, 0);
                    }
                    blit.column = row_bytes as u32;
                }
                2 => {
                    if blit.scratch.is_empty() {
                        let Some(scratch) = self.blit_scratch(packed * u64::from(read.height))
                        else {
                            return ext::FAULT_MEMORY;
                        };
                        blit.scratch = scratch;
                    }
                    let from = source + row * source_pitch + column;
                    let to = (row * packed + column) as usize;
                    match source_pages {
                        Some(pages) => {
                            let mut scratch = std::mem::take(&mut blit.scratch);
                            let read = self.system_read(pages, from, &mut scratch[to..][..count]);
                            blit.scratch = scratch;
                            if !read {
                                return ext::FAULT_MEMORY;
                            }
                        }
                        None => {
                            let from = (p.source + from) as usize;
                            blit.scratch[to..][..count]
                                .copy_from_slice(&self.segment_bytes()[from..][..count]);
                        }
                    }
                    blit.column += count as u32;
                }
                _ if blit.staged
                    && p.operation == BltOperation::Copy
                    && let Some(pages) = destination_pages =>
                {
                    let at = destination + row * pitch + column;
                    let from = (row * packed + column) as usize;
                    if !self.system_write(pages, at, &blit.scratch[from..][..count]) {
                        return ext::FAULT_MEMORY;
                    }
                    blit.column += count as u32;
                }
                _ => {
                    let chunk = &mut chunk[..count];
                    let source_row = |state: &mut Self, y: u32, output: &mut Vec<u8>| -> bool {
                        let at = u64::from(y - read.y);
                        output.resize(packed as usize, 0);
                        if overlap {
                            output.copy_from_slice(
                                &blit.scratch[(at * packed) as usize..][..packed as usize],
                            );
                            return true;
                        }
                        let at = source + at * source_pitch;
                        match source_pages {
                            Some(pages) => state.system_read(pages, at, output),
                            None => {
                                let at = (p.source + at) as usize;
                                output.copy_from_slice(
                                    &state.segment_bytes()[at..][..packed as usize],
                                );
                                true
                            }
                        }
                    };
                    if p.scales() {
                        let (from, to) = (p.from, p.to);
                        let (above, below, down) =
                            taps(from.y, from.height, to.y, to.height, r.y + blit.row)
                                .next()
                                .expect("a tap for every pixel");
                        let [upper, lower] = &mut blended;
                        if !source_row(self, above, upper) || !source_row(self, below, lower) {
                            return ext::FAULT_MEMORY;
                        }
                        let pixel = |row: &[u8], x: u32| -> [u8; 4] {
                            row[(x - read.x) as usize * 4..][..4].try_into().unwrap()
                        };
                        let across =
                            taps(from.x, from.width, to.x, to.width, r.x + blit.column / 4);
                        for (out, (left, right, along)) in
                            chunk.as_chunks_mut::<4>().0.iter_mut().zip(across)
                        {
                            let rows = [upper.as_slice(), lower.as_slice()]
                                .map(|row| (pixel(row, left), pixel(row, right)));
                            for (channel, out) in out.iter_mut().enumerate() {
                                let [top, bottom] = rows.map(|(left, right)| {
                                    u32::from(left[channel]) * (256 - along)
                                        + u32::from(right[channel]) * along
                                });
                                *out =
                                    ((top * (256 - down) + bottom * down + (1 << 15)) >> 16) as u8;
                            }
                        }
                    } else if overlap || blit.staged {
                        chunk.copy_from_slice(
                            &blit.scratch[(row * packed + column) as usize..][..count],
                        );
                    } else {
                        let at = source + row * source_pitch + column;
                        match source_pages {
                            Some(pages) => {
                                if !self.system_read(pages, at, chunk) {
                                    return ext::FAULT_MEMORY;
                                }
                            }
                            None => chunk.copy_from_slice(
                                &self.segment_bytes()[(p.source + at) as usize..][..count],
                            ),
                        }
                    }
                    if p.operation == BltOperation::SwapRedBlue {
                        chunk
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .for_each(|pixel| pixel.swap(0, 2));
                    }
                    let at = destination + row * pitch + column;
                    match destination_pages {
                        Some(pages) => {
                            if !self.system_write(pages, at, chunk) {
                                return ext::FAULT_MEMORY;
                            }
                        }
                        None => {
                            let at = p.destination + at;
                            self.segment_bytes()[at as usize..][..count].copy_from_slice(chunk);
                            self.segment_dirty(at, count as u64);
                        }
                    }
                    blit.column += count as u32;
                }
            }
            if u64::from(blit.column) == row_bytes {
                (blit.row, blit.column) = (blit.row + 1, 0);
                if blit.row == rows {
                    blit.row = 0;
                    blit.phase += if blit.phase == 1 && !overlap { 2 } else { 1 };
                    if blit.phase == 4 {
                        let next = blit.rectangle + 1;
                        self.blit_clear(blit);
                        blit.rectangle = next;
                    }
                }
            }
            steps += 1;
            if steps.is_multiple_of(16) && self.now() >= deadline {
                return u32::MAX;
            }
        }
        self.blit_clear(blit);
        0
    }

    fn blt_native(&mut self, p: &Blt, rects: &[Rect], source: u64, destination: u64) -> bool {
        let Some((from, source)) = self.blt_side(p.source, source, p.source_pitch) else {
            return false;
        };
        let fits = |r: Rect, layout: &Layout| {
            r.inside(Rect {
                x: 0,
                y: 0,
                width: layout.image_width,
                height: layout.image_height,
            })
        };
        if !rects.iter().all(|&r| fits(p.reads(r), &source)) || !self.surface_resident(from) {
            return false;
        }
        let Some((to, target)) = self.blt_side(p.destination, destination, p.destination_pitch)
        else {
            return self.blt_store(p, rects, from, destination);
        };
        // The backend copies equal formats bit for bit and converts between
        // others by value, which is the same bytes within BGRA and a swap of
        // red and blue between BGRA and RGBA.
        let bgra = |format: u32| matches!(format, SVGA3D_X8R8G8B8 | SVGA3D_A8R8G8B8);
        let formats = (source.format, target.format);
        let same = match p.operation {
            BltOperation::Copy => formats.0 == formats.1 || bgra(formats.0) && bgra(formats.1),
            BltOperation::SwapRedBlue => {
                bgra(formats.0) && formats.1 == SVGA3D_R8G8B8A8_UNORM
                    || formats.0 == SVGA3D_R8G8B8A8_UNORM && bgra(formats.1)
            }
        };
        // A display takes a shown primary's changes from the segment, and
        // the backend scales a whole rectangle, not a part of one.
        if from == to
            || self.display_scans(to)
            || !same
            || !rects.iter().all(|&r| fits(r, &target))
            || p.scales() && (rects != [p.to] || !fits(p.from, &source))
            || !self.surface_resident(to)
        {
            return false;
        }
        for (done, &r) in rects.iter().enumerate() {
            let blit = ThufurBlit {
                source: from,
                target: to,
                src: area(if p.scales() { p.from } else { p.reads(r) }),
                dst: area(r),
                filter: p.scales().into(),
                ..ThufurBlit::zeroed()
            };
            if self.blits().blit(&blit) != 0 {
                // What was copied so far is in the realization: the rows
                // path writes it back before it goes on.
                if done != 0 {
                    self.command_surface_write(to);
                }
                return false;
            }
        }
        if self.surface(to).autogen_filter != 0 {
            self.surface_mut(to).autogen_dirty = true;
        }
        self.command_surface_write(to);
        true
    }

    /// Copies directly into an unbacked segment allocation (e.g. a compositor
    /// redirection bitmap) without CPU readback; the guest only maps it after
    /// retirement, and the device settles the copy before touching those bytes.
    fn blt_store(&mut self, p: &Blt, rects: &[Rect], from: u32, bytes: u64) -> bool {
        let Some(serial) = self.decoding_serial() else {
            return false;
        };
        // A display reads a shown primary's rows from the segment as they
        // change.
        if p.operation != BltOperation::Copy
            || !self.segment_surfaces(p.destination, bytes).is_empty()
            || self.display_shows(p.destination, bytes)
        {
            return false;
        }
        let segment = self.ext().segment;
        self.ext_mut()
            .stores
            .push((p.destination, p.destination + bytes, serial));
        rects.iter().all(|&r| {
            let at = p.destination
                + u64::from(r.y) * u64::from(p.destination_pitch)
                + u64::from(r.x) * 4;
            self.segments().store(
                segment,
                from,
                &area(p.from),
                &area(p.to),
                &area(r),
                at,
                p.destination_pitch,
            ) == 0
        })
    }

    pub fn segment_settle(&mut self, offset: u64, bytes: u64) {
        if self
            .extension
            .as_deref()
            .is_none_or(|e| e.stores.is_empty())
        {
            return;
        }
        let stores = std::mem::take(&mut self.ext_mut().stores);
        let pending: Vec<_> = stores
            .into_iter()
            .filter(|&(_, _, serial)| !self.serial_ready(serial))
            .collect();
        let end = offset.saturating_add(bytes);
        if pending
            .iter()
            .any(|&(first, last, _)| first < end && offset < last)
        {
            self.batch().finish();
            return;
        }
        self.ext_mut().stores = pending;
    }

    fn blt_side(&mut self, offset: u64, bytes: u64, pitch: u32) -> Option<(u32, Layout)> {
        let &[slot] = &self.segment_surfaces(offset, bytes)[..] else {
            return None;
        };
        let surface = *self.surface(slot);
        let layout = self.image_layout(slot, 0, 0)?;
        (surface.defined
            && !surface.realization_missing
            && !surface.paging_invalidated
            && !surface.placed
            && surface.samples <= 1
            && self.mips(slot).is_none()
            && layout.image_depth == 1
            && layout.unit == 4
            && self.gb_first_pitch(slot) == Some(pitch)
            && pixels::mip_native_unit(layout.format) != 0
            && pixels::render_unit(layout.format) != 0
            && pixels::texel_type(layout.format) == 0)
            .then_some((slot, layout))
    }

    fn blt_read(&mut self, p: &Blt, read: Rect, bytes: u64) -> Option<Vec<u8>> {
        let (slot, layout) = self.blt_side(p.source, bytes, p.source_pitch)?;
        let inside = read.inside(Rect {
            x: 0,
            y: 0,
            width: layout.image_width,
            height: layout.image_height,
        });
        if !inside
            || !self.surface(slot).dirty
            || self.command_copy() && !self.command_surface_ready(slot)
        {
            return None;
        }
        let packed = read.width * 4;
        let stride = layout.image_width * 4;
        let mut scratch = self.blit_scratch(u64::from(packed) * u64::from(read.height))?;
        let mut plan = transfer::Plan {
            total: scratch.len() as u64,
            surface_stride: stride,
            peer_stride: packed,
            ..transfer::Plan::zeroed()
        };
        plan.rects[0] = transfer::Rect {
            surface_offset: u64::from(read.y) * u64::from(stride) + u64::from(read.x) * 4,
            row_bytes: packed,
            rows: read.height,
            ..Default::default()
        };
        if self
            .image_regions()
            .transfer_regions(slot, 0, 0, &plan, 1, &mut scratch, false)
        {
            return Some(scratch);
        }
        self.blit_clear(&mut Blit {
            scratch,
            ..Blit::default()
        });
        None
    }

    fn blit_scratch(&mut self, bytes: u64) -> Option<Vec<u8>> {
        let held = self.cpu_reserve(0, bytes)?;
        let scratch = super::super::svga3d::transfers::zeroed_bytes(bytes);
        if held {
            self.cpu_finish(scratch.is_some());
        }
        scratch
    }
}
