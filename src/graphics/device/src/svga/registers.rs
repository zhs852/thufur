use crate::Scanout;
use crate::base::*;
use std::{ffi::c_int, sync::atomic::Ordering};
use thufur_svga::{
    format,
    guest::capabilities::{self, op},
};

/// The register ID of SVGA version zero; versions add to it.
const SVGA_ID: u32 = 0x9000_0000;

/// The backdoor's magic, in x0 of a call and x1 of an answer.
const BACKDOOR_MAGIC: u32 = 0x564d_5868;
/// A guest RPC step's status: done, with no reply waiting.
const MESSAGE_SUCCESS: u32 = 1;

const VALUE_PORT: u64 = (SVGA_IO_MUL * SVGA_VALUE_PORT) as u64;
const BIOS_PORT: u64 = (SVGA_IO_MUL * SVGA_BIOS_PORT) as u64;
const IRQ_STATUS_PORT: u64 = (SVGA_IO_MUL * SVGA_IRQSTATUS_PORT) as u64;

impl State {
    pub fn update_irq(&mut self) {
        let svga = self.irq_status & self.irq_mask != 0;
        trace_vmware_irq_line(self.irq_status, self.irq_mask, svga);
        self.interrupts()
            .drive(svga, |raised| self.interrupt(raised));
    }

    pub fn raise_irq(&mut self, flags: u32) {
        let flags = flags & self.irq_mask;
        if flags != 0 {
            self.irq_status |= flags;
            self.update_irq();
        }
    }

    pub fn backdoor_call(&mut self, r: &mut [u64; 8]) -> bool {
        if r[0] as u32 != BACKDOOR_MAGIC || r[3] & 0xffff != 0x5658 || r[7] as u32 != 0x0e {
            return false;
        }
        let (command, kind) = ((r[2] & 0xffff) as u32, (r[2] >> 16) as u32);
        let value = match command {
            10 => {
                r[2] = 2; // The backdoor's version and type.
                6
            }
            75 => self.capability(kind),
            // A guest RPC channel's every step succeeds without a reply:
            // drivers log through it, and nothing they send needs an answer.
            30 => {
                r[2] = r[2] & 0xffff | u64::from(MESSAGE_SUCCESS) << 16;
                r[3] &= 0xffff; // Channel 0.
                trace_vmware_backdoor(command, kind, 0, r[1]);
                return true;
            }
            _ => u32::MAX,
        };
        if value != u32::MAX {
            r[1] = BACKDOOR_MAGIC.into();
        }
        r[0] = value.into();
        trace_vmware_backdoor(command, kind, value, r[1]);
        true
    }

    fn legacy_capabilities(&mut self) -> capabilities::Capabilities {
        // The traditional record keeps four views; DX binds the full
        // maximum.
        let targets = self.targets().maximum().min(THUFUR_LEGACY_COLOR_TARGETS);
        let volume = if self.dx_capability(95) != 0 {
            2048
        } else {
            256
        };
        capabilities::capabilities(
            targets,
            VMSVGA3D_CONTEXT_SLOTS,
            self.buffer_capacity,
            volume,
        )
    }

    /// Record 71's sample counts, bit `samples - 1`, which every advertised
    /// render-target format supports.
    fn multisample_capability(&self, records: &[[u32; 2]]) -> u32 {
        let mut mask = (1 << 1) | (1 << 3) | (1 << 7);
        let mut targets = false;
        let rendered =
            op::OFFSCREEN_RENDER_TARGET | op::SAME_FORMAT_RENDER_TARGET | op::DEPTH_STENCIL;
        for &[cap, operations] in records {
            let format = capabilities::FORMATS
                .iter()
                .find(|&&(index, _)| index == cap);
            let Some(&(_, format)) = format.filter(|_| operations & rendered != 0) else {
                continue;
            };
            targets = true;
            for samples in [2, 4, 8] {
                if !self.multisample_valid(format, 0, samples) {
                    mask &= !(1 << (samples - 1));
                }
            }
        }
        // Every multisample format also supports an ordinary target.
        if targets && mask != 0 { mask | 1 } else { 0 }
    }

