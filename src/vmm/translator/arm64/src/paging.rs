//! The guest's granule and block size determine which cached translations a
//! TLBI covers.
use super::*;

const PA: u64 = (1 << 48) - 1;
const AF: u64 = 1 << 10;
const USER: u64 = 1 << 6;
const READ_ONLY: u64 = 1 << 7;
const NON_GLOBAL: u64 = 1 << 11;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const WXN: u64 = 1 << 19;

const ADDRESS: u64 = 0;
const TRANSLATION: u64 = 4;
const ACCESS_FLAG: u64 = 8;
const PERMISSION: u64 = 12;
const TABLE_ABORT: u64 = 0x14;

pub(super) fn abort(user: bool, access: Access, status: u64) -> u64 {
    let ec = match access {
        Access::Execute => 0x20,
        _ => 0x24,
    } | u64::from(!user);
    (ec << 26) | (1 << 25) | (u64::from(access == Access::Write) << 6) | status
}

pub(super) fn walk(
    regs: &Registers,
    memory: &Memory,
    address: u64,
    access: Access,
) -> Result<Mapping, u64> {
    translate(regs, memory, address, access, regs.user()).map(|(mapping, _)| mapping)
}

// AT also needs the leaf descriptor to report the memory attributes in PAR_EL1.
pub(super) fn translate(
    regs: &Registers,
    memory: &Memory,
    address: u64,
    access: Access,
    unprivileged: bool,
) -> Result<(Mapping, u64), u64> {
    let fault = |status| abort(regs.user(), access, status);
    if regs.sctlr & 1 == 0 {
        if address > PA {
            return Err(fault(ADDRESS));
        }
        return Ok((
            Mapping {
                physical: address,
                global: false,
                size: PAGE_BITS,
            },
            0,
        ));
    }
    let upper = (address >> 55 & 1) as usize;
    let control = regs.tcr >> (upper * 16);
    let va_bits = 64 - (control as u32 & 63);
    let granule: u32 = match (upper, control >> 14 & 3) {
        (0, 0) | (1, 2) => 12,
        (0, 2) | (1, 1) => 14,
        (0, 1) | (1, 3) => 16,
        _ => return Err(fault(TRANSLATION)),
    };
    let tbi = regs.tcr & (1 << (37 + upper)) != 0;
    let high = if upper == 1 { !address } else { address };
    let limit = if tbi { (1 << 56) - 1 } else { u64::MAX };
    if !(25..=48).contains(&va_bits) || (high & limit) >> va_bits != 0 {
        return Err(fault(ADDRESS));
    }
    if control & (1 << 7) != 0 {
        return Err(fault(TRANSLATION));
    }

    let pa_bits = [32, 36, 40, 42, 44, 48, 48, 48][(regs.tcr >> 32 & 7) as usize];
    let stride = granule - 3;
    let start = 4 - (va_bits - granule).div_ceil(stride);
    let mut bits = va_bits - granule - stride * (3 - start);
    let mut table = regs.ttbr[upper] & PA & (u64::MAX << (bits + 3));
    let mut deny_user = false;
    let mut read_only = false;
    let mut no_execute = false;
    for level in start..=3 {
        let fail = |status| fault(status | u64::from(level));
        let shift = granule + (3 - level) * stride;
        if table >> pa_bits != 0 {
            return Err(fail(ADDRESS));
        }
        let index = (address >> shift) & ((1 << bits) - 1);
        let entry = memory
            .read(table + index * 8)
            .ok_or_else(|| fail(TABLE_ABORT))?;
        let page = entry & 2 != 0;
        if entry & 1 == 0 || (!page && (level == 0 || level == 3 || (level == 1 && granule != 12)))
        {
            return Err(fail(TRANSLATION));
        }
        table = entry & PA & (u64::MAX << granule);
        if page && level != 3 {
            bits = stride;
            deny_user |= entry & (1 << 61) != 0;
            read_only |= entry & (1 << 62) != 0;
            no_execute |= entry & (1 << (59 + u32::from(unprivileged))) != 0;
            continue;
        }
        let offset = (1 << shift) - 1;
        if table >> pa_bits != 0 {
            return Err(fail(ADDRESS));
        }
        if table & offset != 0 {
            return Err(fail(TRANSLATION));
        }
        if entry & AF == 0 {
            return Err(fail(ACCESS_FLAG));
        }
        let user = !deny_user && entry & USER != 0;
        let writable = !read_only && entry & READ_ONLY == 0;
        no_execute |= if unprivileged {
            entry & UXN != 0
        } else {
            entry & PXN != 0 || (user && writable)
        };
        no_execute |= writable && regs.sctlr & WXN != 0;
        if (unprivileged && !user)
            || (access == Access::Write && !writable)
            || (access == Access::Execute && no_execute)
        {
            return Err(fail(PERMISSION));
        }
        return Ok((
            Mapping {
                physical: table | (address & offset),
                global: entry & NON_GLOBAL == 0,
                size: shift,
            },
            entry,
        ));
    }
    unreachable!("a level 3 descriptor cannot point to another table")
}
