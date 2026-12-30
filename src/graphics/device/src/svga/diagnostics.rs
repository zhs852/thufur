use crate::{base::*, report, svga3d::commands::diagnostic_shader};
use std::{fmt::Write, sync::atomic::Ordering};

const WINDOW: usize = 16;

/// `value` as C's `%#x` prints it: zero bare.
fn hex(value: u64) -> String {
    if value == 0 {
        "0".into()
    } else {
        format!("{value:#x}")
    }
}

fn hex_words(words: impl Iterator<Item = u32>) -> String {
    words
        .map(|word| format!("{word:08x}"))
        .collect::<Vec<_>>()
        .join(",")
}

impl State {
    fn fifo_at(&self, start: u32, index: u32) -> u32 {
        let span = self.fifo_max.wrapping_sub(self.fifo_min);
        let at = start
            .wrapping_sub(self.fifo_min)
            .wrapping_add(index.wrapping_mul(4));
        let offset = self
            .fifo_min
            .wrapping_add(at.checked_rem(span).unwrap_or(0));
        self.fifo_register(offset >> 2).load(Ordering::Relaxed)
    }

    pub fn diagnostic_record(&mut self, offset: u32, words: u32, now: i64) {
        let slot = self.diagnostic_next as usize;
        self.diagnostic_reason.clear();
        self.diagnostic_command_valid = true;
        let mut data = [0; WINDOW];
        for (i, word) in data.iter_mut().take(words as usize).enumerate() {
            *word = self.fifo_at(offset, i as u32);
        }
        let time_ms = now / i64::from(THUFUR_MS);
        self.diagnostic[slot] = Diagnostic {
            offset,
            words,
            data,
            time_ms,
        };
        let ring = self.diagnostic.len() as u32;
        self.diagnostic_next = (slot as u32 + 1) % ring;
        self.diagnostic_count = (self.diagnostic_count + 1).min(ring);
    }

    fn diagnostic_declarations(&self, start: u32, words: u32) -> Option<u32> {
        let declarations = self.fifo_at(start, 3);
        (declarations <= THUFUR_ATTRIBUTES && declarations <= (words - 5) / 9)
            .then_some(declarations)
    }