    pub fn capability(&mut self, kind: u32) -> u32 {
        match kind {
            SVGA_BACKDOOR_CAP_DEVICE => {
                let caps = SVGA_CAP_RECT_COPY
                    | SVGA_CAP_RECT_FILL
                    | SVGA_CAP_CURSOR
                    | SVGA_CAP_CURSOR_BYPASS_2
                    | SVGA_CAP_CURSOR_BYPASS
                    | SVGA_CAP_ALPHA_CURSOR
                    | SVGA_CAP_GMR
                    | SVGA_CAP_GMR2
                    | SVGA_CAP_PITCHLOCK
                    | SVGA_CAP_3D
                    | SVGA_CAP_IRQMASK
                    | SVGA_CAP_SCREEN_OBJECT_2
                    | if self.svga3 {
                        0
                    } else {
                        SVGA_CAP_EXTENDED_FIFO
                    };
                if !self.objects {
                    return caps;
                }
                let dx = if self.dx_capability(95) != 0 {
                    SVGA_CAP_DX
                } else {
                    0
                };
                caps | SVGA_CAP_COMMAND_BUFFERS
                    | SVGA_CAP_CMD_BUFFERS_2
                    | SVGA_CAP_GBOBJECTS
                    | SVGA_CAP_CAP2_REGISTER
                    | dx
            }
            SVGA_BACKDOOR_CAP_FIFO => {
                let cursor = if self.svga3 {
                    0
                } else {
                    SVGA_FIFO_CAP_CURSOR_BYPASS_3
                };
                SVGA_FIFO_CAP_FENCE
                    | SVGA_FIFO_CAP_SCREEN_OBJECT
                    | SVGA_FIFO_CAP_SCREEN_OBJECT_2
                    | SVGA_FIFO_CAP_GMR2
                    | cursor
            }
            SVGA_BACKDOOR_CAP_HWVERSION => SVGA3D_HWVERSION_WS8_B1,
            _ => u32::MAX,
        }
    }

    fn fifo_word(&self, index: u32) -> u32 {
        self.fifo_register(index).load(Ordering::Relaxed)
    }

    fn framebuffer_size(&mut self, shown: &Scanout) -> u64 {
        let bytes = if self.new_width != 0 || self.new_height != 0 || self.pitchlock != 0 {
            self.framebuffer_stride()
                .map_or(0, |stride| u64::from(stride) * self.new_height as u64)
        } else {
            u64::from(shown.stride) * u64::from(shown.height)
        };
        bytes.min(self.host.vram_bytes)
    }

    /// DEV_CAP's value: a DX capability, or a traditional record, which a
    /// driver may read before it configures the FIFO that also holds them.
    fn device_capability(&mut self) -> u32 {
        if self.devcap >= 95 {
            return self.dx_capability(self.devcap);
        }
        let table = self.capability_table();
        let count = table.words[0] as usize;
        let records = table.words[2..count].as_chunks::<2>().0;
        records
            .iter()
            .find(|[cap, _]| *cap == self.devcap)
            .map_or(0, |[_, value]| *value)
    }

    fn capability_table(&mut self) -> capabilities::Capabilities {
        let mut table = self.legacy_capabilities();
        let count = table.words[0];
        let (records, _) = table.words[2..count as usize].as_chunks_mut::<2>();
        for [cap, operations] in records.iter_mut() {
            if let Some(&(_, format)) = capabilities::FORMATS.iter().find(|row| row.0 == *cap) {
                *operations = self.served_operations(format, *operations);
            }
        }
        let samples = self.multisample_capability(records);
        let lines = self.targets().lines();
        for [cap, value] in records.iter_mut() {
            match *cap {
                71 => *value = samples,
                72 | 73 => *value = u32::from(samples & !1 != 0),
                87 => *value &= u32::from(lines.smooth),
                88 => *value &= u32::from(lines.stippled),
                89 | 90 => {
                    let widest = lines.widths[*cap as usize - 89];
                    *value = f32::from_bits(*value).min(widest).max(1.).to_bits();
                }
                _ => {}
            }
        }
        table
    }

