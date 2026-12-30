//! System-memory DX context backing survives VidMm's local-segment eviction.
use super::*;
use crate::protocol::svga::{Command, DX_CONTEXT_BYTES};

pub(super) struct Backing {
    pub(super) mob: u32,
    memory: Memory,
}

pub(super) struct Contexts {
    slots: Memory,
}

impl Contexts {
    pub(super) fn new(owner: &Owner) -> Result<Self, NTSTATUS> {
        Ok(Self {
            slots: owner.memory(MAX_CONTEXTS as usize * size_of::<*mut Backing>())?,
        })
    }

    fn slot(&self, id: u32) -> *mut *mut Backing {
        assert!(id < MAX_CONTEXTS);
        // SAFETY: The zeroed, aligned allocation contains exactly this many
        // pointer slots. The execution lock serializes every slot access.
        unsafe {
            self.slots
                .bytes()
                .as_ptr()
                .cast::<*mut Backing>()
                .add(id as usize)
                .cast_mut()
        }
    }

    pub(super) fn get(&self, id: u32) -> Option<&Backing> {
        // SAFETY: A nonnull slot owns its initialized allocation until remove.
        unsafe { (*self.slot(id)).as_ref() }
    }

    fn insert(&mut self, id: u32, backing: *mut Backing) {
        assert!(self.get(id).is_none());
        // SAFETY: This unpublished slot takes ownership of the allocation.
        unsafe { self.slot(id).write(backing) };
    }

    fn remove(&mut self, id: u32) {
        // SAFETY: The caller joined native users before releasing the backing.
        unsafe {
            let slot = self.slot(id);
            let backing = slot.replace(ptr::null_mut());
            if !backing.is_null() {
                super::super::free(backing);
            }
        }
    }
}

impl Drop for Contexts {
    fn drop(&mut self) {
        for id in 0..MAX_CONTEXTS {
            self.remove(id);
        }
    }
}

impl Owner {
    pub(super) fn define_dx_state(&self, id: u32, restarting: bool) -> Result<(), NTSTATUS> {
        if self.with(Node::Render, |s| {
            s.shared
                .resources
                .as_ref()
                .unwrap()
                .dx_state
                .get(id)
                .is_none()
        }) {
            let memory = self.memory(DX_CONTEXT_BYTES)?;
            let mut mob = self.mob_id()?;
            if id == 0 && mob == 0 {
                // The native DX OTable reserves the all-zero entry as absent.
                mob = match self.mob_id() {
                    Ok(mob) => mob,
                    Err(error) => {
                        self.release_mob_id(0);
                        return Err(error);
                    }
                };
                self.release_mob_id(0);
            }
            // SAFETY: This private owner is published only under the state lock.
            let backing = match super::super::allocate(Backing { mob, memory }) {
                Ok(backing) => backing,
                Err(error) => {
                    self.release_mob_id(mob);
                    return Err(error);
                }
            };
            self.with(Node::Render, |s| {
                s.shared
                    .resources
                    .as_mut()
                    .unwrap()
                    .dx_state
                    .insert(id, backing)
            });
        }
        let (mob, physical) = self.with(Node::Render, |s| {
            let b = s
                .shared
                .resources
                .as_ref()
                .unwrap()
                .dx_state
                .get(id)
                .unwrap();
            (b.mob, b.memory.physical)
        });
        let ticket = self.internal_mode(0, restarting, |out| {
            let n = Command::DefineMob {
                id: mob,
                physical,
                bytes: DX_CONTEXT_BYTES as u32,
            }
            .encode(out)
            .ok_or(THUFUR_INVALID)?;
            let m = Command::DefineContext(id)
                .encode(&mut out[n..])
                .ok_or(THUFUR_INVALID)?;
            Command::BindContext {
                id,
                mob,
                valid: false,
            }
            .encode(&mut out[n + m..])
            .map(|k| n + m + k)
            .ok_or(THUFUR_INVALID)
        })?;
        self.internal_wait(ticket)
    }

    pub(super) fn save_dx_states(&self) -> Result<(), NTSTATUS> {
        let mut next = 0;
        while let Some((id, context)) =
            self.with(Node::Render, |s| s.shared.objects.next_context(next))
        {
            next = id + 1;
            if context.node != Node::Render {
                continue;
            }
            self.internal_wait(self.internal_mode(0, true, |out| {
                Command::ReadContext(id).encode(out).ok_or(THUFUR_INVALID)
            })?)?;
        }
        self.internal_wait(self.internal_mode(0, true, |out| {
            let mut n = 0;
            for kind in [
                crate::protocol::svga::Table::Mob,
                crate::protocol::svga::Table::Surface,
                crate::protocol::svga::Table::DxContext,
            ] {
                n += Command::ReadObjectTable(kind)
                    .encode(&mut out[n..])
                    .ok_or(THUFUR_INVALID)?;
            }
            Ok(n)
        })?)
    }

    pub(in crate::bindings) fn discard_dx_state(&self, id: u32) {
        let mob = self.with(Node::Render, |s| {
            let states = &mut s.shared.resources.as_mut().unwrap().dx_state;
            let mob = states.get(id).map(|b| b.mob);
            states.remove(id);
            mob
        });
        if let Some(mob) = mob {
            self.release_mob_id(mob);
        }
    }

    pub(in crate::bindings) fn dx_context(&self, id: u32, create: bool) -> Result<(), NTSTATUS> {
        let result = if create {
            self.define_dx_state(id, false)
        } else {
            let mob = self.with(Node::Render, |s| {
                s.shared
                    .resources
                    .as_ref()
                    .unwrap()
                    .dx_state
                    .get(id)
                    .unwrap()
                    .mob
            });
            (|| {
                self.internal_wait(self.internal(0, |out| {
                    let n = Command::DestroyContext(id)
                        .encode(out)
                        .ok_or(THUFUR_INVALID)?;
                    Command::DestroyMob(mob)
                        .encode(&mut out[n..])
                        .map(|m| n + m)
                        .ok_or(THUFUR_INVALID)
                })?)?;
                self.discard_dx_state(id);
                Ok(())
            })()
        };
        if result.is_err() {
            self.fail_global_objects();
        }
        result
    }

    pub(in crate::bindings) fn traditional_context(
        &self,
        id: u32,
        create: bool,
        restarting: bool,
    ) -> Result<(), NTSTATUS> {
        let command = if create {
            Command::DefineTraditionalContext(id)
        } else {
            Command::DestroyTraditionalContext(id)
        };
        let result = self
            .internal_mode(0, restarting, |out| {
                command.encode(out).ok_or(THUFUR_INVALID)
            })
            .and_then(|ticket| self.internal_wait(ticket));
        if result.is_err() {
            self.fail_global_objects();
        }
        result
    }
}