    pub fn diagnostic_error(&mut self) {
        let ring = self.diagnostic.len() as u32;
        let recent = self.diagnostic[((self.diagnostic_next + ring - 1) % ring) as usize];
        let start = recent.offset;
        let cmd = if self.diagnostic_count != 0 {
            recent.data[0]
        } else {
            u32::MAX
        };
        let (mut words, mut cid, mut complete) = (0, u32::MAX, false);
        if self.diagnostic_command_valid && self.diagnostic_count != 0 {
            let available = recent.words;
            let span = self.fifo_max.wrapping_sub(self.fifo_min);
            let queued = self
                .fifo_stop
                .wrapping_add(span)
                .wrapping_sub(start)
                .checked_rem(span)
                .unwrap_or(0)
                / 4;
            if (SVGA_3D_CMD_BASE..SVGA_3D_CMD_FUTURE_MAX).contains(&cmd) && available >= 2 {
                let bytes = recent.data[1];
                let requested = 2 + u64::from(bytes).div_ceil(4);
                words = requested.min(available.into()) as u32;
                complete = requested <= available.into() && bytes & 3 == 0;
                if words > 2 {
                    cid = self.fifo_at(start, 2);
                }
            } else {
                words = queued.min(available);
                complete = words != 0;
            }
        }
        if (SVGA_3D_CMD_DX_DRAW..=SVGA_3D_CMD_DX_DRAW_AUTO).contains(&cmd)
            && self.command_active
            && self.command_dx_context != u32::MAX
        {
            cid = self.command_dx_context;
        }
        let draw = cmd == SVGA_3D_CMD_DRAW_PRIMITIVES && words >= 5;
        let reason = crc32c(0, self.diagnostic_reason.as_bytes());
        let mut hash = crc32c(reason, &cid.to_ne_bytes());
        if draw {
            hash = crc32c(hash, &self.fifo_at(start, 3).to_ne_bytes());
            for i in 0..self.diagnostic_declarations(start, words).unwrap_or(0) {
                // Leave out the declaration's surface and offset.
                for j in [0, 1, 2, 3, 6] {
                    hash = crc32c(hash, &self.fifo_at(start, 5 + i * 9 + j).to_ne_bytes());
                }
            }
        }
        if cmd != SVGA_3D_CMD_DRAW_PRIMITIVES {
            for i in 0..words {
                hash = crc32c(hash, &self.fifo_at(start, i).to_ne_bytes());
            }
        }
        let slot = self.diagnostic_context_slot(cid);
        if let Some(slot) = slot {
            let bound = self.context(slot).bound;
            for (stage, &shader) in bound.iter().enumerate().filter(|&(_, &shader)| shader != 0) {
                if let Some(tokens) = self.shader_tokens(stage as u32, u32::from(shader) - 1) {
                    hash = crc32c(hash, tokens);
                }
            }
        }
        let key = u64::from(cmd) << 32 | u64::from(hash);
        let seen = self.diagnostic_seen.len() as u32;
        if self.diagnostic_seen[..self.diagnostic_seen_count.min(seen) as usize].contains(&key) {
            return;
        }
        self.diagnostic_seen[(self.diagnostic_seen_count % seen) as usize] = key;
        self.diagnostic_seen_count = self.diagnostic_seen_count.wrapping_add(1);

        let mut detail = format!("diagnostic {key:016x}\n");
        let _ = writeln!(
            detail,
            "fifo min={} max={} next={} stop={} fence={} irq_mask={} irq_status={} batch_failed={}",
            hex(self.fifo_min.into()),
            hex(self.fifo_max.into()),
            hex(self.fifo_next.into()),
            hex(self.fifo_stop.into()),
            self.fifo_register(SVGA_FIFO_FENCE).load(Ordering::Relaxed),
            hex(self.irq_mask.into()),
            hex(self.irq_status.into()),
            i32::from(self.batch_failed),
        );
        let _ = writeln!(
            detail,
            "command offset={} words={words} complete={}",
            hex(start.into()),
            i32::from(complete)
        );
        for at in (0..words).step_by(WINDOW) {
            let data = words_of(self, start, at..(at + WINDOW as u32).min(words));
            let _ = writeln!(detail, "command_words index={at} data={data}");
        }
        if draw {
            for i in 0..self.diagnostic_declarations(start, words).unwrap_or(0) {
                let d: [u32; 9] =
                    std::array::from_fn(|j| self.fifo_at(start, 5 + i * 9 + j as u32));
                let _ = writeln!(
                    detail,
                    "vertex_decl cid={cid} index={i} type={} method={} usage={} usage_index={} surface={} offset={} stride={} range={},{}",
                    d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8]
                );
            }
        }
        if let Some(slot) = slot {
            self.diagnostic_context(slot, &mut detail);
        }
        for i in 0..self.diagnostic_count {
            let window = &self.diagnostic
                [((self.diagnostic_next + ring - self.diagnostic_count + i) % ring) as usize];
            let captured = window.words.min(WINDOW as u32);
            let _ = writeln!(
                detail,
                "fifo_window time_ms={} offset={} available_words={} captured_words={captured} data={}",
                window.time_ms,
                hex(window.offset.into()),
                window.words,
                hex_words(window.data[..captured as usize].iter().copied()),
            );
        }
        let message = match self.diagnostic_reason.as_str() {
            "" => format!("SVGA command {cmd} diagnostic"),
            reason => format!("SVGA command {cmd} diagnostic: {reason}"),
        };
        report::error(message, Some(detail));
    }

    fn diagnostic_context_slot(&self, cid: u32) -> Option<u32> {
        let kind = if self.command_dx_context == cid {
            ContextKind::Dx
        } else {
            ContextKind::Legacy
        };
        self.context_slot(cid, kind, false)
    }

    fn diagnostic_context(&self, slot: u32, detail: &mut String) {
        let c = self.context(slot);
        let cid = c.guest_id;
        let guest = |binding: u32| {
            self.surface_guest(binding.wrapping_sub(1))
                .unwrap_or(u32::MAX)
        };
        let shader = |bound: u16| u32::from(bound).wrapping_sub(1);
        let viewport = &c.viewport;
        let _ = writeln!(
            detail,
            "context cid={cid} target={} depth={} stencil={} vertex_shader={} pixel_shader={} raster_set={} raster_error={} vertex_errors={} viewport={},{},{},{}",
            guest(c.target),
            guest(c.depth_target),
            guest(c.stencil_target),
            shader(c.bound[0]),
            shader(c.bound[1]),
            hex(c.raster_set),
            i32::from(c.raster_error),
            hex(c.vertex_errors.into()),
            viewport[0],
            viewport[1],
            viewport[2],
            viewport[3],
        );
        for (stage, &bound) in c.bound.iter().enumerate().filter(|&(_, &bound)| bound != 0) {
            let id = u32::from(bound) - 1;
            let Some(tokens) = self.shader_tokens(stage as u32, id) else {
                continue;
            };
            let stage = stage as u32 + 1;
            diagnostic_shader(cid, stage, id, tokens, detail);
            for (index, constant) in c.constants[stage as usize - 1].iter().enumerate() {
                let data = hex_words(constant.iter().copied());
                let _ = writeln!(
                    detail,
                    "constant cid={cid} stage={stage} index={index} data={data}"
                );
            }
        }
        let bindings = [c.target, c.depth_target, c.stencil_target]
            .into_iter()
            .chain(c.texture);
        for surface in bindings.filter_map(|binding| self.defined(binding.wrapping_sub(1))) {
            let _ = writeln!(
                detail,
                "surface cid={cid} sid={} format={} flags={} size={},{},{}",
                surface.guest_id,
                surface.format,
                hex(surface.flags.into()),
                surface.width,
                surface.height,
                surface.depth,
            );
        }
        for (word, &invalid) in c
            .state_errors
            .iter()
            .enumerate()
            .filter(|&(_, &invalid)| invalid != 0)
        {
            let _ = writeln!(
                detail,
                "state cid={cid} word={word} invalid={}",
                hex(invalid)
            );
        }
        for unit in 0..THUFUR_SAMPLERS as usize {
            if c.texture[unit] == 0 && c.texture_set[unit] == 0 {
                continue;
            }
            let _ = writeln!(
                detail,
                "sampler cid={cid} unit={unit} surface={} state_mask={} bias={:08x} mip_base={} anisotropy={} border={:08x} gamma={:08x}",
                guest(c.texture[unit]),
                hex(c.texture_set[unit].into()),
                c.sampler_lod_bias[unit],
                c.sampler_mip_base[unit],
                c.sampler_anisotropy[unit],
                c.sampler_border[unit],
                c.sampler_gamma[unit],
            );
        }
    }
}

fn words_of(s: &State, start: u32, range: std::ops::Range<u32>) -> String {
    hex_words(range.map(|i| s.fifo_at(start, i)))
}