    fn served_operations(&self, format: u32, operations: u32) -> u32 {
        use crate::backend::format_support::*;
        let formats = self.formats();
        let support = formats.support(format, false);
        if support & SUPPORTED == 0 {
            return 0;
        }
        let srgb = if operations & (op::SRGB_READ | op::SRGB_WRITE) != 0 {
            formats.support(format, true)
        } else {
            0
        };
        let color_target = op::OFFSCREEN_RENDER_TARGET
            | op::SAME_FORMAT_RENDER_TARGET
            | op::SAME_FORMAT_UP_TO_ALPHA_RENDER_TARGET;
        let mut served = operations;
        for (operation, needed, granted) in [
            (
                op::TEXTURE | op::CUBE_TEXTURE | op::BUMP_MAP | op::VERTEX_TEXTURE,
                SAMPLED,
                support,
            ),
            (op::VOLUME_TEXTURE, SAMPLED | VOLUME, support),
            (color_target, COLOR_TARGET, support),
            (
                op::DEPTH_STENCIL | op::DEPTH_STENCIL_WITH_ANY_COLOR,
                DEPTH_TARGET,
                support,
            ),
            (op::AUTOGEN_MIPMAP, GENERATED, support),
            (op::SRGB_READ, SAMPLED, srgb),
            (op::SRGB_WRITE, COLOR_TARGET, srgb),
        ] {
            if granted & needed != needed {
                served &= !operation;
            }
        }
        if served & color_target != 0 && support & BLENDED == 0 {
            served |= op::NO_ALPHA_BLEND;
        }
        if served & op::TEXTURE != 0 && support & FILTERED == 0 {
            served |= op::NO_FILTER;
        }
        served
    }

    pub fn traditional_capability(&self, index: u32) -> u32 {
        let count = self
            .fifo_word(SVGA_FIFO_3D_CAPS)
            .min(SVGA_FIFO_3D_CAPS_LAST - SVGA_FIFO_3D_CAPS + 1);
        (2..count.saturating_sub(1))
            .step_by(2)
            .find(|&i| self.fifo_word(SVGA_FIFO_3D_CAPS + i) == index)
            .map_or(0, |i| self.fifo_word(SVGA_FIFO_3D_CAPS + i + 1))
    }

