use std::ffi::CStr;

pub const ENTRY_BYTES: [u32; 6] = [16, 64, 8, 16, 64, 8];
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Mob {
    pub base: u64,
    pub format: u32,
    pub bytes: u32,
}
impl Mob {
    pub fn entry(data: &[u8; 16]) -> Self {
        Self {
            base: u64::from_le_bytes(data[8..].try_into().unwrap()),
            format: u32::from_le_bytes(data[..4].try_into().unwrap()),
            bytes: u32::from_le_bytes(data[4..8].try_into().unwrap()),
        }
    }
    pub fn budget(self, resident: u64, replaced: u32, limit: u64) -> Option<u64> {
        if (self.bytes == 0) != (self.format == 7)
            || self.bytes > super::RESOURCE_BYTES
            || self.format > 7
        {
            return None;
        }
        resident
            .checked_sub(u64::from(replaced))?
            .checked_add(u64::from(self.bytes))
            .filter(|&total| total <= limit)
    }
}
pub fn entry_offset(kind: u32, id: u32, bytes: u32) -> Option<u32> {
    let size = *ENTRY_BYTES.get(kind as usize)?;
    let offset = u64::from(id) * u64::from(size);
    (offset + u64::from(size) <= u64::from(bytes)).then_some(offset as u32)
}
#[repr(C)]
#[derive(Default)]
pub struct ObjectCommand {
    pub mob: Mob,
    pub kind: u32,
    pub id: u32,
    pub valid: u32,
    pub grow: u32,
    pub redefine: u32,
}
pub fn object_command(cmd: u32, w: &[u32]) -> Result<ObjectCommand, &'static CStr> {
    let mut plan = ObjectCommand::default();
    if matches!(cmd, 1091 | 1115 | 1236) {
        let wide = cmd != 1091;
        if w.len() != if wide { 6 } else { 5 } || w[0] >= 6 {
            return Err(c"invalid object table definition");
        }
        plan.mob = Mob {
            base: u64::from(w[1]) | if wide { u64::from(w[2]) << 32 } else { 0 },
            bytes: w[2 + usize::from(wide)],
            format: w[4 + usize::from(wide)],
        };
        plan.valid = w[3 + usize::from(wide)];
        plan.kind = 1;
        plan.grow = u32::from(cmd == 1236);
        if plan.mob.bytes > 16 * 1024 * 1024 || plan.valid > plan.mob.bytes {
            return Err(c"object table exceeds local bounds");
        }
        if plan.grow == 0 && w[0] == 0 && !plan.valid.is_multiple_of(16) {
            return Err(c"imported memory object table has a partial entry");
        }
    } else if cmd == 1092 {
        if w.len() != 1 {
            return Err(c"object table is not defined");
        }
        plan.kind = 2;
    } else {
        let define = matches!(cmd, 1093 | 1135 | 1136);
        let wide = cmd != 1093;
        if !matches!(cmd, 1093 | 1094 | 1096 | 1135 | 1136)
            || w.len() != if define { if wide { 5 } else { 4 } } else { 1 }
        {
            return Err(c"invalid memory object command length");
        }
        plan.kind = if define {
            3
        } else if cmd == 1096 {
            5
        } else {
            4
        };
        plan.redefine = u32::from(cmd == 1136);
        if define {
            plan.mob = Mob {
                format: w[1],
                base: u64::from(w[2]) | if wide { u64::from(w[3]) << 32 } else { 0 },
                bytes: w[3 + usize::from(wide)],
            };
        }
    }
    plan.id = w[0];
    Ok(plan)
}
pub fn table_admit(plan: &ObjectCommand, bytes: u32, defined: bool) -> Result<(), &'static CStr> {
    if plan.grow != 0 && (!defined || plan.mob.bytes < bytes || plan.valid < bytes) {
        return Err(c"object table growth must retain the existing entries");
    }
    Ok(())
}

pub fn table_contents(kind: u32, data: &[u8], previous: Option<&[u8]>, live: bool) -> Option<bool> {
    if !(1..=5).contains(&kind) {
        return None;
    }
    let same = previous.is_some_and(|old| {
        let common = data.len().min(old.len());
        data[..common] == old[..common]
            && old
                .get(data.len()..)
                .unwrap_or_default()
                .iter()
                .all(|&byte| byte == 0)
    });
    if !same && !live {
        // Imported descriptors receive their type-specific validation.
        return Some(kind == 3);
    }
    let start = if same {
        previous.unwrap().len().min(data.len())
    } else {
        0
    };
    (data[start..].iter().all(|&byte| byte == 0) && (same || !live)).then_some(false)
}
