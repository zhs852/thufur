//! A Thufur machine's configuration, which both front ends share: the
//! `config.toml` schema with its defaults and validation, the bundle that
//! holds it, what the host offers, and the machine description the VMM runs.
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
use std::{collections::BTreeSet, ops::RangeInclusive, str::FromStr, sync::OnceLock};
use thufur_platform::hypervisor::{self, Obstacle};
use uuid::Uuid;

/// The sizes of a disk the app makes or grows, in MiB: 0.1 GiB, rounded to
/// the nearest MiB, to 2 TiB.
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

/// A choice by the name `config.toml` gives it, as a command line names it.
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
    /// The least memory in MiB and the most CPUs its systems take.
    fn bounds(self) -> (u32, u32) {
        match self {
            Self::Windows | Self::Other => (256, 32),
            Self::Linux => (512, 32),
            Self::BlackBerry10 => (1024, 1),
        }
    }

    /// The least and most memory in MiB and the most CPUs on this host.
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

/// The BIOS of machines without UEFI; the VGA BIOS lies beside it.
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
    /// When the machine pauses itself after a stretch without host input.
    #[serde(default, skip_serializing_if = "PowerConfig::is_default")]
    pub power: PowerConfig,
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
    /// Whether the machine carries a TPM 2.0, which Windows 11 requires and
    /// guests older than Windows 8 have no driver for.
    #[serde(default = "enabled")]
    pub tpm: bool,
    /// Whether the guest finds a serial port, which `thufur run --serial`
    /// connects; without that its output goes to the machine's log.
    #[serde(default)]
    pub serial: bool,
    /// Whether VMware's backdoor port serves its guest RPC and time, which
    /// VMware Tools and open-vm-tools use; the display's own calls are
    /// always there.
    #[serde(default = "enabled")]
    pub vmport: bool,
    /// Whether a cold boot uses hardware virtualization where the host has
    /// it; without, the machine always runs on the translator. A saved
    /// machine resumes on the backend that saved it.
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
    /// A kernel UEFI starts in place of the boot devices; without one the
    /// machine boots from its storage.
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
    /// Whether the guest records from the host's sound input, the device its
    /// sound settings select.
    pub input: bool,
    /// The sound card, when not the guest's default.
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
    /// Whether the command line and connected agents may run programs in
    /// the guest; off unless the user turns it on.
    pub commands: bool,
}

/// The longest stretch of idle time a machine may be set to pause after, in
/// minutes: a whole day. Zero turns the pause off.
pub const IDLE_PAUSE_MAX_MINUTES: u32 = 24 * 60;

/// How long a machine that leaves its idle pause unset waits while agents
/// may not use it, in minutes.
pub const IDLE_PAUSE_DEFAULT_MINUTES: u32 = 1;

/// When a machine pauses itself after a stretch without host input, as a
/// guest that is left alone on a laptop saves its battery.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct PowerConfig {
    /// Minutes without keyboard or mouse input before the machine pauses; 0
    /// keeps it running, and absent follows the default: one minute, or
    /// none while agents may use the machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_after_idle_minutes: Option<u32>,
}

impl PowerConfig {
    /// Whether the settings are all at their defaults, which leaves the
    /// section out of `config.toml`.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Minutes of idle time before the machine pauses itself: its own
    /// setting, or the default when it leaves that unset, which pauses after
    /// a minute unless agents may use the machine.
    pub fn pause_minutes(&self, agents: bool) -> u32 {
        self.pause_after_idle_minutes.unwrap_or(if agents {
            0
        } else {
            IDLE_PAUSE_DEFAULT_MINUTES
        })
    }
}

/// Direct kernel boot: the firmware starts `image` through its EFI stub with
/// `initrd` and `cmdline`.
/// Relative paths are in the bundle.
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
    /// The adapter, when not the default of the guest on its architecture.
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

