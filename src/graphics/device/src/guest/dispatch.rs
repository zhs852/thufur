use super::commands::{Route, route};
use crate::base::*;
use std::ffi::{CStr, CString};

const LOCAL_WORDS: usize = 4 + 4 * VMSVGA3D_SHADER_CONSTANTS as usize;

fn surface_lifetime(cmd: u32) -> bool {
    matches!(
        cmd,
        SVGA_3D_CMD_DEFINE_GB_SURFACE
            | SVGA_3D_CMD_DEFINE_GB_SURFACE_V2
            | SVGA_3D_CMD_DEFINE_GB_SURFACE_V3
            | SVGA_3D_CMD_DEFINE_GB_SURFACE_V4
            | SVGA_3D_CMD_DESTROY_GB_SURFACE
    )
}

fn surface_binding(cmd: u32) -> bool {
    matches!(
        cmd,
        SVGA_3D_CMD_BIND_GB_SURFACE
            | SVGA_3D_CMD_COND_BIND_GB_SURFACE
            | SVGA_3D_CMD_BIND_GB_SURFACE_WITH_PITCH
    )
}

fn context_lifetime(cmd: u32) -> bool {
    matches!(
        cmd,
        SVGA_3D_CMD_DX_DEFINE_CONTEXT
            | SVGA_3D_CMD_DX_DESTROY_CONTEXT
            | SVGA_3D_CMD_DX_BIND_CONTEXT
    )
}

fn command_table(route: Route, cmd: u32) -> Option<u32> {
    match route {
        Route::Surface => Some(VMSVGA_OTABLE_SURFACE),
        Route::Context => Some(VMSVGA_OTABLE_CONTEXT),
        Route::Shader => Some(VMSVGA_OTABLE_SHADER),
        Route::Screen => Some(VMSVGA_OTABLE_SCREEN),
        Route::Memory
            if !matches!(
                cmd,
                SVGA_3D_CMD_SET_OTABLE_BASE
                    | SVGA_3D_CMD_SET_OTABLE_BASE64
                    | SVGA_3D_CMD_GROW_OTABLE
                    | SVGA_3D_CMD_READBACK_OTABLE
            ) =>
        {
            Some(VMSVGA_OTABLE_MOB)
        }
        _ if (SVGA_3D_CMD_DX_DEFINE_CONTEXT..=SVGA_3D_CMD_DX_BIND_CONTEXT).contains(&cmd) => {
            Some(VMSVGA_OTABLE_DXCONTEXT)
        }
        _ => None,
    }
}

impl State {
    fn mob_fence(&mut self, cmd: u32, w: &[u32]) -> R {
        const INVALID: &CStr = c"invalid memory object fence or inaccessible destination";
        let wide = cmd == SVGA_3D_CMD_DX_MOB_FENCE_64;
        let (words, bytes) = if wide { (4, 8) } else { (3, 4) };
        if w.len() != words {
            return Err(INVALID);
        }
        let (id, offset) = (w[words - 2], w[words - 1]);
        if offset & (bytes - 1) != 0
            || !self.extension_write_access(THUFUR_EXT_OBJECT_MOB, id)
            || !self.mob_check(id, offset.into(), bytes.into(), true)
        {
            return Err(INVALID);
        }
        let value = u64::from(w[0]) | if wide { u64::from(w[1]) << 32 } else { 0 };
        if self.mob_defer_fence(id, offset.into(), value, bytes) {
            return Ok(());
        }
        let status = self.fifo_fence();
        if status == Status::Pending {
            return Ok(());
        }
        if status.failed() || self.batch_failed {
            self.batch_failed = true;
            return Err(c"GPU work failed before memory object fence");
        }
        let value = value.to_le_bytes();
        if self.mob_write(id, offset.into(), &value[..bytes as usize]) {
            Ok(())
        } else {
            Err(INVALID)
        }
    }

