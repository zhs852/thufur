use crate::base::*;
use crate::guest::sm5::{self, Interfaces};
use crate::guest::wire::*;

impl State {
    pub fn dx_linkage_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let bind = cmd == SVGA_3D_CMD_DX_BIND_SHADER_IFACE;
        if !self.native() || w.len() != if bind { 3 } else { 5 } {
            return Err(c"invalid native shader interface command");
        }
        let cid = if bind { w[0] } else { self.selected_dx() };
        if !self.dx_exists(cid) || self.sm5_init().is_none() {
            return Err(c"shader interfaces require a defined native DX context");
        }
        if !bind {
            let words = [w[0], w[1], w[2], w[3], w[4]];
            return (self.sm5_live().set_interface(cid, words))
                .map_err(|_| c"shader interface binding is invalid");
        }
        let (mob, offset) = (w[1], w[2]);
        if offset & 3 != 0 || (mob == INVALID && offset != 0) {
            return Err(c"shader interface MOB offset is invalid");
        }
        if mob != INVALID {
            let mut data = vec![0; sm5::INTERFACE_BYTES];
            let read = self.mob_read(mob, offset.into(), &mut data);
            let sm5 = self.sm5_live();
            let interfaces = sm5.read_interfaces(cid, &data).ok().filter(|_| read);
            let Some(interfaces) = interfaces else {
                return Err(c"shader interface MOB data is unavailable or invalid");
            };
            sm5.commit_interfaces(interfaces);
        }
        let state = &mut self.dx_mut(cid).state;
        (state.interface_mob, state.interface_offset) = (mob, offset);
        Ok(())
    }

    pub fn dx_linkage_prepare(&mut self, cid: u32, state: &DxState) -> R<Option<Interfaces>> {
        let (mob, offset) = (state.interface_mob, state.interface_offset);
        if mob == INVALID {
            return Ok(None);
        }
        let mut data = vec![0; sm5::INTERFACE_BYTES];
        let read = offset & 3 == 0 && self.native() && self.mob_read(mob, offset.into(), &mut data);
        let sm5 = if read { self.sm5_init() } else { None };
        let interfaces = sm5.and_then(|sm5| sm5.read_interfaces(cid, &data).ok());
        interfaces
            .map(Some)
            .ok_or(c"DX context shader interface data is unavailable or invalid")
    }

    pub fn dx_linkage_export(&mut self, cid: u32, validate: bool) -> R {
        let state = self.dx(cid).state;
        let (mob, offset) = (state.interface_mob, state.interface_offset);
        if mob == INVALID {
            return Ok(());
        }
        const INVALID_DESTINATION: &std::ffi::CStr =
            c"shader interface readback destination is unavailable or invalid";
        if offset & 3 != 0
            || !self.native()
            || !self.writable_mob(mob)
            || !self.mob_check(mob, offset.into(), sm5::INTERFACE_BYTES as u64, true)
        {
            return Err(INVALID_DESTINATION);
        }
        if validate {
            return Ok(());
        }
        let data = self.sm5().map_or_else(
            || vec![0; sm5::INTERFACE_BYTES],
            |sm5| sm5.interface_bytes(cid),
        );
        if !self.mob_write(mob, offset.into(), &data) {
            return Err(INVALID_DESTINATION);
        }
        Ok(())
    }
}
