use crate::{
    Error, Result,
    memory::Memory,
    snapshot::{self, Snapshot},
};
use std::sync::Arc;
use vm_fdt::FdtWriter;

/// Anything that keeps a device still while its memory is written.
pub trait Keep {}

impl<T> Keep for T {}

pub struct Saved<'a> {
    pub state: Vec<u8>,
    pub memory: Vec<Memory>,
    /// Holds the device until the memory is written.
    pub hold: Option<Box<dyn Keep + 'a>>,
}

impl Saved<'_> {
    pub fn state(state: Vec<u8>) -> Self {
        Self {
            state,
            memory: Vec::new(),
            hold: None,
        }
    }
}

pub trait Section: Send + Sync {
    fn save(&self) -> Result<Saved<'_>>;
    fn restore(&self, state: &[u8], memory: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()>;
}

pub struct Snap<T>(pub Arc<T>);

impl<T: Snapshot + Send + Sync> Section for Snap<T> {
    fn save(&self) -> Result<Saved<'_>> {
        Ok(Saved::state(snapshot::encode(&self.0.save())?))
    }

    fn restore(&self, state: &[u8], _: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        self.0.restore(snapshot::decode(state)?)
    }
}

pub struct DeviceTree {
    /// Clock phandle for PrimeCell devices.
    pub clock: u32,
}

pub struct Dsdt {
    pub gsi: fn(u32) -> u32,
}

pub trait Describe: Send + Sync {
    fn device_tree(
        &self,
        _fdt: &mut FdtWriter,
        _tree: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        Ok(())
    }

    fn dsdt(&self, _aml: &mut Vec<u8>, _dsdt: &Dsdt) {}
}

/// Every device's section in the order a restore applies them: a device
/// after the bus that carries it, and an interrupt controller before the
/// devices that drive it.
#[derive(Default)]
pub struct Tree {
    sections: Vec<(String, Arc<dyn Section>)>,
    descriptions: Vec<Arc<dyn Describe>>,
}

pub struct Saving<'a> {
    pub sections: Vec<(String, Vec<u8>)>,
    pub memory: Vec<Memory>,
    _holds: Vec<Box<dyn Keep + 'a>>,
}

impl Tree {
    pub fn add(&mut self, path: String, section: Arc<dyn Section>) -> Result<()> {
        if self.sections.iter().any(|(other, _)| *other == path) {
            return Err(Error::Config(format!("two devices at {path}")));
        }
        self.sections.push((path, section));
        Ok(())
    }

    pub fn describe(&mut self, description: Arc<dyn Describe>) {
        self.descriptions.push(description);
    }

    pub fn descriptions(&self) -> &[Arc<dyn Describe>] {
        &self.descriptions
    }

    pub fn save(&self) -> Result<Saving<'_>> {
        let mut saving = Saving {
            sections: Vec::new(),
            memory: Vec::new(),
            _holds: Vec::new(),
        };
        for (path, section) in &self.sections {
            let saved = section
                .save()
                .map_err(|e| Error::State(format!("saving {path}: {e}")))?;
            saving.sections.push((path.clone(), saved.state));
            saving.memory.extend(saved.memory);
            saving._holds.extend(saved.hold);
        }
        Ok(saving)
    }

    pub fn restore(
        &self,
        sections: Vec<(String, Vec<u8>)>,
        memory: &mut dyn FnMut(&Memory) -> Result<()>,
    ) -> Result<()> {
        let same = sections.len() == self.sections.len()
            && sections
                .iter()
                .zip(&self.sections)
                .all(|((saved, _), (path, _))| saved == path);
        if !same {
            return Err(Error::State("saved with another device set".into()));
        }
        for ((path, state), (_, section)) in sections.into_iter().zip(&self.sections) {
            section
                .restore(&state, memory)
                .map_err(|e| Error::State(format!("restoring {path}: {e}")))?;
        }
        Ok(())
    }
}