    pub fn register_read(&mut self, index: u32) -> u32 {
        // Head 0 shows the VGA core's frame until SVGA programs a mode.
        let shown = self.shown(0);
        let value = match index {
            SVGA_REG_ID => self.svgaid,
            SVGA_REG_ENABLE => self.enable.into(),
            SVGA_REG_WIDTH => {
                if self.new_width != 0 {
                    self.new_width as u32
                } else {
                    shown.width
                }
            }
            SVGA_REG_HEIGHT => {
                if self.new_height != 0 {
                    self.new_height as u32
                } else {
                    shown.height
                }
            }
            SVGA_REG_MAX_WIDTH
            | SVGA_REG_SCREENTARGET_MAX_WIDTH
            | SVGA_REG_SCREENTARGET_MAX_HEIGHT => SVGA_MAX_WIDTH,
            SVGA_REG_MAX_HEIGHT => SVGA_MAX_HEIGHT,
            SVGA_REG_DEPTH => {
                if self.new_depth == 32 {
                    24
                } else {
                    self.new_depth as u32
                }
            }
            SVGA_REG_BITS_PER_PIXEL | SVGA_REG_HOST_BITS_PER_PIXEL => self.new_depth as u32,
            SVGA_REG_RED_MASK => format::depth_mask(self.new_depth, 0),
            SVGA_REG_GREEN_MASK => format::depth_mask(self.new_depth, 1),
            SVGA_REG_BLUE_MASK => format::depth_mask(self.new_depth, 2),
            SVGA_REG_BYTES_PER_LINE if self.new_width != 0 || self.pitchlock != 0 => {
                self.framebuffer_stride().unwrap_or(0)
            }
            SVGA_REG_BYTES_PER_LINE => shown.stride,
            SVGA_REG_FB_START => self.bar_address(if self.svga3 { 2 } else { 1 }) as u32,
            // No physical VRAM besides the framebuffer.
            SVGA_REG_VRAM_SIZE | SVGA_REG_MAX_PRIMARY_MEM => self.host.vram_bytes as u32,
            // The scanout's extent, apart from the whole VRAM aperture.
            SVGA_REG_FB_SIZE => self.framebuffer_size(&shown) as u32,
            SVGA_REG_CAPABILITIES => self.capability(SVGA_BACKDOOR_CAP_DEVICE),
            SVGA_REG_MEM_START => {
                if self.svga3 {
                    0
                } else {
                    self.bar_address(2) as u32
                }
            }
            SVGA_REG_MEM_SIZE => {
                if self.svga3 {
                    0
                } else {
                    self.fifo_size
                }
            }
            SVGA_REG_DEV_CAP => self.device_capability(),
            SVGA_REG_FIFO_CAPS => self.capability(SVGA_BACKDOOR_CAP_FIFO),
            SVGA_REG_FENCE => self.fifo_word(SVGA_FIFO_FENCE),
            SVGA_REG_IRQ_STATUS => self.irq_status,
            SVGA_REG_FENCE_GOAL => self.fence_goal,
            SVGA_REG_SUGGESTED_GBOBJECT_MEM_SIZE_KB => self.graphics_memory_mb * 1024,
            SVGA_REG_MOB_MAX_SIZE => self.resource_limit(),
            SVGA_REG_CONFIG_DONE => self.config.into(),
            SVGA_REG_SYNC | SVGA_REG_BUSY => {
                // SVGA3's BUSY reads advance decoding as well as report
                // progress; SVGA II decodes on its own.
                if self.svga3 {
                    self.fifo_run();
                    self.syncing.into()
                } else {
                    self.watch().busy().into()
                }
            }
            SVGA_REG_GUEST_ID => self.guest,
            SVGA_REG_IRQMASK => self.irq_mask,
            SVGA_REG_GMR_ID => self.gmr_id,
            SVGA_REG_GMR_MAX_IDS => SVGA_GMR_MAX_IDS,
            SVGA_REG_GMR_MAX_DESCRIPTOR_LENGTH => SVGA_GMR_MAX_DESCRIPTOR_LENGTH,
            SVGA_REG_GMRS_MAX_PAGES => SVGA_GMRS_MAX_PAGES,
            // Budgets beyond 4 GiB saturate; guest-backed objects use the
            // size in KiB.
            SVGA_REG_MEMORY_SIZE => {
                self.graphics_bytes()
                    .min(u64::from(!(SVGA_GMR_PAGE_SIZE - 1))) as u32
            }
            SVGA_REG_CURSOR_ID => self.cursor.id as u32,
            SVGA_REG_CURSOR_X => self.cursor.x as u32,
            SVGA_REG_CURSOR_Y => self.cursor.y as u32,
            SVGA_REG_CURSOR_ON => self.cursor.on as u32,
            SVGA_REG_SCRATCH_SIZE => SVGA_SCRATCH_SIZE,
            SVGA_REG_MEM_REGS => SVGA_FIFO_NUM_REGS,
            SVGA_REG_PITCHLOCK => self.pitchlock,
            SVGA_REG_NUM_DISPLAYS => self.display_count,
            SVGA_REG_CAP2 => {
                SVGA_CAP2_INTRA_SURFACE_COPY
                    | SVGA_CAP2_DX2
                    | SVGA_CAP2_DX3
                    | SVGA_CAP2_FRAME_TYPE
                    | SVGA_CAP2_CURSOR_MOB
                    | SVGA_CAP2_EXTRA_REGS
            }
            SVGA_REG_CURSOR_MOBID => self.cursor.mob,
            SVGA_REG_CURSOR_MAX_BYTE_SIZE => crate::svga::cursor::MOB_BYTES,
            SVGA_REG_CURSOR_MAX_DIMENSION => crate::svga::cursor::MOB_DIMENSION,
            SVGA_REG_CURSOR4_ON..=SVGA_REG_CURSOR4_SCREEN_ID => {
                self.cursor.pending[(index - SVGA_REG_CURSOR4_ON) as usize]
            }
            SVGA_REG_CURSOR4_SUBMIT => 0,
            // The device offers no framebuffer traces, which are off.
            SVGA_REG_TRACES
            | SVGA_REG_PSEUDOCOLOR
            | SVGA_REG_FB_OFFSET
            | SVGA_REG_GMR_DESCRIPTOR
            | SVGA_PALETTE_BASE..=SVGA_PALETTE_END => 0,
            _ => match self.scratch_mut(index) {
                Some(word) => *word,
                None => {
                    trace_vmware_register_error(c"bad register", index as i32);
                    0
                }
            },
        };
        if index >= SVGA_SCRATCH_BASE {
            trace_vmware_scratch_read(index, value);
        } else if index >= SVGA_PALETTE_BASE {
            trace_vmware_palette_read(index, value);
        } else {
            trace_vmware_value_read(index, value);
        }
        value
    }

