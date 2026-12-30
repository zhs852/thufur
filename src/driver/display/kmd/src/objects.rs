#![forbid(unsafe_code)]
use crate::{
    page_table::Root,
    protocol::{node::Node, registers::MAX_CONTEXTS},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Full,
    Invalid,
    InUse,
}

#[derive(Clone, Copy, Default)]
struct Process {
    active: bool,
    devices: u32,
    tag: u32,
}

pub struct Device {
    process: u32,
    active: bool,
    allocations: u32,
    contexts: [u64; MAX_CONTEXTS as usize / 64],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    pub space: u32,
    pub node: Node,
    pub root: Option<Root>,
}

pub struct Objects {
    processes: [Process; MAX_CONTEXTS as usize],
    contexts: [Option<Context>; MAX_CONTEXTS as usize],
    traditional: [u64; MAX_CONTEXTS as usize / 64],
    next_tag: u32,
}

impl Default for Objects {
    fn default() -> Self {
        Self::new()
    }
}

impl Objects {
    pub const fn new() -> Self {
        Self {
            processes: [Process {
                active: false,
                devices: 0,
                tag: 0,
            }; MAX_CONTEXTS as usize],
            contexts: [None; MAX_CONTEXTS as usize],
            traditional: [0; MAX_CONTEXTS as usize / 64],
            next_tag: 1,
        }
    }

    pub fn create_process(&mut self) -> Result<u32, Error> {
        if self.next_tag == 0 {
            return Err(Error::Full);
        }
        let (id, p) = self
            .processes
            .iter_mut()
            .enumerate()
            .find(|(_, p)| !p.active)
            .ok_or(Error::Full)?;
        p.active = true;
        p.tag = self.next_tag;
        self.next_tag = self.next_tag.checked_add(1).unwrap_or(0);
        Ok(id as u32)
    }

    pub fn process_tag(&self, space: u32) -> Option<u32> {
        self.processes
            .get(space as usize)
            .filter(|p| p.active)
            .map(|p| p.tag)
    }

    pub fn destroy_process(&mut self, id: u32) -> Result<(), Error> {
        let p = self
            .processes
            .get_mut(id as usize)
            .filter(|p| p.active)
            .ok_or(Error::Invalid)?;
        if p.devices != 0 {
            return Err(Error::InUse);
        }
        p.active = false;
        Ok(())
    }

    pub fn create_device(&mut self, process: u32) -> Result<Device, Error> {
        let p = self
            .processes
            .get_mut(process as usize)
            .filter(|p| p.active)
            .ok_or(Error::Invalid)?;
        p.devices = p.devices.checked_add(1).ok_or(Error::Full)?;
        Ok(Device {
            process,
            active: true,
            allocations: 0,
            contexts: [0; MAX_CONTEXTS as usize / 64],
        })
    }

    pub fn destroy_device(&mut self, device: &mut Device) -> Result<(), Error> {
        if !device.active {
            return Err(Error::Invalid);
        }
        if device.allocations != 0 || device.contexts.iter().any(|bits| *bits != 0) {
            return Err(Error::InUse);
        }
        let p = self
            .processes
            .get_mut(device.process as usize)
            .filter(|p| p.active && p.devices != 0)
            .ok_or(Error::Invalid)?;
        p.devices -= 1;
        device.active = false;
        Ok(())
    }

    pub fn create_context(&mut self, device: &mut Device, node: Node) -> Result<u32, Error> {
        if !device.active {
            return Err(Error::Invalid);
        }
        let (id, context) = self
            .contexts
            .iter_mut()
            .enumerate()
            .find(|(_, context)| context.is_none())
            .ok_or(Error::Full)?;
        *context = Some(Context {
            space: device.process,
            node,
            root: None,
        });
        device.contexts[id / 64] |= 1 << (id % 64);
        Ok(id as u32)
    }

    pub fn context(&self, id: u32) -> Option<Context> {
        self.contexts.get(id as usize).copied().flatten()
    }

    pub fn set_traditional(&mut self, id: u32) {
        if self.context(id).is_some() {
            self.traditional[id as usize / 64] |= 1 << (id % 64);
        }
    }

    pub fn traditional(&self, id: u32) -> bool {
        self.traditional
            .get(id as usize / 64)
            .is_some_and(|bits| bits & 1 << (id % 64) != 0)
    }

