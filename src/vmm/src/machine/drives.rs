use super::{open, runtime::Disks};
use crate::{
    Error, Result,
    control::{Disc, Diskette},
    device::storage::{
        ahci::Ahci,
        ata::Removable,
        fdc::Fdc,
        ide::Ide,
        scsi::{Cdrom, Ejected},
    },
};
use std::{io, path::Path, sync::Arc};

#[derive(Clone)]
pub(super) enum Storage {
    Ide(Arc<Ide>),
    Ahci(Arc<Ahci>),
}

impl Storage {
    fn flush(&self) -> io::Result<()> {
        match self {
            Self::Ide(ide) => ide.flush(),
            Self::Ahci(ahci) => ahci.flush(),
        }
    }

    fn snapshot(&self, name: &str) -> io::Result<()> {
        match self {
            Self::Ide(ide) => ide.snapshot(name),
            Self::Ahci(ahci) => ahci.snapshot(name),
        }
    }

    fn cdrom(&self) -> Option<&Cdrom> {
        match self {
            Self::Ide(ide) => ide.cdrom(),
            Self::Ahci(ahci) => ahci.cdrom(),
        }
    }

    fn removable(&self) -> Option<&Removable> {
        match self {
            Self::Ide(ide) => ide.removable(),
            Self::Ahci(ahci) => ahci.removable(),
        }
    }
}

/// Floppy disks are excluded from snapshots.
pub(super) struct Drives {
    pub storage: Storage,
    pub floppy: Option<Arc<Fdc>>,
}

impl Disks for Drives {
    fn flush(&self) -> io::Result<()> {
        self.storage.flush()?;
        self.floppy.as_ref().map_or(Ok(()), |floppy| floppy.flush())
    }

    fn snapshot(&self, name: &str) -> io::Result<()> {
        self.storage.snapshot(name)
    }
}

/// Removable disks can only be ejected by the guest, not swapped via `change`.
pub(super) struct Media(pub Storage);

impl Disc for Media {
    fn change(&self, path: Option<&Path>) -> Result<()> {
        let image = path.map(|path| open(path, true)).transpose()?;
        self.0
            .cdrom()
            .ok_or_else(|| Error::Config("the machine has no optical drive".into()))?
            .change(image);
        Ok(())
    }

    fn on_eject(&self, ejected: Ejected) {
        if let Some(drive) = self.0.cdrom() {
            drive.on_eject(ejected);
        }
    }

    fn on_removable_eject(&self, ejected: Ejected) {
        if let Some(drive) = self.0.removable() {
            drive.on_eject(ejected);
        }
    }
}

pub(super) struct Floppy(pub Arc<Fdc>);

impl Diskette for Floppy {
    fn change(&self, path: Option<&Path>) -> Result<()> {
        let image = path.map(|path| open(path, false)).transpose()?;
        self.0.change(image)
    }
}