    fn scratch_mut(&mut self, index: u32) -> Option<&mut u32> {
        let at = index.checked_sub(SVGA_SCRATCH_BASE)?;
        self.scratch.get_mut(at as usize)
    }

    pub fn register_write(&mut self, index: u32, value: u32) {
        if index >= SVGA_SCRATCH_BASE {
            trace_vmware_scratch_write(index, value);
        } else if index >= SVGA_PALETTE_BASE {
            trace_vmware_palette_write(index, value);
        } else {
            trace_vmware_value_write(index, value);
        }
        match index {
            SVGA_REG_ID => {
                let known = if self.svga3 {
                    value == SVGA_ID + 3
                } else {
                    (SVGA_ID..=SVGA_ID + 2).contains(&value)
                };
                if known {
                    self.svgaid = value;
                }
            }
            SVGA_REG_ENABLE => {
                // Disabling SVGA abandons a FIFO stalled on a reported GPU
                // failure.
                if value == 0 && self.batch_failed {
                    self.recover();
                }
                (self.enable, self.invalidated) = (value != 0, true);
                self.vga_active(!self.enable || !self.config, true);
            }
            SVGA_REG_WIDTH | SVGA_REG_HEIGHT => {
                let (maximum, name) = if index == SVGA_REG_WIDTH {
                    (SVGA_MAX_WIDTH, c"bad width")
                } else {
                    (SVGA_MAX_HEIGHT, c"bad height")
                };
                if value > maximum {
                    return trace_vmware_register_error(name, value as i32);
                }
                if index == SVGA_REG_WIDTH {
                    self.new_width = value as c_int;
                } else {
                    self.new_height = value as c_int;
                }
                self.screens_mode();
                self.invalidated = true;
            }
            // The driver writes a transient zero while SVGA is disabled, then
            // programs the real mode: keep a completed FIFO configuration.
            SVGA_REG_BITS_PER_PIXEL if value == 0 && !self.enable => self.invalidated = true,
            SVGA_REG_BITS_PER_PIXEL if value != 32 => {
                trace_vmware_register_error(c"bad bits per pixel", value as i32);
                (self.config, self.invalidated) = (false, true);
            }
            SVGA_REG_BITS_PER_PIXEL => {
                self.new_depth = value as c_int;
                self.screens_mode();
            }
            SVGA_REG_CONFIG_DONE => self.configure(value != 0),
            SVGA_REG_SYNC => {
                if self.svga3 {
                    self.syncing = true;
                    self.fifo_run();
                } else {
                    self.watch().ring();
                }
            }
            SVGA_REG_IRQMASK => {
                self.irq_mask = value & SVGA_IRQ_FLAGS;
                self.update_irq();
            }
            SVGA_REG_GUEST_ID => self.guest = value,
            SVGA_REG_COMMAND_HIGH => self.command_high = value,
            SVGA_REG_CMD_PREPEND_HIGH => self.command_prepend_high = value,
            SVGA_REG_COMMAND_LOW => self.command_buffer(value, self.command_high, false),
            SVGA_REG_CMD_PREPEND_LOW => {
                self.command_buffer(value, self.command_prepend_high, true);
            }
            SVGA_REG_DEV_CAP => self.devcap = value,
            SVGA_REG_IRQ_STATUS => {
                self.irq_status &= !value;
                self.update_irq();
            }
            SVGA_REG_FENCE_GOAL => {
                self.fence_goal = value;
                if value == self.fifo_word(SVGA_FIFO_FENCE) {
                    self.raise_irq(SVGA_IRQFLAG_REG_FENCE_GOAL);
                }
            }
            SVGA_REG_GMR_ID => self.gmr_id = value,
            SVGA_REG_GMR_DESCRIPTOR => {
                self.gmr_define(value);
            }
            SVGA_REG_CURSOR_MOBID => self.cursor_mob(value),
            SVGA_REG_CURSOR4_ON..=SVGA_REG_CURSOR4_SCREEN_ID => {
                self.cursor.pending[(index - SVGA_REG_CURSOR4_ON) as usize] = value;
            }
            SVGA_REG_CURSOR4_SUBMIT => self.cursor_submit(),
            SVGA_REG_CURSOR_ID => self.cursor.id = value as c_int,
            SVGA_REG_CURSOR_X => self.cursor.x = value as c_int,
            SVGA_REG_CURSOR_Y => self.cursor.y = value as c_int,
            SVGA_REG_CURSOR_ON => {
                self.cursor.on |= c_int::from(value == SVGA_CURSOR_ON_SHOW);
                self.cursor.on &= c_int::from(value != SVGA_CURSOR_ON_HIDE);
                if value <= SVGA_CURSOR_ON_SHOW {
                    self.cursor_update();
                }
            }
            // vmwgfx turns traces off where the device takes commands, and
            // restores what it read as it leaves; without SVGA_CAP_TRACES
            // only turning them on is refused.
            SVGA_REG_TRACES if value == 0 => {}
            SVGA_REG_TRACES => trace_vmware_register_error(c"traces unsupported", value as i32),
            SVGA_REG_PITCHLOCK => {
                self.pitchlock = value;
                self.screens_mode();
                self.invalidated = true;
            }
            SVGA_REG_GUEST_DRIVER_ID
            | SVGA_REG_GUEST_DRIVER_VERSION1
            | SVGA_REG_GUEST_DRIVER_VERSION2
            | SVGA_REG_GUEST_DRIVER_VERSION3
            | SVGA_REG_DEPTH
            | SVGA_REG_MEM_REGS
            | SVGA_REG_NUM_DISPLAYS
            | SVGA_PALETTE_BASE..=SVGA_PALETTE_END => {}
            _ => match self.scratch_mut(index) {
                Some(word) => *word = value,
                None => trace_vmware_register_error(c"bad register", index as i32),
            },
        }
    }

