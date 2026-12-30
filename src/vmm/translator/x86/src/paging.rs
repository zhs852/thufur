use crate::{
    State,
    msr::canonical,
    msr::{EFER_LMA, EFER_NXE},
    system::{CR0_PG, CR0_WP, GENERAL_PROTECTION, PAGE_FAULT, fault},
};
use thufur_translator::{Access, Mapping, Memory};

pub(crate) const CR4_PSE: u64 = 1 << 4;
pub(crate) const CR4_PAE: u64 = 1 << 5;
pub(crate) const CR4_PGE: u64 = 1 << 7;

const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const USER: u64 = 1 << 2;
const ACCESSED: u64 = 1 << 5;
const DIRTY: u64 = 1 << 6;
const LARGE: u64 = 1 << 7;
const GLOBAL: u64 = 1 << 8;
const NO_EXECUTE: u64 = 1 << 63;
const BEYOND: u64 = 0x000f_ff00_0000_0000;
const RESERVED: u64 = 1 << 3;
const FETCH: u64 = 1 << 4;

struct Walk {
    write: bool,
    user: bool,
    fetch: bool,
    protect: bool,
}

impl Walk {
    fn fault(&self, present: bool, reserved: bool) -> u64 {
        let bits = [
            (present, 1),
            (self.write, 2),
            (self.user, 4),
            (reserved, RESERVED),
            (self.fetch, FETCH),
        ];
        let code = bits
            .iter()
            .filter(|&&(set, _)| set)
            .fold(0, |code, &(_, bit)| code | bit);
        fault(PAGE_FAULT, code)
    }

    fn denied(&self, entry: u64) -> bool {
        (self.user && entry & USER == 0)
            || (self.write && entry & WRITABLE == 0 && (self.user || self.protect))
            || (self.fetch && entry & NO_EXECUTE != 0)
    }
}

pub fn walk(
    state: &State,
    memory: &Memory,
    address: u64,
    access: Access,
    user: bool,
) -> Result<Mapping, u64> {
    if state.cr0 & CR0_PG == 0 {
        return Ok(Mapping {
            physical: address,
            global: false,
            size: 12,
        });
    }
    let (physical, leaf, size) = entries(state, memory, address, access, user)?;
    Ok(Mapping {
        physical,
        global: leaf & GLOBAL != 0 && state.cr4 & CR4_PGE != 0,
        size,
    })
}

fn entries(
    state: &State,
    memory: &Memory,
    address: u64,
    access: Access,
    user: bool,
) -> Result<(u64, u64, u32), u64> {
    let nx = state.efer & EFER_NXE != 0;
    let walk = Walk {
        write: access == Access::Write,
        user,
        fetch: access == Access::Execute && nx,
        protect: state.cr0 & CR0_WP != 0,
    };
    if state.efer & EFER_LMA != 0 {
        // A non-canonical address never reaches the tables, and 64-bit
        // Windows counts on the #GP for what PatchGuard probes.
        if !canonical(address) {
            return Err(fault(GENERAL_PROTECTION, 0));
        }
        wide(memory, address, &walk, state.cr3 & ADDRESS, 3, nx)
    } else if state.cr4 & CR4_PAE != 0 {
        let at = (state.cr3 & 0xffff_ffe0) + 8 * (address >> 30 & 3);
        let entry = memory.read(at).unwrap_or(0);
        if entry & PRESENT == 0 {
            return Err(walk.fault(false, false));
        }
        if entry & (BEYOND | NO_EXECUTE | 0x1e6) != 0 {
            return Err(walk.fault(true, true));
        }
        wide(memory, address, &walk, entry & ADDRESS, 1, nx)
    } else {
        narrow(state, memory, address, &walk)
    }
}

fn wide(
    memory: &Memory,
    address: u64,
    walk: &Walk,
    mut table: u64,
    mut level: u32,
    nx: bool,
) -> Result<(u64, u64, u32), u64> {
    loop {
        let shift = 12 + 9 * level;
        let at = table + 8 * ((address >> shift) & 0x1ff);
        let entry = memory.read(at).unwrap_or(0);
        if entry & PRESENT == 0 {
            return Err(walk.fault(false, false));
        }
        let leaf = level == 0 || (level < 3 && entry & LARGE != 0);
        let low = match (leaf, level) {
            (true, 1 | 2) => ((1 << shift) - 1) & !0x1fff,
            _ => 0,
        };
        if entry & (BEYOND | low) != 0 || (entry & NO_EXECUTE != 0 && !nx) {
            return Err(walk.fault(true, true));
        }
        if walk.denied(entry) {
            return Err(walk.fault(true, false));
        }
        let updated = entry | ACCESSED | if leaf && walk.write { DIRTY } else { 0 };
        if updated != entry && memory.update(at, entry, updated) == Some(false) {
            // Another vCPU changed the entry since it was read: read it again,
            // as the processor's locked update does.
            continue;
        }
        if leaf {
            let offset = (1 << shift) - 1;
            return Ok((entry & ADDRESS & !offset | address & offset, entry, shift));
        }
        table = entry & ADDRESS;
        level -= 1;
    }
}

fn narrow(
    state: &State,
    memory: &Memory,
    address: u64,
    walk: &Walk,
) -> Result<(u64, u64, u32), u64> {
    let at = (state.cr3 & 0xffff_f000) + 4 * (address >> 22 & 0x3ff);
    loop {
        let directory = u64::from(memory.read32(at).unwrap_or(0));
        if directory & PRESENT == 0 {
            return Err(walk.fault(false, false));
        }
        if directory & LARGE != 0 && state.cr4 & CR4_PSE != 0 {
            if directory & 1 << 21 != 0 {
                return Err(walk.fault(true, true));
            }
            if walk.denied(directory) {
                return Err(walk.fault(true, false));
            }
            if !mark(memory, at, directory, walk.write) {
                continue;
            }
            let high = (directory >> 13 & 0xff) << 32;
            return Ok((
                high | directory & 0xffc0_0000 | address & 0x3f_ffff,
                directory,
                22,
            ));
        }
        let table = directory & 0xffff_f000;
        let at_entry = table + 4 * (address >> 12 & 0x3ff);
        let entry = u64::from(memory.read32(at_entry).unwrap_or(0));
        if entry & PRESENT == 0 {
            return Err(walk.fault(false, false));
        }
        if walk.denied(directory) || walk.denied(entry) {
            return Err(walk.fault(true, false));
        }
        if !mark(memory, at, directory, false) || !mark(memory, at_entry, entry, walk.write) {
            continue;
        }
        return Ok((entry & 0xffff_f000 | address & 0xfff, entry, 12));
    }
}

fn mark(memory: &Memory, at: u64, entry: u64, write: bool) -> bool {
    let updated = entry | ACCESSED | if write { DIRTY } else { 0 };
    updated == entry || memory.update32(at, entry as u32, updated as u32) != Some(false)
}