    fn route_command(&mut self, route: Route, cmd: u32, w: &[u32]) -> R {
        let errors = self.stat_errors;
        let count = w.len() as u32;
        let unchanged = |s: &Self, reason| {
            if errors == s.stat_errors {
                Ok(())
            } else {
                Err(reason)
            }
        };
        match route {
            Route::Memory => self.memory_command(cmd, w),
            Route::Surface => self.gb_surface_command(cmd, w),
            Route::Copy if cmd == SVGA_3D_CMD_DX_SURFACE_COPY_AND_READBACK => {
                self.gb_copy_readback(w)
            }
            Route::Copy => self.gb_copy_command(cmd, w),
            Route::Transfer => self.gb_buffer_transfer(cmd, w, true),
            Route::Shader => self.gb_shader_command(cmd, w),
            Route::Vertex => self.gb_vertex_command(cmd, w),
            Route::Context => self.gb_context_command(cmd, w),
            Route::Query => {
                let legacy = match cmd {
                    SVGA_3D_CMD_BEGIN_GB_QUERY => SVGA_3D_CMD_BEGIN_QUERY,
                    SVGA_3D_CMD_END_GB_QUERY => SVGA_3D_CMD_END_QUERY,
                    _ => SVGA_3D_CMD_WAIT_FOR_QUERY,
                };
                self.query_words(legacy, &w[..count as usize], count, true);
                unchanged(self, c"guest-backed query failed")
            }
            Route::Constants => {
                let constants = SVGA_3D_CMD_SET_SHADER_CONST;
                let kind = ContextKind::Legacy;
                self.shader_words(constants, &w[..count as usize], kind);
                unchanged(self, c"guest-backed constants rejected")
            }
            Route::Fence => self.mob_fence(cmd, w),
            Route::Nop => Ok(()),
            Route::Error => Err(c"guest requested NOP_ERROR"),
            Route::Reserved => Err(c"reserved command ID"),
            Route::Gart => self.gart_command(cmd, w),
            Route::Screen => self.gb_screen_command(cmd, w),
            Route::Logicops => Err(c"raster logic operations are not implemented"),
            Route::Dx => self.dx_command(cmd, w),
            Route::Gb => Err(
                c"guest-backed context/shader snapshots or extended pipeline are not implemented",
            ),
        }
    }

    pub fn execute(&mut self, route: Route, cmd: u32, w: &[u32], count: usize) -> R {
        if count > w.len() {
            return Err(c"later command payload exceeds local bounds");
        }
        let lifetime = surface_lifetime(cmd);
        let binding = surface_binding(cmd);
        let global = matches!(
            route,
            Route::Memory | Route::Context | Route::Shader | Route::Gart | Route::Screen
        );
        if !self.command_privileged() && (global || lifetime || binding || context_lifetime(cmd)) {
            return Err(c"global objects require a kernel descriptor");
        }
        if route == Route::Surface
            && !lifetime
            && !binding
            && count != 0
            && !self.extension_access(THUFUR_EXT_OBJECT_SURFACE, w[0])
        {
            self.command_memory_fault();
            return Err(c"guest-backed transfer surface is not accessible");
        }
        let table = command_table(route, cmd);
        if let Some(table) = table {
            self.table_commit(table, w[0], true)?;
        }
        let result = self.route_command(route, cmd, &w[..count]);
        // Guest copies and aliased MOBs must see descriptor updates.
        let writeback = table.map_or(Ok(()), |table| self.table_commit(table, w[0], false));
        result.and(writeback)?;
        if lifetime {
            self.extension_object_forget(THUFUR_EXT_OBJECT_SURFACE, w[0]);
        } else if matches!(
            cmd,
            SVGA_3D_CMD_DEFINE_GB_MOB | SVGA_3D_CMD_DEFINE_GB_MOB64 | SVGA_3D_CMD_DESTROY_GB_MOB
        ) {
            self.extension_object_forget(THUFUR_EXT_OBJECT_MOB, w[0]);
        }
        Ok(())
    }

    pub fn gb_command(&mut self, cmd: u32, bytes: u32) -> bool {
        if !(SVGA_3D_CMD_SET_OTABLE_BASE..=SVGA_3D_CMD_DX_STAGING_BUFFER_COPY).contains(&cmd) {
            return false;
        }
        let Some(route) = route(cmd) else {
            return false;
        };
        let mut w = [0; LOCAL_WORDS];
        let count = bytes as usize / 4;
        for i in 0..count {
            let value = self.fifo_read();
            if let Some(word) = w.get_mut(i) {
                *word = value;
            }
        }
        // NOP preserves the replaced command's framed payload in public drivers.
        if route != Route::Nop
            && let Err(reason) = self.execute(route, cmd, &w, count)
        {
            let name = name(cmd).and_then(|name| name.strip_prefix("SVGA_3D_CMD_"));
            let name = name.unwrap_or_default();
            let message = format!("{name}: {}", reason.to_string_lossy());
            let message = CString::new(message).expect("reasons are C strings");
            self.reject(cmd, bytes, &message);
        }
        true
    }
}