    fn configure(&mut self, done: bool) {
        // FIFO reconfiguration acknowledges a reported GPU failure.
        if self.batch_failed {
            self.recover();
        }
        self.command_buffer_flush();
        self.framebuffer_trace();
        if !done {
            self.vga_active(true, false);
            self.config = false;
            return;
        }
        self.fifo_configured = true;
        let table = self.capability_table();
        let count = table.words[0];
        let min = self.fifo_word(SVGA_FIFO_MIN);
        // Include the terminator; never overwrite FIFO commands.
        let required = 4 * (SVGA_FIFO_3D_CAPS + count + 1);
        if min & 3 != 0 || min < required || min >= self.fifo_size {
            self.stat_errors += 1;
            trace_vmware_3d_caps_error(min, required);
            self.config = false;
            return;
        }
        let set = |s: &Self, index: u32, value: u32| {
            s.fifo_register(index).store(value, Ordering::Relaxed)
        };
        let fifo_capabilities = self.capability(SVGA_BACKDOOR_CAP_FIFO);
        set(self, SVGA_FIFO_CAPABILITIES, fifo_capabilities);
        set(self, SVGA_FIFO_FLAGS, SVGA_FIFO_FLAG_NONE);
        set(self, SVGA_FIFO_FENCE, 0);
        if !self.config {
            let cursor = &self.cursor;
            set(self, SVGA_FIFO_CURSOR_ON, cursor.on as u32);
            set(self, SVGA_FIFO_CURSOR_X, cursor.x as u32);
            set(self, SVGA_FIFO_CURSOR_Y, cursor.y as u32);
            set(self, SVGA_FIFO_CURSOR_COUNT, 0);
            set(self, SVGA_FIFO_CURSOR_LAST_UPDATED, 0);
            set(self, SVGA_FIFO_CURSOR_SCREEN_ID, u32::MAX);
            (self.cursor.count, self.cursor.screen_id) = (0, u32::MAX);
        }
        trace_vmware_fifo_fence(c"configure", 0);
        set(self, SVGA_FIFO_3D_HWVERSION, SVGA3D_HWVERSION_WS65_B1);
        set(
            self,
            SVGA_FIFO_3D_HWVERSION_REVISED,
            SVGA3D_HWVERSION_WS8_B1,
        );
        for (i, &word) in table.words[..=count as usize].iter().enumerate() {
            set(self, SVGA_FIFO_3D_CAPS + i as u32, word);
        }
        for &[cap, value] in table.words[2..count as usize].as_chunks::<2>().0 {
            trace_vmware_3d_capability(cap, value);
        }
        let capabilities = self.fifo_word(SVGA_FIFO_CAPABILITIES);
        trace_vmware_fifo_extended(min, capabilities, SVGA3D_HWVERSION_WS8_B1);
        self.vga_active(false, false);
        self.config = true;
    }

