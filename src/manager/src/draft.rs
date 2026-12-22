//! A machine's settings while the user edits them, as the manager saves
//! them: the configuration, the storage list with what makes each entry,
//! and the account automatic setup creates; with what each operating
//! system's preset allows.
mod quick;

use crate::{
    Manager, Request,
    config::{self, Architecture, Config, Firmware, Guest},
    storage::{
        DiskEntry, DiskSource, ImageSource,
        images::SelectedImage,
        setup::{Setup, valid_account, valid_password},
    },
};
use serde::Deserialize;
use std::{collections::BTreeSet, path::PathBuf};

pub use quick::{INSTALLERS, Quick};

pub const GUESTS: [Guest; 4] = [
    Guest::Windows,
    Guest::Linux,
    Guest::BlackBerry10,
    Guest::Other,
];

/// What the manager allows a new machine of one operating system, and the
/// machine it starts from, which Other has none of.
#[derive(Clone, Deserialize)]
pub struct Preset {
    pub config: Option<Config>,
    pub memory_min: u32,
    pub memory_max: u32,
    pub cpu_max: u32,
    pub disk_min_mib: u32,
    pub disk_max_mib: u32,
    pub disk_default_mib: Option<u32>,
    graphics_max: GraphicsMax,
    pub graphics_step: u32,
    pub port_mapping_max: usize,
    pub bridge_interfaces: Vec<String>,
}

#[derive(Clone, Deserialize)]
struct GraphicsMax {
    svga2: u32,
    svga3: u32,
}

impl Preset {
    pub fn graphics_max(&self, svga3: bool) -> u32 {
        if svga3 {
            self.graphics_max.svga3
        } else {
            self.graphics_max.svga2
        }
    }
}

/// Each operating system's preset, in the order of [`GUESTS`].
#[derive(Clone)]
pub struct Presets(Vec<Preset>);

impl Presets {
    pub fn load(manager: &Manager) -> Result<Self, String> {
        let mut presets = Vec::new();
        for guest in GUESTS {
            let answer = manager.request(Request::Preset { guest })?;
            presets.push(serde_json::from_value(answer).map_err(|e| e.to_string())?);
        }
        Ok(Self(presets))
    }

    pub fn get(&self, guest: Guest) -> &Preset {
        &self.0[GUESTS.iter().position(|&each| each == guest).unwrap()]
    }

    /// The machine a new one of `guest` starts from: Other, which has no
    /// preset machine, starts from Windows's.
    pub fn config(&self, guest: Guest) -> Config {
        let mut config = (self.get(guest).config.clone())
            .or_else(|| self.get(Guest::Windows).config.clone())
            .expect("Windows has a preset machine");
        config.guest.kind = guest;
        config
    }
}

#[derive(Clone)]
pub enum Source {
    Keep,
    Import(PathBuf),
    /// A new disk, of this many MiB.
    New(u32),
    /// The machine's disk, grown to this many MiB.
    Resize(u32),
}

/// One entry of the storage list, by its path in the package.
#[derive(Clone)]
pub struct Medium {
    pub entry: String,
    pub source: Source,
}

impl Medium {
    pub fn kind(&self) -> Option<config::Medium<'_>> {
        config::Medium::of(&self.entry)
    }

    pub fn is_disk(&self) -> bool {
        matches!(self.kind(), Some(config::Medium::Disk(_)))
    }

    pub fn name(&self) -> &str {
        self.kind().map_or(&self.entry, config::Medium::name)
    }

    pub fn size(&self) -> Option<u32> {
        match self.source {
            Source::New(size) | Source::Resize(size) => Some(size),
            _ => None,
        }
    }
}

/// The account Windows Setup creates.
#[derive(Clone)]
pub struct Account {
    pub enabled: bool,
    pub name: String,
    pub password: String,
}

impl Account {
    /// An account named after `user`, if Windows takes the name.
    pub fn new(user: String) -> Self {
        Self {
            enabled: true,
            name: Some(user)
                .filter(|user| valid_account(user))
                .unwrap_or_default(),
            password: String::new(),
        }
    }

    pub fn valid(&self) -> bool {
        valid_account(&self.name) && valid_password(&self.password)
    }
}

