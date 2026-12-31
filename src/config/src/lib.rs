pub mod bundle;
pub mod clipboard;
pub mod firmware;
pub mod graphics;
mod hardware;
pub mod host;
pub mod keys;
pub mod machine;
pub mod sharing;
pub mod snapshot;

use crate::host::Resources as HostResources;
pub use clipboard::Clipboard;
pub use hardware::{
    Adapters, Architecture, Board, Capabilities, Chipset, DiskLimit, NetworkModel, Recommended,
    SoundModel,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, ops::RangeInclusive, path::Path, str::FromStr, sync::OnceLock};
use thufur_platform::hypervisor::{self, Obstacle};
use uuid::Uuid;

/// The minimum is 0.1 GiB rounded to the nearest MiB.
pub const DISK_SIZE_MIB: RangeInclusive<u32> = 102..=2048 << 10;
pub const PORT_MAPPING_MAX: usize = 32;

pub fn image_name(name: &str) -> bool {
    (!cfg!(windows) || sharing::valid_name(name))
        && !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | ':' | '\\'))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Guest {
    #[serde(rename = "windows")]
    Windows,
    #[serde(rename = "linux")]
    Linux,
    #[serde(rename = "blackberry_10")]
    BlackBerry10,
    #[serde(rename = "other")]
    Other,
}

fn named<T: serde::de::DeserializeOwned>(name: &str) -> Result<T, String> {
    toml::Value::String(name.into())
        .try_into()
        .map_err(|error| error.to_string())
}

impl FromStr for Guest {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        named(name)
    }
}

impl FromStr for Architecture {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, String> {
        named(name)
    }
}

impl Guest {
    /// Minimum RAM in MiB and maximum CPU count.
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Windows | Self::Other => (256, 32),
            Self::Linux => (512, 32),
            Self::BlackBerry10 => (1024, 1),
        }
    }

    /// Minimum and maximum RAM in MiB, then the host's CPU limit.
    pub fn limits(self) -> Result<(u32, u32, u32), String> {
        static HOST: OnceLock<Result<HostResources, String>> = OnceLock::new();
        HOST.get_or_init(HostResources::read)
            .as_ref()
            .map_err(Clone::clone)?
            .limits(self)
    }
}

/// Device choices in the vendor's set_simulator_mode boot menu.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum BlackBerryDevice {
    #[default]
    #[serde(rename = "all_touch_1280x768")]
    AllTouch1280x768,
    #[serde(rename = "keyboard_720x720")]
    Keyboard720x720,
    #[serde(rename = "all_touch_1280x720")]
    AllTouch1280x720,
    #[serde(rename = "keyboard_1440x1440")]
    Keyboard1440x1440,
    #[serde(rename = "classic_720x720")]
    Classic720x720,
}

impl BlackBerryDevice {
    pub fn menu_label(self) -> &'static str {
        match self {
            Self::AllTouch1280x768 => "BlackBerry 10 All-Touch [1280x768]",
            Self::Keyboard720x720 => "BlackBerry 10 Keyboard [720x720]",
            Self::AllTouch1280x720 => "BlackBerry 10 All-Touch [1280x720]",
            Self::Keyboard1440x1440 => "BlackBerry 10 Keyboard [1440x1440]",
            Self::Classic720x720 => "BlackBerry 10 Classic Keyboard [720x720]",
        }
    }
}

