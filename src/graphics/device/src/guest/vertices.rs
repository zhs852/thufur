use crate::base::*;
use thufur_svga::vertex::{GuestState, guest_draw, guest_state};

#[derive(Clone, Copy)]
pub enum VertexArray {
    Streams,
    Declarations,
    Divisors,
}

impl VertexArray {
    const ALL: [Self; 3] = [Self::Streams, Self::Declarations, Self::Divisors];

    pub fn unit(self) -> usize {
        match self {
            Self::Streams => 3,
            Self::Declarations => 2,
            Self::Divisors => 1,
        }
    }

    pub fn storage(self, c: &mut Context) -> &mut [u32] {
        match self {
            Self::Streams => c.vertex_streams.as_flattened_mut(),
            Self::Declarations => c.vertex_decls.as_flattened_mut(),
            Self::Divisors => &mut c.vertex_divisors,
        }
    }

    pub fn store(self, c: &mut Context, w: &[u32]) {
        let count = w[1] as usize * self.unit();
        let storage = self.storage(c);
        storage.fill(0);
        storage[..count].copy_from_slice(&w[2..][..count]);
        c.vertex_counts[self as usize] = w[1];
    }

    pub fn words(self, cid: u32, plan: &GuestState) -> Vec<u32> {
        let source = match self {
            Self::Streams => plan.streams.as_flattened(),
            Self::Declarations => plan.declarations.as_flattened(),
            Self::Divisors => &plan.divisors[..],
        };
        let count = plan.counts[self as usize];
        let mut words = vec![cid, count];
        words.extend_from_slice(&source[..count as usize * self.unit()]);
        words
    }

    pub fn all() -> [Self; 3] {
        Self::ALL
    }
}

impl State {
    pub fn vertex_state_check(&mut self, array: VertexArray, w: &[u32]) -> R {
        guest_state(array as u32, w)?;
        if let VertexArray::Streams = array {
            for entry in w[2..][..w[1] as usize * 3].chunks(3) {
                if entry[0] != u32::MAX {
                    let slot = self.surface_slot(entry[0]).unwrap_or(u32::MAX);
                    if slot == u32::MAX
                        || !self.buffer(slot).is_some()
                        || entry[2] > self.surface(slot).width
                    {
                        return Err(c"vertex stream buffer or offset is unavailable");
                    }
                }
            }
        }
        Ok(())
    }

    fn vertex_draw(&mut self, slot: u32, cmd: u32, w: &[u32]) -> R {
        let c = self.context(slot);
        let state = GuestState {
            counts: c.vertex_counts,
            streams: c.vertex_streams,
            declarations: c.vertex_decls,
            divisors: c.vertex_divisors,
        };
        let mut draw = guest_draw(&state, cmd == SVGA_3D_CMD_DRAW_INDEXED, w)?;
        let errors = self.stat_errors;
        let primitives = SVGA_3D_CMD_DRAW_PRIMITIVES;
        self.raster_words(
            primitives,
            &mut draw.words[..draw.count as usize],
            draw.first,
        );
        if errors == self.stat_errors {
            Ok(())
        } else {
            Err(c"guest-backed draw failed")
        }
    }

    pub fn gb_vertex_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let slot = w
            .first()
            .and_then(|&cid| self.context_slot(cid, ContextKind::Legacy, false));
        let Some(slot) = slot.filter(|_| self.gb_context_defined(w[0])) else {
            return Err(c"guest-backed vertex context is not defined");
        };
        if cmd <= SVGA_3D_CMD_SET_VERTEX_DIVISORS {
            let kind = cmd - SVGA_3D_CMD_SET_VERTEX_STREAMS;
            let array = VertexArray::ALL[kind as usize];
            let result = self.vertex_state_check(array, w);
            let c = self.context_mut(slot);
            match result {
                Ok(()) => {
                    array.store(c, w);
                    c.vertex_errors &= !(1 << kind);
                }
                Err(_) => c.vertex_errors |= 1 << kind,
            }
            return result;
        }
        let result = self.vertex_draw(slot, cmd, w);
        let c = self.context_mut(slot);
        if result.is_err() && c.query_active {
            c.query_failed = true;
        }
        result
    }
}