#[derive(Clone)]
pub struct Draft {
    pub config: Config,
    /// The storage list in boot order.
    pub media: Vec<Medium>,
    /// The entries the machine has, whose removal sends a file to the
    /// trash once saved.
    pub saved: BTreeSet<String>,
    pub account: Account,
    pub creating: bool,
}

impl Draft {
    /// `config` as the editor opens it: a new machine has no name of its
    /// own yet and makes each disk it names, of `disk_size` MiB.
    pub fn new(mut config: Config, creating: bool, disk_size: Option<u32>) -> Self {
        let media = (config.storage.media.iter())
            .map(|entry| {
                let disk = matches!(config::Medium::of(entry), Some(config::Medium::Disk(_)));
                Medium {
                    entry: entry.clone(),
                    source: match disk_size {
                        Some(size) if creating && disk => Source::New(size),
                        _ => Source::Keep,
                    },
                }
            })
            .collect();
        let saved = if creating {
            BTreeSet::new()
        } else {
            config.storage.media.iter().cloned().collect()
        };
        if creating {
            config.name.clear();
        }
        Self {
            config,
            media,
            saved,
            account: Account::new(String::new()),
            creating,
        }
    }

    /// Runs `change` on the configuration, then settles what the change
    /// leaves inconsistent.
    pub fn configure(&mut self, presets: &Presets, change: impl FnOnce(&mut Config)) {
        let config = &mut self.config;
        let svga3 = config.svga3();
        change(config);
        if !config.supports_uefi()
            && config
                .capabilities()
                .board(config.hardware.architecture)
                .bios
        {
            config.boot.firmware = Firmware::Bios;
        }
        if !config.boot.uefi() {
            config.boot.secure_boot = false;
        }
        if svga3 && !config.svga3() {
            let maximum = presets.get(config.guest.kind).graphics_max(false);
            config.graphics.memory = config.graphics.memory.filter(|&m| m <= maximum);
        }
        let records = config.capabilities().recording_sound_cards;
        if !records.contains(&config.sound_card()) {
            config.audio.input = false;
        }
    }

    /// Takes the preset of `guest`, keeping the machine's name, storage,
    /// sharing, integration and display.
    pub fn set_guest(&mut self, presets: &Presets, guest: Guest) {
        let preset = presets.get(guest);
        self.configure(presets, |config| {
            let old = config.clone();
            *config = match &preset.config {
                Some(recommended) => Config {
                    id: old.id,
                    storage: old.storage.clone(),
                    sharing: old.sharing.clone(),
                    tools: old.tools.clone(),
                    ..recommended.clone()
                },
                None => {
                    let mut config = old.clone();
                    config.guest.kind = guest;
                    config.guest.blackberry_device = None;
                    config.drop_unrecommended();
                    config
                }
            };
            config.name = old.name;
            config.graphics = old.graphics;
            config.hardware.cpus = old.hardware.cpus.min(preset.cpu_max);
            config.hardware.memory =
                (old.hardware.memory).clamp(preset.memory_min, preset.memory_max);
        });
    }

    pub fn disks(&self) -> impl Iterator<Item = &Medium> {
        self.media.iter().filter(|medium| medium.is_disk())
    }

    pub fn has_new_disk(&self) -> bool {
        self.disks()
            .any(|disk| matches!(disk.source, Source::New(_)))
    }

    /// Whether Windows Setup takes the account: only Windows installing on
    /// a new disk, since a machine whose disks are all imported has a
    /// system already, which would never take the answer disk or eject it.
    fn uses_account(&self) -> bool {
        self.creating
            && self.config.guest.kind == Guest::Windows
            && self.has_new_disk()
            && self.account.enabled
    }

    pub fn disk_limit(&self) -> usize {
        self.config.hardware.chipset.disks()
    }

    /// Whether the machine has a floppy drive: an x86 PC that boots from
    /// BIOS.
    pub fn takes_floppies(&self) -> bool {
        self.config.hardware.architecture != Architecture::Aarch64
            && self.config.boot.firmware == Firmware::Bios
    }

    pub fn can_save(&self, preset: &Preset) -> bool {
        let sizes = preset.disk_min_mib..=preset.disk_max_mib;
        self.disks()
            .all(|disk| disk.size().is_none_or(|size| sizes.contains(&size)))
            && (!self.uses_account() || self.account.valid())
    }