const BIOS: &str = "bios-x86.bin";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PortMapping {
    pub protocol: Protocol,
    pub host_port: u16,
    pub guest_port: u16,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Config {
    pub id: Uuid,
    pub name: String,
    pub guest: GuestConfig,
    pub hardware: HardwareConfig,
    pub boot: BootConfig,
    #[serde(default)]
    pub graphics: crate::graphics::Config,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub sharing: crate::sharing::Config,
    #[serde(default)]
    pub tools: ToolsConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GuestConfig {
    pub kind: Guest,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blackberry_device: Option<BlackBerryDevice>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HardwareConfig {
    pub architecture: Architecture,
    pub chipset: Chipset,
    pub cpus: u32,
    /// The guest's memory in MiB.
    pub memory: u32,
    /// Windows 11 requires TPM 2.0. Guests older than Windows 8 lack a driver.
    #[serde(default = "enabled")]
    pub tpm: bool,
    /// Serial output goes to the log unless the CLI connects with `--serial`.
    #[serde(default)]
    pub serial: bool,
    /// Disabling VMware guest RPC and time services leaves display calls available.
    #[serde(default = "enabled")]
    pub vmport: bool,
    /// Applies only to cold boots. A saved machine resumes on its original backend.
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    pub accelerated: bool,
}

fn enabled() -> bool {
    true
}

fn is_enabled(value: &bool) -> bool {
    *value
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    Uefi,
    Bios,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BootConfig {
    pub firmware: Firmware,
    #[serde(default)]
    pub secure_boot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<KernelConfig>,
}

impl BootConfig {
    pub fn uefi(&self) -> bool {
        self.firmware == Firmware::Uefi
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AudioConfig {
    pub enabled: bool,
    pub input: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<SoundModel>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            input: false,
            model: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub clipboard: crate::clipboard::Clipboard,
    pub commands: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub notifications: bool,
}

/// UEFI loads the kernel via its EFI stub. Relative paths start in the bundle.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct KernelConfig {
    pub image: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cmdline: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub enabled: bool,
    pub mode: NetworkMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<NetworkModel>,
    /// The host chooses a bridge interface when this is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<String>,
    pub port_mappings: Vec<PortMapping>,
}

impl NetworkConfig {
    pub fn bridged(&self) -> bool {
        self.enabled && self.mode == NetworkMode::Bridged
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.port_mappings.clear();
        }
    }

    pub fn set_mode(&mut self, mode: NetworkMode) {
        self.mode = mode;
        match mode {
            NetworkMode::Nat => self.interface = None,
            NetworkMode::Bridged => self.port_mappings.clear(),
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: NetworkMode::Nat,
            model: None,
            interface: None,
            port_mappings: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    #[default]
    Nat,
    Bridged,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Boot order. Only the first image of each drive is mounted at startup.
    pub media: Vec<String>,
    /// Windows Setup only looks for its answer file on removable media.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removable: Option<String>,
}

pub const FIRST_DISK: &str = "Disks/Disk.qcow2";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Medium<'a> {
    /// Disk entries keep the `Disks/` prefix.
    Disk(&'a str),
    Optical(Optical<'a>),
    Floppy(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Optical<'a> {
    Bundled(&'a str),
    External(&'a Path),
}

impl<'a> Medium<'a> {
    pub fn of(entry: &'a str) -> Option<Self> {
        match entry.split_once('/') {
            Some((bundle::DISKS, _)) => Some(Self::Disk(entry)),
            Some((bundle::IMAGES, name)) => Some(Self::Optical(Optical::Bundled(name))),
            Some((bundle::FLOPPIES, name)) => Some(Self::Floppy(name)),
            // Keep paths from another host editable even when they cannot be mounted here.
            _ if entry.starts_with('/')
                || entry.starts_with(r"\\")
                || matches!(entry.as_bytes(), [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic()) =>
            {
                Some(Self::Optical(Optical::External(Path::new(entry))))
            }
            _ => None,
        }
    }

    pub fn name(self) -> &'a str {
        match self {
            Self::Disk(entry) => entry.strip_prefix("Disks/").unwrap_or(entry),
            Self::Optical(Optical::Bundled(name)) | Self::Floppy(name) => name,
            Self::Optical(Optical::External(path)) => {
                path.to_str().unwrap().rsplit(['/', '\\']).next().unwrap()
            }
        }
    }

    pub fn label(self) -> String {
        self.external()
            .map_or_else(|| self.name().to_owned(), |path| path.display().to_string())
    }

    pub fn external(self) -> Option<&'a Path> {
        match self {
            Self::Optical(Optical::External(path)) => Some(path),
            _ => None,
        }
    }
}

impl StorageConfig {
    pub fn media(&self) -> impl Iterator<Item = Medium<'_>> {
        self.media.iter().filter_map(|entry| Medium::of(entry))
    }
    pub fn optical_images(&self) -> impl Iterator<Item = Optical<'_>> {
        self.media().filter_map(|medium| match medium {
            Medium::Optical(image) => Some(image),
            _ => None,
        })
    }
    pub fn bundled_name<'a>(&self, directory: &str, path: &'a Path) -> Option<&'a str> {
        if path.parent() != Some(Path::new(directory))
            || !self.media.iter().any(|entry| Path::new(entry) == path)
        {
            return None;
        }
        path.file_name()?.to_str()
    }

    pub fn bundled_images(&self) -> impl Iterator<Item = &str> {
        self.optical_images().filter_map(|image| match image {
            Optical::Bundled(name) => Some(name),
            Optical::External(_) => None,
        })
    }
    pub fn floppy_images(&self) -> impl Iterator<Item = &str> {
        self.media().filter_map(|medium| match medium {
            Medium::Floppy(name) => Some(name),
            _ => None,
        })
    }
    pub fn disks(&self) -> impl Iterator<Item = &str> {
        self.media().filter_map(|medium| match medium {
            Medium::Disk(entry) => Some(entry),
            _ => None,
        })
    }
}

impl Config {
    pub fn limits(&self) -> Result<(u32, u32, u32), String> {
        self.guest.kind.limits()
    }
    pub fn supports_adapter_identity(&self) -> bool {
        self.hardware.architecture == Architecture::Aarch64
            || self.guest.kind == Guest::Windows
                && self.hardware.architecture == Architecture::X86_64
                && self.hardware.chipset == Chipset::Q35
                && self.boot.uefi()
    }

    /// PCs keep the VGA adapter until a Windows guest opts into Thufur's driver.
    pub fn svga3(&self) -> bool {
        self.hardware.architecture == Architecture::Aarch64
            || self.supports_adapter_identity()
                && self.graphics.identity == graphics::Identity::Thufur
    }

    pub fn obstacle(&self) -> Option<Obstacle> {
        let wanted = self.hardware.accelerated
            && self.hardware.architecture.native()
            && self.guest.kind != Guest::BlackBerry10;
        wanted.then(hypervisor::obstacle).flatten()
    }

    pub fn firmware(&self) -> &'static str {
        if self.boot.uefi() {
            self.hardware.architecture.firmware()
        } else {
            BIOS
        }
    }

    pub fn template(name: &str) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            guest: GuestConfig {
                kind: Guest::Windows,
                blackberry_device: None,
            },
            hardware: HardwareConfig {
                architecture: Architecture::Aarch64,
                chipset: Chipset::Virt,
                cpus: 4,
                memory: 4096,
                tpm: true,
                serial: false,
                vmport: true,
                accelerated: true,
            },
            boot: BootConfig {
                firmware: Firmware::Uefi,
                secure_boot: false,
                kernel: None,
            },
            graphics: crate::graphics::Config {
                auto_resize: true,
                ..crate::graphics::Config::default()
            },
            audio: AudioConfig::default(),
            network: NetworkConfig::default(),
            storage: StorageConfig {
                media: vec![FIRST_DISK.into()],
                removable: None,
            },
            sharing: crate::sharing::Config::default(),
            tools: ToolsConfig::default(),
        }
    }

    pub fn blank(
        name: &str,
        guest: Guest,
        architecture: Option<Architecture>,
    ) -> Result<Self, String> {
        let mut config = match guest {
            Guest::BlackBerry10 => Self {
                name: name.into(),
                ..Self::preset(guest).unwrap()
            },
            Guest::Windows | Guest::Linux | Guest::Other => Self::template(name),
        };
        config.guest.kind = guest;
        config.hardware.architecture = architecture.unwrap_or(if guest == Guest::BlackBerry10 {
            Architecture::X86_64
        } else {
            Architecture::HOST
        });
        let (hardware, boot) = (&mut config.hardware, &mut config.boot);
        match hardware.architecture {
            Architecture::Aarch64 => {}
            Architecture::X86_64 if guest != Guest::BlackBerry10 => {
                (hardware.chipset, boot.firmware) = (Chipset::Q35, Firmware::Uefi);
            }
            Architecture::X86_64 => {}
            Architecture::X86 => {
                (hardware.chipset, boot.firmware) = (Chipset::I440fx, Firmware::Bios);
                (hardware.cpus, hardware.memory) = (2, 2048);
            }
        }
        let (_, memory, cpus) = config.limits()?;
        let hardware = &mut config.hardware;
        (hardware.cpus, hardware.memory) = (hardware.cpus.min(cpus), hardware.memory.min(memory));
        config.validate()?;
        Ok(config)
    }

    pub fn preset(guest: Guest) -> Option<Self> {
        let name = match guest {
            Guest::Other => return None,
            Guest::Windows => "Windows",
            Guest::Linux => "Linux",
            Guest::BlackBerry10 => "BlackBerry 10",
        };
        if guest != Guest::BlackBerry10 {
            return Self::blank(name, guest, None).ok();
        }
        Some(Self {
            id: Uuid::new_v4(),
            name: name.into(),
            guest: GuestConfig {
                kind: guest,
                blackberry_device: Some(BlackBerryDevice::default()),
            },
            hardware: HardwareConfig {
                architecture: Architecture::X86_64,
                chipset: Chipset::I440fx,
                cpus: 1,
                memory: 2048,
                tpm: true,
                serial: false,
                vmport: true,
                accelerated: true,
            },
            boot: BootConfig {
                firmware: Firmware::Bios,
                secure_boot: false,
                kernel: None,
            },
            graphics: crate::graphics::Config::default(),
            audio: AudioConfig::default(),
            network: NetworkConfig {
                port_mappings: [23, 11811]
                    .into_iter()
                    .map(|guest_port| PortMapping {
                        protocol: Protocol::Tcp,
                        host_port: if guest_port == 23 { 2323 } else { guest_port },
                        guest_port,
                    })
                    .collect(),
                ..NetworkConfig::default()
            },
            storage: StorageConfig {
                media: vec![FIRST_DISK.into()],
                removable: None,
            },
            sharing: crate::sharing::Config::default(),
            tools: ToolsConfig::default(),
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_hardware()?;
        self.graphics.validate(self.svga3())?;
        self.sharing.validate()?;
        let mut entries = BTreeSet::new();
        for entry in &self.storage.media {
            let medium = Medium::of(entry)
                .ok_or_else(|| format!("“{entry}” must be in Disks/, Images/ or Floppies/ or an absolute optical image path."))?;
            if medium.external().is_some() {
                if entry.chars().any(char::is_control)
                    || matches!(medium.name(), "" | "." | "..")
                    || entry.split(['/', '\\']).any(|part| part == "..")
                    || entry.strip_prefix(r"\\").is_some_and(|unc| {
                        let mut parts = unc.split(['/', '\\']);
                        matches!(parts.next(), None | Some("" | "." | "?"))
                            || matches!(parts.next(), None | Some("" | "."))
                            || parts.next().is_none()
                    })
                    || !entries.insert(entry.to_owned())
                {
                    return Err(format!("Invalid or repeated optical image path: {entry}"));
                }
            } else if !image_name(medium.name()) || !entries.insert(entry.to_lowercase()) {
                return Err(
                    "Storage filenames must be unique and contain no path separators.".into(),
                );
            }
        }
        if self.storage.floppy_images().next().is_some()
            && (self.hardware.architecture == Architecture::Aarch64 || self.boot.uefi())
        {
            return Err("Floppy disks need an x86 virtual machine without UEFI.".into());
        }
        if let Some(entry) = &self.storage.removable
            && !entry.strip_prefix("Removable/").is_some_and(image_name)
        {
            return Err(format!("“{entry}” must be in Removable/."));
        }
        let limit = self.hardware.chipset.disks();
        let removable = usize::from(self.storage.removable.is_some());
        if self.storage.disks().count() + removable > limit {
            return Err(format!("This chipset supports up to {limit} disks."));
        }
        if self.audio.enabled && self.audio.input && !self.sound_card().records() {
            return Err("The ES1371 cannot record.".into());
        }
        if let Some(kernel) = &self.boot.kernel {
            if !self.boot.uefi() {
                return Err("Direct kernel boot needs UEFI.".into());
            }
            if kernel.cmdline.contains('\0') {
                return Err("The kernel command line cannot contain NUL.".into());
            }
        }
        if self.id.is_nil() {
            return Err("Invalid virtual machine identity.".into());
        }
        let name = self.name.trim();
        if name.is_empty()
            || name.chars().count() > 80
            || name.len() > 200
            || name.chars().any(|c| c.is_control() || c == '/' || c == ':')
            || name == "."
            || name == ".."
        {
            return Err(
                "Use a name of 1–80 characters without slashes, colons or control characters."
                    .into(),
            );
        }
        let (min_ram, max_cpus) = self.guest.kind.bounds();
        if self.hardware.memory < min_ram {
            return Err(format!(
                "This operating system requires at least {min_ram} MB of memory."
            ));
        }
        if !(1..=max_cpus).contains(&self.hardware.cpus) {
            return Err(format!("Use 1–{max_cpus} CPUs for this operating system."));
        }
        if !self.network.enabled && !self.network.port_mappings.is_empty() {
            return Err("Enable networking or remove the port mappings.".into());
        }
        if self.network.mode == NetworkMode::Bridged && !self.network.port_mappings.is_empty() {
            return Err("A bridged network has no port mappings.".into());
        }
        if self.network.interface.as_ref().is_some_and(|name| {
            self.network.mode != NetworkMode::Bridged
                || name.trim().is_empty()
                || name.contains(char::is_control)
        }) {
            return Err("Choose a network interface only for a bridged network.".into());
        }
        if self.network.port_mappings.len() > PORT_MAPPING_MAX {
            return Err(format!(
                "A virtual machine supports at most {PORT_MAPPING_MAX} port mappings."
            ));
        }
        let mut ports = BTreeSet::new();
        for mapping in &self.network.port_mappings {
            if mapping.guest_port == 0 || mapping.host_port == 0 {
                return Err("Ports must be 1–65535.".into());
            }
            let port = mapping.host_port;
            if !ports.insert((mapping.protocol, port)) {
                return Err(format!(
                    "Duplicate {} host port {port}.",
                    mapping.protocol.name()
                ));
            }
        }
        Ok(())
    }

    /// A valid bundle can exceed this host's resources.
    pub fn check_host(&self) -> Result<(), String> {
        let (_, max_ram, max_cpus) = self.limits()?;
        if self.hardware.memory > max_ram {
            return Err(format!("Use up to {max_ram} MB of memory on this host."));
        }
        if self.hardware.cpus > max_cpus {
            return Err(format!("Use up to {max_cpus} CPUs on this host."));
        }
        Ok(())
    }
}

impl HostResources {
    pub fn limits(&self, guest: Guest) -> Result<(u32, u32, u32), String> {
        let (minimum, guest_cpus) = guest.bounds();
        let maximum = self.memory_mb / 256 * 256;
        if maximum < minimum || self.cpus == 0 {
            return Err("This host has insufficient resources for this operating system.".into());
        }
        Ok((minimum, maximum, self.cpus.min(guest_cpus)))
    }
}
