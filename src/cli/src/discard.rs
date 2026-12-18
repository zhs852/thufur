//! `thufur run --discard`: the machine writes to clones of the bundle's
//! disks, removable disk, floppy images, UEFI variables and TPM state,
//! which go when the run ends, so the bundle stays as it was; a floppy the
//! monitor puts in the drive from the bundle is its clone. Cloning copies no
//! data, and the bundle's lock, which the run holds, keeps every other run
//! away from the clones.
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use thufur_vmm_protocol::{self as protocol, Envelope, Event, Request};

/// The clones' directory in the bundle, removed when the run that owns it
/// ends, and the floppy images by their originals.
pub struct Clones {
    directory: PathBuf,
    floppies: Floppies,
}

impl Drop for Clones {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

impl Clones {
    /// The floppy clones, for the thread that reads the requests, which can
    /// outlive the run and so must not own the clones.
    pub fn floppies(&self) -> Floppies {
        self.floppies.clone()
    }
}

#[derive(Clone, Default)]
pub struct Floppies(Arc<[(PathBuf, PathBuf)]>);

impl Floppies {
    /// `envelope` with a floppy image of the bundle replaced by its clone.
    pub fn redirect(&self, mut envelope: Envelope) -> Envelope {
        if let Request::Floppy(Some(path)) = &mut envelope.request
            && let Ok(original) = fs::canonicalize(&*path)
            && let Some((_, clone)) = self.0.iter().find(|(from, _)| *from == original)
        {
            path.clone_from(clone);
        }
        envelope
    }
}

/// Points `machine` at clones of the files in `bundle` it writes, among
/// them each of the `floppies`.
pub fn clone(
    bundle: &Path,
    machine: &mut protocol::Machine,
    floppies: &[PathBuf],
) -> Result<Clones, String> {
    let directory = bundle.join(".discard");
    // A run that was killed leaves its clones behind.
    match fs::remove_dir_all(&directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.to_string()),
        _ => {}
    }
    fs::create_dir(&directory).map_err(|e| e.to_string())?;
    let mut clones = Clones {
        directory,
        floppies: Floppies::default(),
    };
    let target = |index: usize, path: &Path| {
        let name = path.file_name().ok_or("a machine file has no name")?;
        let mut target = clones.directory.join(index.to_string());
        target.as_mut_os_string().push(name);
        Ok::<_, String>(target)
    };
    let written = machine
        .disks
        .iter_mut()
        .chain(machine.removable.iter_mut().flatten())
        .chain(&mut machine.firmware.variables)
        .chain(&mut machine.tpm);
    let mut index = 0;
    for path in written {
        let target = target(index, path)?;
        // A TPM that has not run yet has no state to clone.
        if path.exists() {
            clone_file(path, &target)?;
        }
        *path = target;
        index += 1;
    }
    let mut floppies_cloned = Vec::new();
    for floppy in floppies {
        let target = target(index, floppy)?;
        clone_file(floppy, &target)?;
        let original = fs::canonicalize(floppy).map_err(|e| e.to_string())?;
        floppies_cloned.push((original, target));
        index += 1;
    }
    if let Some(image) = machine
        .floppy
        .as_mut()
        .and_then(|floppy| floppy.image.as_mut())
    {
        let original = fs::canonicalize(&*image).map_err(|e| e.to_string())?;
        if let Some((_, clone)) = floppies_cloned.iter().find(|(from, _)| *from == original) {
            image.clone_from(clone);
        }
    }
    clones.floppies = Floppies(floppies_cloned.into());
    Ok(clones)
}

fn clone_file(source: &Path, target: &Path) -> Result<(), String> {
    fs::File::open(source)
        .and_then(|from| thufur_platform::clone_file(&from, target))
        .map_err(|error| {
            format!(
                "cloning {}: {error}. --discard needs a volume that can clone files, \
                 such as APFS, Btrfs or ReFS",
                source.display()
            )
        })
}

/// Whether a discarded run takes `envelope`: it refuses to save, since a
/// saved state would outlive the disks it was saved with, and tells
/// `events` so.
pub fn takes(envelope: &Envelope, events: &dyn Fn(Event)) -> bool {
    let saves = matches!(
        envelope.request,
        Request::Save(_) | Request::Snapshot { .. }
    );
    if saves {
        events(Event::Done {
            id: envelope.id,
            result: Err("a run with --discard keeps no saved state".into()),
        });
    }
    !saves
}