/// How a machine's adapter reaches the host's network.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// Behind the host's address, through the user network.
    #[default]
    Nat,
    /// On the host's network as a device of its own.
    Bridged,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct StorageConfig {
    /// The machine's storage in boot order, each entry a path in the bundle:
    /// a disk as `Disks/NAME`, an optical image as `Images/NAME`, or a floppy
    /// image as `Floppies/NAME`, which gives a PC with a BIOS its floppy
    /// drive. Each disk boots in its place, and each drive in its first
    /// image's.
    pub media: Vec<String>,
    /// A removable disk as `Removable/NAME`, a raw image written in place,
    /// which the machine carries after its disks and outside the boot order:
    /// the answer file of Windows Setup, which looks for one only on
    /// removable media.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removable: Option<String>,
}

pub const FIRST_DISK: &str = "Disks/Disk.qcow2";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Medium<'a> {
    /// A disk, by its path in the bundle.
    Disk(&'a str),
    Optical(&'a str),
    Floppy(&'a str),
}

impl<'a> Medium<'a> {
    /// The medium at `entry`, which names one of the bundle's three folders.
    pub fn of(entry: &'a str) -> Option<Self> {
        let (folder, name) = entry.split_once('/')?;
        match folder {
            bundle::DISKS => Some(Self::Disk(entry)),
            bundle::IMAGES => Some(Self::Optical(name)),
            bundle::FLOPPIES => Some(Self::Floppy(name)),
            _ => None,
        }
    }

    pub fn name(self) -> &'a str {
        match self {
            Self::Disk(entry) => entry.trim_start_matches("Disks/"),
            Self::Optical(name) | Self::Floppy(name) => name,
        }
    }
}

pub fn optical_entry(name: &str) -> String {
    format!("{}/{name}", bundle::IMAGES)
}

impl StorageConfig {
    /// The entries validation accepted.
    pub fn media(&self) -> impl Iterator<Item = Medium<'_>> {
        self.media.iter().filter_map(|entry| Medium::of(entry))
    }
    pub fn optical_images(&self) -> impl Iterator<Item = &str> {
        self.media().filter_map(|medium| match medium {
            Medium::Optical(name) => Some(name),
            _ => None,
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

    /// Why a cold boot runs on the translator although the host's processor
    /// has the machine's architecture, as the VMM chooses.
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

    /// A blank ARM64 Windows machine named `name`, every setting at its
    /// default, for a new bundle the user then edits.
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
            power: PowerConfig::default(),
        }
    }

    /// A blank machine named `name` for `guest` on `architecture`, or on the
    /// guest's usual one: the hardware a current system of that architecture
    /// expects, for a new bundle the user then edits.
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
            // A modern 64-bit system boots from UEFI on Q35.
            Architecture::X86_64 if guest != Guest::BlackBerry10 => {
                (hardware.chipset, boot.firmware) = (Chipset::Q35, Firmware::Uefi);
            }
            Architecture::X86_64 => {}
            Architecture::X86 => {
                (hardware.chipset, boot.firmware) = (Chipset::I440fx, Firmware::Bios);
                (hardware.cpus, hardware.memory) = (2, 2048);
            }
        }
        // What this host cannot give, a smaller machine does without.
        let (_, memory, cpus) = config.limits()?;
        let hardware = &mut config.hardware;
        (hardware.cpus, hardware.memory) = (hardware.cpus.min(cpus), hardware.memory.min(memory));
        config.validate()?;
        Ok(config)
    }

    /// The machine a new bundle of `guest` starts from: Windows and Linux on
    /// the host's own architecture, where they run at full speed, and
    /// BlackBerry 10 on the one board it boots.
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
            power: PowerConfig::default(),
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_hardware()?;
        self.graphics.validate(self.svga3())?;
        self.sharing.validate()?;
        if let Some(minutes) = self.power.pause_after_idle_minutes
            && minutes > IDLE_PAUSE_MAX_MINUTES
        {
            return Err(format!(
                "Use 0 (off) or up to {IDLE_PAUSE_MAX_MINUTES} minutes for pausing when idle."
            ));
        }
        let mut entries = BTreeSet::new();
        for entry in &self.storage.media {
            let medium = Medium::of(entry)
                .ok_or_else(|| format!("“{entry}” must be in Disks/, Images/ or Floppies/."))?;
            if !image_name(medium.name()) || !entries.insert(entry.to_lowercase()) {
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

    /// Refuses more memory or CPUs than this host has, which a valid
    /// configuration from another host may ask for.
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
