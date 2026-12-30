use std::{path::PathBuf, sync::Arc};
use thufur_svga_device as library;
use thufur_vmm::{
    Error, Result,
    device::{
        display::{self as seam, Board, Guest, Native, Request},
        pci::{Identity, PciBus, Rom, VMWARE},
    },
    host::display::Sender,
    report::{self, Source},
    tree::Tree,
};
use thufur_vmm_protocol as protocol;

mod adapter;
mod extension;
mod fifo;
mod host;
mod lock;
mod pages;
mod vram;

pub use adapter::{State, Svga};
pub use fifo::Fifo;
pub use pages::Pages;
pub use vram::Vram;

/// Thufur's own vendor, since Chromium's software rendering list disables
/// every GPU feature for VMware's on Windows.
pub const IDENTITY: Identity = Identity {
    vendor: 0x5448,
    device: 0x0406,
    revision: 0,
    class: 0x03_0000,
    subsystem_vendor: 0x5448,
    subsystem: 0x0406,
};
pub const IDENTITY_VMWARE: Identity = Identity {
    vendor: VMWARE,
    subsystem_vendor: VMWARE,
    ..IDENTITY
};
pub const IDENTITY_II: Identity = Identity {
    device: 0x0405,
    subsystem: 0x0405,
    ..IDENTITY_VMWARE
};
const VRAM_SIZE: u64 = 8192 * 8192 * 4;
const GART_PAGE: u64 = 4096;

fn forward_report(device: library::Report) {
    let source = match device.origin {
        library::Origin::Device => Source::Graphics,
        library::Origin::Backend => Source::Backend,
    };
    let severity = match device.severity {
        library::Severity::Warning => report::Severity::Warning,
        library::Severity::Error => report::Severity::Error,
    };
    report::report(source, severity, device.message, device.detail);
}

/// Enables the device library's trace points that a comma-separated list
/// names; a trailing `*` matches a prefix. Each prints to standard error.
pub fn trace(patterns: &str) -> Result<()> {
    library::trace(patterns, true).map_err(Error::Config)
}

#[derive(Clone)]
pub struct Card {
    pub model: Model,
    pub backend: PathBuf,
    pub memory_mb: u32,
    pub auto_resize: bool,
    pub leases: Option<Arc<Sender>>,
    pub native: Option<Native>,
}

#[derive(Clone)]
pub enum Model {
    Svga3 { vmware: bool },
    Svga2 { rom: Arc<Rom>, objects: bool },
}

impl Model {
    fn identity(&self) -> Identity {
        match self {
            Self::Svga3 { vmware: false } => IDENTITY,
            Self::Svga3 { vmware: true } => IDENTITY_VMWARE,
            Self::Svga2 { .. } => IDENTITY_II,
        }
    }
}

pub struct Adapters;

impl seam::Adapters for Adapters {
    fn card(&self, request: Request) -> Result<Arc<dyn seam::Card>> {
        let model = match request.board {
            Board::Mmio { identity } => Model::Svga3 {
                vmware: identity == protocol::Identity::Vmware,
            },
            // VMware's own Windows drivers take guest-backed objects once
            // offered, and the device serves those for Thufur's driver and
            // Mesa alone: XP's display stays black and 8.1's driver stops the
            // boot. BlackBerry 10 keeps the device it was made for too.
            Board::Vga { vga_bios } => Model::Svga2 {
                rom: vga_bios,
                objects: request.guest == protocol::Guest::Other,
            },
        };
        Ok(Arc::new(Card {
            model,
            backend: request.options.backend.clone(),
            memory_mb: request.options.graphics_memory_mib,
            auto_resize: request.options.auto_resize,
            leases: request.leases,
            native: Some(request.native),
        }))
    }
}

impl seam::Card for Card {
    fn identity(&self) -> Identity {
        self.model.identity()
    }

    fn attach(
        &self,
        pci: &mut PciBus,
        tree: &mut Tree,
        slot: u8,
        guest: &Arc<dyn Guest>,
    ) -> Result<Arc<dyn seam::Adapter>> {
        let options = Options {
            guest: Arc::clone(guest),
            card: self.clone(),
        };
        Ok(pci.attach::<Svga>(tree, slot, options)?)
    }
}

pub struct Options {
    pub guest: Arc<dyn Guest>,
    pub card: Card,
}
