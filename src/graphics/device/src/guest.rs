mod commands;
mod context;
mod dispatch;
pub mod dx;
mod gart;
pub mod memory;
pub mod residency;
pub use residency::cache_id;
mod screens;
mod segment;
mod shaders;
pub mod sm5;
mod surfaces;
mod vertices;
pub mod wire;

use crate::base::*;
use dx::DxContext;
use memory::{Mob, ObjectTable};
use sm5::Sm5;
use std::collections::{BTreeSet, HashSet};
use wire::TableEntry;

const TABLES: usize = VMSVGA_OTABLE_COUNT as usize;

#[derive(Default)]
pub struct GuestBacked {
    tables: [ObjectTable; TABLES],
    mobs: IdMap<Mob>,
    segment_ranges: thufur_svga::Index,
    surface_bindings: IdMap<BTreeSet<u32>>,
    contexts: HashSet<u32>,
    /// Each global shader's host slot + 1.
    shaders: IdMap<u32>,
    dx_contexts: IdMap<Box<DxContext>>,
    sm5: Option<Sm5>,
    /// Bytes of memory objects in ordinary RAM and in the shared segment.
    mob_bytes: [u64; 2],
    gart: Option<Vec<u64>>,
}

impl State {
    pub fn gb(&self) -> Option<&GuestBacked> {
        self.gb.as_deref()
    }

    pub fn gb_mut(&mut self) -> Option<&mut GuestBacked> {
        self.gb.as_deref_mut()
    }

    fn objects(&mut self) -> &mut GuestBacked {
        self.gb_mut()
            .expect("guest-backed commands define their tables first")
    }

    fn gb_init(&mut self) {
        self.gb.get_or_insert_default();
    }

    pub fn gb_clear(&mut self) {
        if self.gb.is_none() {
            return;
        }
        if self.svga3 {
            let _ = self.aperture_map(&[]);
        }
        // Contexts release backend objects, so they go while the device stands.
        let contexts = std::mem::take(&mut self.objects().dx_contexts);
        contexts
            .into_values()
            .for_each(|context| self.dx_release(*context));
        self.gb = None;
    }

    pub fn sm5(&self) -> Option<&Sm5> {
        self.gb()?.sm5.as_ref()
    }

    pub fn sm5_mut(&mut self) -> Option<&mut Sm5> {
        self.gb_mut()?.sm5.as_mut()
    }

    pub fn sm5_init(&mut self) -> Option<&mut Sm5> {
        if self.gb().is_some_and(|gb| gb.sm5.is_none()) {
            let backend = self.shared_backend();
            self.objects().sm5 = Some(Sm5::new(backend));
        }
        self.sm5_mut()
    }

    pub fn entry<T: TableEntry>(&mut self, id: u32) -> Option<T> {
        self.table_offset(T::TABLE, id, false)
            .map(|at| T::read(&self.table(T::TABLE)[at..]))
    }

    /// An entry of a resident object, also while its table is detached.
    pub fn resident<T: TableEntry>(&mut self, id: u32) -> Option<T> {
        self.table_offset(T::TABLE, id, true)
            .map(|at| T::read(&self.table(T::TABLE)[at..]))
    }

    pub fn store<T: TableEntry>(&mut self, id: u32, entry: &T) {
        if let Some(at) = self.table_offset(T::TABLE, id, true) {
            let table = &mut self.objects().tables[T::TABLE as usize].data;
            table[at..at + size_of::<T>()].copy_from_slice(entry.bytes());
        }
    }

    fn table(&self, kind: u32) -> &[u8] {
        self.gb().map_or(&[], |gb| &gb.tables[kind as usize].data)
    }
}
