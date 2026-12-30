use super::{COPY, Mapping};
use crate::{base::*, guest::residency::Cohere};
use thufur_driver_protocol::{paging::Paging as Packet, registers as ext};

const PAGE: u64 = 4096;

#[derive(Clone, Copy, Default)]
pub struct Paging {
    pub offset: u32,
    surface: u32,
    progress: u64,
    image: u64,
    validated: bool,
    source_ready: bool,
}

fn pages(data: &[u8], index: u64) -> u64 {
    let at = thufur_driver_protocol::paging::HEADER_BYTES + index as usize * 8;
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

/// The status of a step: a fault, or `u32::MAX` to continue next slice.
type Step = Result<(), u32>;

const CONTINUE: u32 = u32::MAX;

fn gpu_status(result: i32) -> Step {
    match result {
        0 => Ok(()),
        result if result > 0 => Err(CONTINUE),
        _ => Err(ext::FAULT_GPU),
    }
}

impl State {
    fn update_mappings(&mut self, p: &Packet, data: &[u8]) -> bool {
        let mappings = &mut self.ext_mut().mappings;
        let bound = |va: u64| mappings.partition_point(|m| (m.space, m.va) < (p.id, va));
        let (first, last) = (bound(p.offset), bound(p.offset + p.bytes));
        if mappings.len() - (last - first) + p.pages as usize > ext::MAX_MAPPINGS as usize {
            return false;
        }
        let offsets: Vec<_> = (0..u64::from(p.pages)).map(|i| pages(data, i)).collect();
        let bound = offsets.iter().enumerate().map(|(i, &offset)| Mapping {
            va: p.offset + i as u64 * ext::PAGE_BYTES,
            offset,
            space: p.id,
            flags: p.flags,
        });
        mappings.splice(first..last, bound);
        match self.d3d12_mappings(p.id, p.offset, p.bytes, &offsets) {
            Ok(()) => true,
            Err(reason) => {
                self.command_error(ext::PAGING_UPDATE_PAGE_TABLE, 0, reason);
                false
            }
        }
    }

    /// Whether a system copy's source and target page lists are mapped and
    /// never alias across lists. Lists may be unordered and repeat pages.
    fn copy_system_valid(&self, p: &Packet, data: &[u8]) -> bool {
        let count = u64::from(p.pages / 2);
        let identity = |i: u64| self.page_identity(pages(data, i), i >= count);
        let Some(mut sources) = (0..count).map(identity).collect::<Option<Vec<_>>>() else {
            return false;
        };
        let Some(targets) = (count..u64::from(p.pages))
            .map(identity)
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        sources.sort_unstable();
        !targets[..count as usize]
            .iter()
            .any(|target| sources.binary_search(target).is_ok())
    }

    fn copy_page(&self, from: u64, to: u64) -> Step {
        let mut page = [0; PAGE as usize];
        if self.extension_read_bytes(from, &mut page) && self.extension_write_bytes(to, &page) {
            Ok(())
        } else {
            Err(ext::FAULT_MEMORY)
        }
    }

    fn paging_cohere(
        &mut self,
        offset: u64,
        bytes: u64,
        invalidate: bool,
        discard: bool,
        state: &mut Paging,
        deadline: i64,
    ) -> Step {
        let pass = Cohere {
            offset,
            bytes,
            invalidate,
            discard,
            deadline,
        };
        match self.segment_cohere(&pass, &mut state.surface, &mut state.image) {
            0 => Ok(()),
            reason => Err(reason),
        }
    }

    fn paging_copy(
        &mut self,
        node: usize,
        p: &Packet,
        data: &[u8],
        segment: u64,
        state: &mut Paging,
        deadline: i64,
    ) -> Step {
        let system = p.flags != 0;
        let source = if system { 0 } else { pages(data, 0) };
        if !state.validated {
            let valid = if system {
                self.copy_system_valid(p, data)
            } else {
                self.extension_check(segment + source, p.bytes, false)
                    && self.extension_check(segment + p.offset, p.bytes, true)
            };
            if !valid {
                return Err(ext::FAULT_MEMORY);
            }
            state.validated = true;
        }
        if !system && state.progress == 0 {
            if !state.source_ready {
                self.paging_cohere(source, p.bytes, false, false, state, deadline)?;
                (state.source_ready, state.surface, state.image) = (true, 0, 0);
            }
            self.paging_cohere(p.offset, p.bytes, true, true, state, deadline)?;
        }
        if node == COPY && !system {
            let (completion, e) = (self.commands().nodes[node].completion, self.ext());
            return gpu_status(
                self.copies()
                    .copy(completion, e.segment, source, p.offset, p.bytes),
            );
        }
        let half = u64::from(p.pages / 2);
        for at in (state.progress..p.bytes).step_by(PAGE as usize) {
            let (from, to) = if system {
                (pages(data, at / PAGE), pages(data, half + at / PAGE))
            } else {
                (segment + source + at, segment + p.offset + at)
            };
            self.copy_page(from, to)?;
            state.progress = at + PAGE;
            if self.now() >= deadline {
                return Err(CONTINUE);
            }
        }
        Ok(())
    }

    fn paging_transfer(
        &mut self,
        p: &Packet,
        data: &[u8],
        segment: u64,
        state: &mut Paging,
        deadline: i64,
    ) -> Step {
        let readback = p.flags != 0;
        if !state.validated {
            let pages_valid = (0..u64::from(p.pages))
                .all(|i| self.extension_check(pages(data, i), PAGE, readback));
            if !self.extension_check(segment + p.offset, p.bytes, !readback) || !pages_valid {
                return Err(ext::FAULT_MEMORY);
            }
            state.validated = true;
        }
        if state.progress == 0 {
            if readback {
                match self.dx_queries_cohere(p.offset, p.bytes) {
                    0 => {}
                    reason => return Err(reason),
                }
            }
            self.paging_cohere(p.offset, p.bytes, !readback, !readback, state, deadline)?;
        }
        for i in state.progress..u64::from(p.pages) {
            let (system, mapped) = (pages(data, i), segment + p.offset + i * PAGE);
            if readback {
                self.copy_page(mapped, system)
            } else {
                self.copy_page(system, mapped)
            }?;
            state.progress = i + 1;
            if self.now() >= deadline {
                return Err(CONTINUE);
            }
        }
        Ok(())
    }

    fn paging_fill(
        &mut self,
        node: usize,
        p: &Packet,
        segment: u64,
        state: &mut Paging,
        deadline: i64,
    ) -> Step {
        if !state.validated && !self.extension_check(segment + p.offset, p.bytes, true) {
            return Err(ext::FAULT_MEMORY);
        }
        state.validated = true;
        if state.progress == 0 {
            self.paging_cohere(p.offset, p.bytes, true, true, state, deadline)?;
        }
        if node == COPY {
            let (completion, e) = (self.commands().nodes[node].completion, self.ext());
            return gpu_status(
                self.copies()
                    .fill_segment(completion, e.segment, p.offset, p.bytes, p.id),
            );
        }
        let page: Vec<u8> = p.id.to_le_bytes().repeat(PAGE as usize / 4);
        for at in (state.progress..p.bytes).step_by(PAGE as usize) {
            let bytes = (p.bytes - at).min(PAGE) as usize;
            if !self.extension_write_bytes(segment + p.offset + at, &page[..bytes]) {
                return Err(ext::FAULT_MEMORY);
            }
            state.progress = at + bytes as u64;
            if self.now() >= deadline {
                return Err(CONTINUE);
            }
        }
        Ok(())
    }

    fn paging_packet(
        &mut self,
        node: usize,
        p: &Packet,
        data: &[u8],
        segment: u64,
        state: &mut Paging,
        deadline: i64,
    ) -> Step {
        let gpu = p.command == ext::PAGING_FILL || p.command == ext::PAGING_COPY && p.flags == 0;
        // Direct or empty memory-object mappings read no page-table bytes:
        // keep metadata ordered without draining each preceding GPU store.
        // Coherence still handles old dirty images, and the packet's fence
        // waits for every GPU write.
        let metadata = matches!(
            p.command,
            ext::PAGING_UPDATE_PAGE_TABLE | ext::PAGING_FLUSH_TLB
        ) || p.command == ext::PAGING_REMAP_MOB && matches!(p.flags, 3 | 7);
        if node == COPY && !gpu && !metadata {
            let completion = self.commands().nodes[node].completion;
            gpu_status(self.copies().poll(completion))?;
        }
        match p.command {
            ext::PAGING_TRANSFER => self.paging_transfer(p, data, segment, state, deadline),
            ext::PAGING_COPY => self.paging_copy(node, p, data, segment, state, deadline),
            ext::PAGING_FILL => self.paging_fill(node, p, segment, state, deadline),
            ext::PAGING_UPDATE_PAGE_TABLE => self
                .update_mappings(p, data)
                .then_some(())
                .ok_or(ext::FAULT_MEMORY),
            ext::PAGING_REMAP_MOB => {
                if node == COPY {
                    match self.mob_cohere(p.id, &mut state.surface, &mut state.image, deadline) {
                        0 => {}
                        reason => return Err(reason),
                    }
                }
                let bytes = u32::try_from(p.bytes).map_err(|_| ext::FAULT_MEMORY)?;
                self.segment_mob(p.id, p.flags, p.offset, bytes)
                    .map_err(|_| ext::FAULT_MEMORY)
            }
            ext::PAGING_DISCARD => {
                self.paging_cohere(p.offset, p.bytes, true, true, state, deadline)
            }
            // FLUSH_TLB needs nothing while mappings are authoritative CPU
            // state.
            _ => Ok(()),
        }
    }

    fn paging_run(&mut self, node: usize, data: &[u8], state: &mut Paging) -> Step {
        let segment = self.segment_address();
        let deadline = self.now() + 2 * i64::from(THUFUR_MS);
        while (state.offset as usize) < data.len() {
            let packet = &data[state.offset as usize..];
            let p = Packet::decode(packet, self.ext().bytes)?;
            self.paging_packet(node, &p, packet, segment, state, deadline)?;
            *state = Paging {
                offset: state.offset + p.packet_bytes,
                ..Paging::default()
            };
            if (state.offset as usize) < data.len() && self.now() >= deadline {
                return Err(CONTINUE);
            }
        }
        Ok(())
    }

    pub fn extension_paging(&mut self, node: usize, data: &[u8], state: &mut Paging) -> u32 {
        let fault = |step: Step| step.err().unwrap_or(0);
        if node == COPY {
            assert_eq!(self.readback_source, Readback::None);
            self.readback_source = Readback::Copy;
            let result = self.paging_run(node, data, state);
            self.readback_source = Readback::None;
            return fault(result);
        }
        if !self.residency_scope(true) {
            return ext::FAULT_MEMORY;
        }
        let result = self.paging_run(node, data, state);
        if self.residency_scope(false) {
            fault(result)
        } else {
            ext::FAULT_MEMORY
        }
    }

    /// Marks what retired GPU paging wrote: GPU writes bypass the guest's
    /// memory hooks, so the dirty ranges publish before fences or displays
    /// observe them.
    pub fn extension_paging_dirty(&mut self, data: &[u8]) -> bool {
        let mut offset = 0;
        while offset < data.len() {
            let Ok(p) = Packet::decode(&data[offset..], self.ext().bytes) else {
                return false;
            };
            if p.command == ext::PAGING_FILL || p.command == ext::PAGING_COPY && p.flags == 0 {
                self.segment_dirty(p.offset, p.bytes);
            }
            offset += p.packet_bytes as usize;
        }
        true
    }
}