    pub fn next_context(&self, from: u32) -> Option<(u32, Context)> {
        self.contexts
            .get(from as usize..)?
            .iter()
            .enumerate()
            .find_map(|(offset, context)| context.map(|c| (from + offset as u32, c)))
    }

    /// Record a validated root only after the device binding has succeeded.
    pub fn set_root(&mut self, id: u32, space: u32, root: Root) -> Result<(), Error> {
        let context = self
            .contexts
            .get_mut(id as usize)
            .and_then(Option::as_mut)
            .filter(|c| c.space == space)
            .ok_or(Error::Invalid)?;
        context.root = Some(root);
        Ok(())
    }

    pub fn retain_allocations(&mut self, device: &mut Device, count: u32) -> Result<(), Error> {
        if !device.active {
            return Err(Error::Invalid);
        }
        device.allocations = device.allocations.checked_add(count).ok_or(Error::Full)?;
        Ok(())
    }

    pub fn release_allocations(&mut self, device: &mut Device, count: u32) -> Result<(), Error> {
        if !device.active {
            return Err(Error::Invalid);
        }
        device.allocations = device
            .allocations
            .checked_sub(count)
            .ok_or(Error::Invalid)?;
        Ok(())
    }

    pub fn destroy_context(&mut self, device: &mut Device, id: u32) -> Result<(), Error> {
        let context = self
            .contexts
            .get_mut(id as usize)
            .filter(|context| context.is_some())
            .ok_or(Error::Invalid)?;
        let bits = &mut device.contexts[id as usize / 64];
        let bit = 1 << (id % 64);
        if *bits & bit == 0 {
            return Err(Error::Invalid);
        }
        *context = None;
        *bits &= !bit;
        self.traditional[id as usize / 64] &= !bit;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_address_spaces_do_not_inherit_process_permissions() {
        let mut objects = Objects::new();
        let space = objects.create_process().unwrap();
        let first = objects.process_tag(space).unwrap();
        objects.destroy_process(space).unwrap();
        assert_eq!(objects.process_tag(space), None);
        assert_eq!(objects.create_process(), Ok(space));
        assert_ne!(objects.process_tag(space), Some(first));
    }
    #[test]
    fn context_snapshots_keep_confirmed_roots_and_clear_reused_ids() {
        let mut objects = Objects::new();
        let a = objects.create_process().unwrap();
        let b = objects.create_process().unwrap();
        let mut first = objects.create_device(a).unwrap();
        let mut second = objects.create_device(b).unwrap();
        let c = objects.create_context(&mut first, Node::Render).unwrap();
        let d = objects.create_context(&mut second, Node::Copy).unwrap();
        let root = Root {
            address: 65536,
            entries: 1,
        };
        assert_eq!(
            objects.context(c),
            Some(Context {
                space: a,
                node: Node::Render,
                root: None
            })
        );
        objects.set_root(c, a, root).unwrap();
        assert_eq!(objects.set_root(c, b, Root::default()), Err(Error::Invalid));
        assert_eq!(
            objects.context(c),
            Some(Context {
                space: a,
                node: Node::Render,
                root: Some(root)
            })
        );
        assert_eq!(objects.next_context(c).map(|(id, _)| id), Some(c));
        assert_eq!(
            objects.next_context(c + 1),
            Some((
                d,
                Context {
                    space: b,
                    node: Node::Copy,
                    root: None
                }
            ))
        );
        objects.destroy_context(&mut first, c).unwrap();
        assert_eq!(objects.context(c), None);
        assert_eq!(objects.set_root(c, a, root), Err(Error::Invalid));
        assert_eq!(objects.next_context(c).map(|(id, _)| id), Some(d));
        assert_eq!(objects.create_context(&mut second, Node::Copy), Ok(c));
        assert_eq!(
            objects.context(c),
            Some(Context {
                space: b,
                node: Node::Copy,
                root: None
            })
        );
        objects.destroy_context(&mut second, c).unwrap();
        objects.destroy_context(&mut second, d).unwrap();
        assert_eq!(objects.next_context(0), None);
        objects.destroy_device(&mut first).unwrap();
        objects.destroy_device(&mut second).unwrap();
        objects.destroy_process(a).unwrap();
        objects.destroy_process(b).unwrap();
    }
}
