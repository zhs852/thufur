use crate::base::*;
use std::{cell::Cell, collections::BTreeMap};
use thufur_driver_protocol::registers as ext;

#[derive(Clone, Copy)]
pub struct Grant {
    pub process: u32,
    pub access: u32,
}

pub struct Object {
    pub owner: u32,
    pub grants: Vec<Grant>,
}

impl Object {
    fn grant(&self, process: u32) -> Option<usize> {
        self.grants
            .iter()
            .position(|grant| grant.process == process)
    }
}

fn table(kind: u32) -> usize {
    (kind - ext::OBJECT_MOB) as usize
}

const ANSWERS: usize = 256;

/// What a process may do with an object: the table and ID with a mark that
/// the answer is set, the process, and its access.
type Answer = (u64, u32, u32);

/// Caches recent ownership answers since every surface a draw uses checks access.
pub struct Objects {
    tables: [BTreeMap<u32, Object>; 2],
    answers: [Cell<Answer>; ANSWERS],
}

impl Default for Objects {
    fn default() -> Self {
        Self {
            tables: Default::default(),
            answers: std::array::from_fn(|_| Cell::default()),
        }
    }
}

impl Objects {
    pub fn table(&self, table: usize) -> &BTreeMap<u32, Object> {
        &self.tables[table]
    }

    pub fn table_mut(&mut self, table: usize) -> &mut BTreeMap<u32, Object> {
        self.answers = std::array::from_fn(|_| Cell::default());
        &mut self.tables[table]
    }

    fn access(&self, table: usize, id: u32, process: u32) -> Option<u32> {
        let key = 1 << 33 | (table as u64) << 32 | u64::from(id);
        let answer = &self.answers[(id as usize ^ table << 7) % ANSWERS];
        let (asked, by, access) = answer.get();
        if asked == key && by == process {
            return Some(access);
        }
        let object = self.tables[table].get(&id)?;
        let access = if object.owner == process {
            u32::MAX
        } else {
            object
                .grant(process)
                .map_or(0, |at| object.grants[at].access)
        };
        answer.set((key, process, access));
        Some(access)
    }
}

impl State {
    fn object_access(&self, kind: u32, id: u32, required: u32) -> bool {
        let Some(process) = self.command_process() else {
            return true;
        };
        self.ext()
            .objects
            .access(table(kind), id, process)
            .is_some_and(|access| access & required == required)
    }

    pub fn extension_access(&self, kind: u32, id: u32) -> bool {
        self.object_access(kind, id, ext::ACCESS_READ)
    }

    pub fn extension_write_access(&mut self, kind: u32, id: u32) -> bool {
        let allowed = self.object_access(kind, id, ext::ACCESS_READ_WRITE);
        if !allowed {
            self.command_memory_fault();
        }
        allowed
    }

    pub fn extension_context_access(&self, id: u32) -> bool {
        let Some(process) = self.command_process() else {
            return true;
        };
        self.ext()
            .contexts
            .get(id as usize)
            .is_some_and(|c| c.defined && c.process == process)
    }

    pub fn extension_object_forget(&mut self, kind: u32, id: u32) {
        if let Some(e) = self.extension.as_deref_mut() {
            e.objects.table_mut(table(kind)).remove(&id);
        }
    }

    pub fn extension_objects_clear(&mut self) {
        if let Some(e) = self.extension.as_deref_mut() {
            (0..2).for_each(|table| e.objects.table_mut(table).clear());
            e.objects_loaded = false;
        }
    }

    pub fn extension_object_command(&mut self, cmd: u32, data: &[u8]) -> u32 {
        if data.len() != if cmd == ext::OBJECT_OWNER { 12 } else { 16 } {
            return ext::FAULT_COMMAND;
        }
        let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let (kind, id, process) = (word(0), word(4), word(8));
        let defined = match kind {
            ext::OBJECT_MOB => self.mob(id).is_some(),
            ext::OBJECT_SURFACE => self.surface_lookup(id).is_some(),
            _ => false,
        };
        if !defined {
            return ext::FAULT_COMMAND;
        }
        let objects = self.ext_mut().objects.table_mut(table(kind));
        if cmd == ext::OBJECT_OWNER {
            if objects.contains_key(&id) {
                return ext::FAULT_COMMAND;
            }
            objects.insert(
                id,
                Object {
                    owner: process,
                    grants: Vec::new(),
                },
            );
        } else {
            let access = word(12);
            let Some(object) = objects.get_mut(&id).filter(|_| {
                matches!(
                    access,
                    ext::ACCESS_NONE | ext::ACCESS_READ | ext::ACCESS_READ_WRITE
                )
            }) else {
                return ext::FAULT_COMMAND;
            };
            match (object.grant(process), access) {
                (Some(at), ext::ACCESS_NONE) => {
                    object.grants.remove(at);
                }
                (Some(at), _) => object.grants[at].access = access,
                (None, ext::ACCESS_NONE) => {}
                (None, _) if object.grants.len() == ext::MAX_CONTEXTS as usize => {
                    return ext::FAULT_MEMORY;
                }
                (None, _) => object.grants.push(Grant { process, access }),
            }
        }
        self.dx_sampling_invalidate(u32::MAX);
        0
    }

    pub(super) fn objects_save(&self, f: &mut Stream) -> Io {
        let e = self.ext();
        for c in &e.contexts {
            f.put(c.process.into(), 4);
        }
        for objects in [e.objects.table(0), e.objects.table(1)] {
            f.put(objects.len() as u64, 4);
            for (&id, object) in objects {
                f.put(id.into(), 4);
                f.put(object.owner.into(), 4);
                f.put(object.grants.len() as u64, 4);
                for grant in &object.grants {
                    f.put(grant.process.into(), 4);
                    f.put(grant.access.into(), 4);
                }
            }
        }
        f.status()
    }

    pub(super) fn objects_load(&mut self, f: &mut Stream) -> Io {
        if !self.ext().negotiated {
            return Err(-libc::EINVAL);
        }
        self.extension_objects_clear();
        let e = self.ext_mut();
        for c in &mut e.contexts {
            let process = f.get32();
            if !c.defined && process != 0 {
                return Err(-libc::EINVAL);
            }
            c.process = process;
        }
        for (table, kind) in [VMSVGA_OTABLE_MOB, VMSVGA_OTABLE_SURFACE]
            .into_iter()
            .enumerate()
        {
            let objects = e.objects.table_mut(table);
            let limit = VMSVGA_OTABLE_MAX_BYTES / thufur_svga::memory::ENTRY_BYTES[kind as usize];
            let count = f.get32();
            if count > limit {
                return Err(-libc::EINVAL);
            }
            for _ in 0..count {
                let (id, owner) = (f.get32(), f.get32());
                let d3d12 = kind == VMSVGA_OTABLE_SURFACE && id >= super::d3d12::PLACED_IDS;
                if id >= limit && !d3d12 || objects.contains_key(&id) {
                    return Err(-libc::EINVAL);
                }
                let object = objects.entry(id).or_insert(Object {
                    owner,
                    grants: Vec::new(),
                });
                let grants = f.get32();
                if grants > ext::MAX_CONTEXTS {
                    return Err(-libc::EINVAL);
                }
                for _ in 0..grants {
                    let (process, access) = (f.get32(), f.get32());
                    if !matches!(access, ext::ACCESS_READ | ext::ACCESS_READ_WRITE)
                        || object.grant(process).is_some()
                    {
                        return Err(-libc::EINVAL);
                    }
                    object.grants.push(Grant { process, access });
                }
            }
        }
        e.objects_loaded = true;
        f.status()
    }
}
