pub mod pcnet;
pub mod rtl8139;
pub mod vmxnet3;

use crate::{
    Result,
    host::net::{Adapter, Backend},
    memory::Memory,
    snapshot::{self, Snapshot},
    tree::{Saved, Section},
};
use std::sync::{Arc, MutexGuard};
use thufur_vmm_protocol::png::crc32;

pub trait NetworkAdapter: Adapter {
    fn connect(&self, backend: Arc<dyn Backend>);
    /// Plugs its cable in or pulls it out: the adapter reports the link as
    /// the chip does, and passes no frame while it is out.
    fn plug(&self, plugged: bool);
}

macro_rules! network_adapter {
    ($($adapter:ty),*) => {$(
        impl NetworkAdapter for $adapter {
            fn connect(&self, backend: Arc<dyn Backend>) {
                <$adapter>::connect(self, backend);
            }

            fn plug(&self, plugged: bool) {
                <$adapter>::plug(self, plugged);
            }
        }
    )*};
}

network_adapter!(pcnet::Pcnet, rtl8139::Rtl8139, vmxnet3::Vmxnet3);

/// An adapter whose state lives under the one lock the network's thread
/// takes to deliver frames into guest memory.
pub trait Locked: Snapshot + Send + Sync {
    type Inner: 'static;
    fn lock(&self) -> MutexGuard<'_, Self::Inner>;
    fn state(inner: &Self::Inner) -> Self::State;
}

/// An adapter's section: its state, saved under its lock, which it keeps
/// until RAM is written, so no frame arrives in memory the state does not
/// describe.
pub struct Held<T>(pub Arc<T>);

impl<T: Locked> Section for Held<T> {
    fn save(&self) -> Result<Saved<'_>> {
        let inner = self.0.lock();
        Ok(Saved {
            state: snapshot::encode(&T::state(&inner))?,
            memory: Vec::new(),
            hold: Some(Box::new(inner)),
        })
    }

    fn restore(&self, state: &[u8], _: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        self.0.restore(snapshot::decode(state)?)
    }
}