    /// Adds a disk named after `file`, or a new one of `size` MiB, with a
    /// name no other disk has. The name is the package's first disk's in
    /// any language, so a machine's files read the same wherever it opens.
    pub fn add_disk(&mut self, file: Option<PathBuf>, size: u32) {
        let base = (file.as_deref())
            .and_then(|file| file.file_stem())
            .map_or("Disk".into(), |stem| stem.to_string_lossy().into_owned());
        let taken: BTreeSet<String> = self.disks().map(|disk| disk.entry.to_lowercase()).collect();
        let mut name = format!("{base}.qcow2");
        let mut number = 2;
        while taken.contains(&format!("disks/{name}").to_lowercase()) {
            name = format!("{base} {number}.qcow2");
            number += 1;
        }
        self.media.push(Medium {
            entry: format!("Disks/{name}"),
            source: match file {
                Some(file) => Source::Import(file),
                None => Source::New(size),
            },
        });
    }

    /// Adds the chosen `files` as `selection` sorts them, the `disks` among
    /// them as disks up to the chipset's limit; false when some did not
    /// fit.
    pub fn add(
        &mut self,
        files: &[PathBuf],
        disks: &[usize],
        images: &[SelectedImage],
        floppies: &[SelectedImage],
    ) -> bool {
        let mut fits = true;
        for &disk in disks {
            if self.disks().count() < self.disk_limit() {
                self.add_disk(Some(files[disk].clone()), 0);
            } else {
                fits = false;
            }
        }
        let named = (images.iter().map(|image| (config::bundle::IMAGES, image))).chain(
            floppies
                .iter()
                .map(|floppy| (config::bundle::FLOPPIES, floppy)),
        );
        for (folder, selected) in named {
            self.media.push(Medium {
                entry: format!("{folder}/{}", selected.name),
                source: Source::Import(files[selected.index].clone()),
            });
        }
        fits
    }

    /// The names of the optical images and of the floppy images it holds.
    pub fn image_names(&self) -> (Vec<String>, Vec<String>) {
        let names = |optical| self.images(optical).map(|(_, name)| name.into()).collect();
        (names(true), names(false))
    }

    /// The optical or else the floppy images, with their names.
    fn images(&self, optical: bool) -> impl Iterator<Item = (&Medium, &str)> {
        (self.media.iter()).filter_map(move |medium| match medium.kind()? {
            config::Medium::Optical(name) if optical => Some((medium, name)),
            config::Medium::Floppy(name) if !optical => Some((medium, name)),
            _ => None,
        })
    }

    /// The request that saves it, with the name `default` when left empty.
    pub fn request(&self, default: &str) -> Request {
        let mut config = self.config.clone();
        config.name = match config.name.trim() {
            "" => default.into(),
            name => name.into(),
        };
        config.storage.media = self
            .media
            .iter()
            .map(|medium| medium.entry.clone())
            .collect();
        let images = |optical| {
            (self.images(optical))
                .map(|(medium, name)| ImageSource {
                    name: name.into(),
                    path: match &medium.source {
                        Source::Import(path) => Some(path.clone()),
                        _ => None,
                    },
                })
                .collect()
        };
        let disks = (self.disks())
            .map(|disk| DiskEntry {
                name: disk.entry.clone(),
                disk: match &disk.source {
                    Source::Keep => None,
                    Source::Import(path) => Some(DiskSource::Import { path: path.clone() }),
                    &Source::New(size_mib) => Some(DiskSource::New { size_mib }),
                    &Source::Resize(size_mib) => Some(DiskSource::Resize { size_mib }),
                },
            })
            .collect();
        if self.creating {
            Request::Create {
                config,
                images: images(true),
                floppies: images(false),
                disks,
                setup: self.uses_account().then(|| Setup {
                    account: self.account.name.clone(),
                    password: self.account.password.clone(),
                }),
            }
        } else {
            Request::Update {
                config,
                images: images(true),
                floppies: images(false),
                disks,
            }
        }
    }
}

/// What a disk of `mib` MiB reads as, in whole GiB as the size fields take
/// it.
pub fn gib(mib: u32) -> u32 {
    mib.div_ceil(1024)
}