    pub fn port_read(&mut self, address: u64) -> u64 {
        if let Some(value) = self.watch().port_read(address as u32) {
            return value.into();
        }
        match address {
            VALUE_PORT => self.register_read(self.watch().index() as u32).into(),
            BIOS_PORT => 0xcafe,
            IRQ_STATUS_PORT => self.irq_status.into(),
            _ => u32::MAX.into(),
        }
    }

    pub fn port_write(&mut self, address: u64, value: u64) {
        if self.watch().port_write(address as u32, value as u32) {
            return;
        }
        match address {
            VALUE_PORT => self.register_write(self.watch().index() as u32, value as u32),
            IRQ_STATUS_PORT => {
                self.irq_status &= !(value as u32);
                self.update_irq();
            }
            _ => {}
        }
    }

    pub fn mmio_read(&mut self, address: u64, size: u32) -> u64 {
        let index = (address / 4) as u32;
        let low = u64::from(self.register_read(index));
        if size == 8 {
            low | u64::from(self.register_read(index + 1)) << 32
        } else {
            low
        }
    }

    pub fn mmio_write(&mut self, address: u64, value: u64, size: u32) {
        let index = (address / 4) as u32;
        let (low, high) = (value as u32, (value >> 32) as u32);
        // The guest submits a command buffer's address with one 64-bit
        // store: latch the high half before the low half submits.
        if size == 8 && matches!(index, SVGA_REG_COMMAND_LOW | SVGA_REG_CMD_PREPEND_LOW) {
            self.register_write(index + 1, high);
            self.register_write(index, low);
            return;
        }
        self.register_write(index, low);
        if size == 8 {
            self.register_write(index + 1, high);
        }
    }
}
