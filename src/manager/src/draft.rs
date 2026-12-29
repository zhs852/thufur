mod quick;

use crate::{
    Request,
    config::{self, Architecture, Config, Firmware, Guest},
    storage::{
        DiskEntry, DiskSource, ImageSource,
        images::SelectedImage,
        setup::{Setup, valid_account, valid_password},
    },
};
use std::{collections::BTreeSet, path::PathBuf};

pub use crate::presets::{GUESTS, Preset, Presets};
pub use quick::{INSTALLERS, Quick};

#[derive(Clone)]
pub enum Source {
    Keep,
    Import(PathBuf),
    /// Size in MiB.
    New(u32),
    /// Target size in MiB.
    Resize(u32),
}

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

    pub fn external_image(&self) -> Option<&str> {
        self.kind()?.external()?.to_str()
    }

    pub fn size(&self) -> Option<u32> {
        match self.source {
            Source::New(size) | Source::Resize(size) => Some(size),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct Account {
    pub enabled: bool,
    pub name: String,
    pub password: String,
}

impl Account {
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
    /// Boot order.
    pub media: Vec<Medium>,
    /// Only files owned by the package can go to the Trash on save.
    pub saved: BTreeSet<String>,
    pub account: Account,
    pub creating: bool,
}

impl Draft {
    pub fn new(mut config: Config, creating: bool, disk_size: Option<u32>) -> Self {
        let mut saved = BTreeSet::new();
        let mut media = Vec::with_capacity(config.storage.media.len());
        for entry in &config.storage.media {
            let kind = config::Medium::of(entry);
            if !creating && kind.and_then(config::Medium::external).is_none() {
                saved.insert(entry.clone());
            }
            let source = match (kind, disk_size) {
                (Some(config::Medium::Disk(_)), Some(size)) if creating => Source::New(size),
                _ => Source::Keep,
            };
            media.push(Medium {
                entry: entry.clone(),
                source,
            });
        }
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

    pub fn edit(mut config: Config, presets: &Presets) -> Self {
        presets.get(config.guest.kind).fit(&mut config.hardware);
        Self::new(config, false, None)
    }

    pub fn configure(&mut self, presets: &Presets, change: impl FnOnce(&mut Config)) {
        let config = &mut self.config;
        let display = (config.guest.kind, config.svga3());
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
        if display != (config.guest.kind, config.svga3()) {
            let maximum = presets.get(config.guest.kind).graphics_max(config.svga3());
            config.graphics.memory = config.graphics.memory.filter(|&m| m <= maximum);
        }
        let records = config.capabilities().recording_sound_cards;
        if !records.contains(&config.sound_card()) {
            config.audio.input = false;
        }
    }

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
            config.hardware.cpus = old.hardware.cpus;
            config.hardware.memory = old.hardware.memory;
            preset.fit(&mut config.hardware);
        });
    }

    pub fn disks(&self) -> impl Iterator<Item = &Medium> {
        self.media.iter().filter(|medium| medium.is_disk())
    }

    pub fn has_new_disk(&self) -> bool {
        self.disks()
            .any(|disk| matches!(disk.source, Source::New(_)))
    }

    /// An imported OS may never eject the setup disk.
    fn uses_account(&self) -> bool {
        self.creating
            && self.config.guest.kind == Guest::Windows
            && self.has_new_disk()
            && self.account.enabled
    }

    pub fn disk_limit(&self) -> usize {
        self.config.hardware.chipset.disks()
    }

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

    /// Keep disk filenames independent of the app's language.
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

    /// Returns false if the chipset could not fit every selected disk.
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
        for image in images {
            self.media.push(Medium {
                entry: image.name.clone(),
                source: Source::Keep,
            });
        }
        for floppy in floppies {
            self.media.push(Medium {
                entry: format!("{}/{}", config::bundle::FLOPPIES, floppy.name),
                source: Source::Import(files[floppy.index].clone()),
            });
        }
        fits
    }

    pub fn image_names(&self) -> (Vec<String>, Vec<String>) {
        let images = self
            .media
            .iter()
            .filter_map(|medium| medium.external_image().map(str::to_owned))
            .collect();
        let floppies = self.floppies().map(|(_, name)| name.into()).collect();
        (images, floppies)
    }

    fn floppies(&self) -> impl Iterator<Item = (&Medium, &str)> {
        self.media.iter().filter_map(|medium| match medium.kind()? {
            config::Medium::Floppy(name) => Some((medium, name)),
            _ => None,
        })
    }

    pub fn request(&self, default: &str, destination: Option<PathBuf>) -> Request {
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
        let floppies = self
            .floppies()
            .map(|(medium, name)| ImageSource {
                name: name.into(),
                path: match &medium.source {
                    Source::Import(path) => Some(path.clone()),
                    _ => None,
                },
            })
            .collect();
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
                destination,
                config,
                floppies,
                disks,
                setup: self.uses_account().then(|| Setup {
                    account: self.account.name.clone(),
                    password: self.account.password.clone(),
                }),
            }
        } else {
            Request::Update {
                config,
                floppies,
                disks,
            }
        }
    }
}

pub fn gib(mib: u32) -> u32 {
    mib.div_ceil(1024)
}
