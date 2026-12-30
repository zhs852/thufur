//! Length-prefixed (`u32` LE) postcard protocol over pipes: [`VERSION`],
//! [`Start`], then numbered [`Request`]s answered by [`Event::Done`].
#![deny(unsafe_code)]
pub mod display;
mod files;
pub mod png;
mod report;
pub use files::*;
pub use report::{Report, Severity, Source};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
};

/// A worker serves only a matching version; later releases keep older versions alongside.
pub const VERSION: u32 = 2;

/// A wheel detent in [`Request::Wheel`]'s units, as HID and Windows count it.
pub const DETENT: i16 = 120;

pub const MAX_MESSAGE: usize = 1 << 20;

pub const STOPPED: &str = "the machine has stopped";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Start {
    pub machine: Machine,
    pub restore: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Machine {
    pub guest: Guest,
    pub platform: Platform,
    pub cpus: u32,
    pub memory_mib: u32,
    pub firmware: Firmware,
    /// qcow2 or raw images placed in controller order.
    pub disks: Vec<PathBuf>,
    /// ATA removable disk placed after hard disks (required for Windows Setup's
    /// answer file); `Some(None)` after guest eject.
    pub removable: Option<Option<PathBuf>>,
    /// The optical image; the drive is always present.
    pub optical: Option<PathBuf>,
    /// The floppy drive, on a PC with a BIOS.
    pub floppy: Option<Floppy>,
    /// The order the firmware tries the boot devices in; it leaves out
    /// those not listed.
    pub boot: Vec<Boot>,
    /// Seconds east of UTC that the guest's real-time clock keeps.
    pub zone: i64,
    pub processor: Processor,
    pub tpm: Option<PathBuf>,
    pub battery: Option<Battery>,
    /// The catalog's devices in the order the board places them: each in its
    /// class's usual slot while that is free, the rest in the lowest free
    /// slots, so a device set keeps its slots every boot.
    pub devices: Vec<Device>,
    pub tools: Option<PathBuf>,
    pub vmport: Option<Vmport>,
    /// The entry to choose in BlackBerry 10's boot menu.
    pub boot_device: Option<String>,
    pub serial: bool,
    pub kernel: Option<Kernel>,
}

/// A kernel for direct boot, read again by each machine of the session, so
/// a reset starts a rebuilt one.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Kernel {
    pub image: PathBuf,
    pub initrd: Option<PathBuf>,
    pub cmdline: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Vmport {
    /// Without a session socket, every guest RPC request fails.
    pub session: Option<PathBuf>,
}

/// VMware backdoor guest RPC: RPCI channels send [`Relay::Request`] and block
/// for [`Relay::Reply`]; TCLO channels poll with [`Relay::Result`] and receive
/// [`Relay::Command`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Relay {
    /// The guest opened a channel: TCLO when `commands`, else RPCI.
    Opened {
        channel: u16,
        commands: bool,
    },
    Closed {
        channel: u16,
    },
    Request {
        channel: u16,
        text: Vec<u8>,
    },
    /// What the guest sent on a TCLO channel: the last command's result, or
    /// nothing as it starts polling.
    Result {
        channel: u16,
        text: Vec<u8>,
    },
    Reply {
        channel: u16,
        text: Vec<u8>,
    },
    Command {
        channel: u16,
        text: Vec<u8>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Device {
    Display(Display),
    Network(NetworkModel, Network),
    Sound(SoundModel, Sound),
    SharedFolder(SharedFolder),
    /// A PC with Thufur's MMIO display in place of the VGA adapter.
    NativeDisplay(Display),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Sound {
    /// Whether its inputs record from the host's sound input; without, the
    /// card offers the guest no input at all where it can, and silence where
    /// it cannot.
    pub input: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkModel {
    Vmxnet3,
    Rtl8139,
    Pcnet,
}

impl NetworkModel {
    pub const ALL: [Self; 3] = [Self::Vmxnet3, Self::Rtl8139, Self::Pcnet];

    pub fn name(self) -> &'static str {
        match self {
            Self::Vmxnet3 => "VMware VMXNET3",
            Self::Rtl8139 => "Realtek RTL8139",
            Self::Pcnet => "AMD PCnet",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundModel {
    Hda,
    Ac97,
    Es1371,
}

impl SoundModel {
    pub const ALL: [Self; 3] = [Self::Hda, Self::Ac97, Self::Es1371];

    pub fn name(self) -> &'static str {
        match self {
            Self::Hda => "Intel HD Audio",
            Self::Ac97 => "AC97",
            Self::Es1371 => "Ensoniq AudioPCI",
        }
    }

    pub fn records(self) -> bool {
        self != Self::Es1371
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Guest {
    Windows,
    BlackBerry10,
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Identity {
    Vmware,
    /// Thufur's, which Chromium's software rendering list does not name.
    Thufur,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Platform {
    /// Always UEFI.
    Arm64 {
        secure_boot: bool,
        identity: Identity,
    },
    Pc {
        chipset: Chipset,
        cpu: X86Cpu,
        firmware: X86Firmware,
        /// `tcp:ADDRESS` or `unix:PATH`.
        gdb: Option<String>,
    },
    /// Minimal x86 board with a flat firmware image; `gdb` is `tcp:ADDRESS` or `unix:PATH`.
    Flat { gdb: Option<String> },
}

/// Disk slots remaining after the optical drive (PIIX IDE on i440FX, AHCI on Q35/ARM64).
pub const IDE_DISKS: usize = 3;
pub const AHCI_DISKS: usize = 5;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Boot {
    Disk(usize),
    Optical,
    Floppy,
}

/// A floppy disk format, which an image's size gives; each has two sides.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FloppyMedia {
    /// 360 KB, 5¼-inch double density.
    Dd525,
    /// 1.2 MB, 5¼-inch high density.
    Hd525,
    /// 720 KB, 3½-inch double density.
    Dd35,
    /// 1.44 MB, 3½-inch high density.
    Hd35,
    /// 1.68 MB, Microsoft's Distribution Media Format on a 3½-inch high
    /// density disk.
    Dmf35,
    /// 2.88 MB, 3½-inch extra density.
    Ed35,
}

impl FloppyMedia {
    pub const ALL: [Self; 6] = [
        Self::Dd525,
        Self::Hd525,
        Self::Dd35,
        Self::Hd35,
        Self::Dmf35,
        Self::Ed35,
    ];

    /// Tracks per side and sectors per track, of 512 bytes.
    pub fn geometry(self) -> (u8, u8) {
        match self {
            Self::Dd525 => (40, 9),
            Self::Hd525 => (80, 15),
            Self::Dd35 => (80, 9),
            Self::Hd35 => (80, 18),
            Self::Dmf35 => (80, 21),
            Self::Ed35 => (80, 36),
        }
    }

    pub fn size(self) -> u64 {
        let (tracks, sectors) = self.geometry();
        u64::from(tracks) * 2 * u64::from(sectors) * 512
    }

    pub fn of_size(size: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|media| media.size() == size)
    }

    fn inch525(self) -> bool {
        matches!(self, Self::Dd525 | Self::Hd525)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FloppyDrive {
    Dd525,
    Hd525,
    Hd35,
    Ed35,
}

impl FloppyDrive {
    pub fn takes(self, media: FloppyMedia) -> bool {
        match self {
            Self::Dd525 => media == FloppyMedia::Dd525,
            Self::Hd525 => media.inch525(),
            Self::Hd35 => !media.inch525() && media != FloppyMedia::Ed35,
            Self::Ed35 => !media.inch525(),
        }
    }

    pub fn fitting(media: impl IntoIterator<Item = FloppyMedia>) -> Option<Self> {
        let media: Vec<_> = media.into_iter().collect();
        [Self::Dd525, Self::Hd525, Self::Hd35, Self::Ed35]
            .into_iter()
            .find(|drive| media.iter().all(|&media| drive.takes(media)))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Floppy {
    pub drive: FloppyDrive,
    /// The disk in the drive, written in place.
    pub image: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Chipset {
    I440fx,
    Q35,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum X86Cpu {
    P6,
    X86_64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum X86Firmware {
    SeaBios,
    /// Q35 and x86-64 only, with SMM.
    Ovmf {
        secure_boot: bool,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Display {
    pub graphics_memory_mib: u32,
    pub backend: PathBuf,
    pub auto_resize: bool,
    /// Mach service name of the manager's display receiver.
    pub service: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Firmware {
    pub code: PathBuf,
    pub variables: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Processor {
    pub name: String,
    /// The host's nominal speed in MHz, which also clocks an emulated PMU;
    /// zero if unknown.
    pub mhz: u16,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Battery {
    /// Whether the host has a battery; without one it runs on AC power.
    pub present: bool,
    /// On AC power.
    pub online: bool,
    pub charging: bool,
    pub critical: bool,
    pub percent: u8,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Network {
    pub mac: [u8; 6],
    pub backend: NetworkBackend,
    /// A pcap file to record the adapter's frames in, both ways.
    pub capture: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum NetworkBackend {
    User {
        forwards: Vec<Forward>,
    },
    /// The adapter must use the bridge's address. A stream connects to
    /// `peer` directly, while datagrams also need a return `socket`.
    Bridge {
        socket: PathBuf,
        peer: PathBuf,
        mac: [u8; 6],
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Forward {
    pub protocol: Protocol,
    pub host: u16,
    pub guest: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// A request and the number its [`Event::Done`] carries.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Envelope {
    pub id: u64,
    pub request: Request,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Request {
    PowerButton,
    /// Stops the vCPUs and the virtual clock; done once they stopped.
    Pause,
    Resume,
    Reset,
    Quit,
    /// Saves the machine to a file and leaves it paused; should saving fail,
    /// the machine keeps the state it had.
    Save(PathBuf),
    /// Saves VM state and takes internal disk snapshot `name` at the same
    /// point, leaving the machine paused.
    Snapshot {
        name: String,
        state: PathBuf,
    },
    /// A USB HID keyboard usage going down or up.
    Key {
        usage: u8,
        down: bool,
    },
    /// The tablet's position in 0..=32767 on each axis, with buttons held
    /// (left, right and middle from bit 0).
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// Relative mouse motion in device units; button bits match [`Request::Pointer`].
    Motion {
        dx: i32,
        dy: i32,
        buttons: u8,
    },
    /// Wheel detents, positive away from the user and to the right.
    Scroll {
        vertical: i8,
        horizontal: i8,
    },
    Battery(Battery),
    Screenshot {
        path: PathBuf,
        head: u32,
    },
    Optical(Option<PathBuf>),
    Floppy(Option<PathBuf>),
    /// Attaches a host USB device (`accessory` is XPC data on macOS, usbfs
    /// path on Linux). Survives reset, detached on save.
    UsbAttach {
        id: u64,
        accessory: Vec<u8>,
    },
    UsbDetach(u64),
    /// Sets a head's preferred mode (`refresh_mhz` in millihertz). Zero size
    /// disconnects; heads start disconnected until given a viewport.
    Viewport {
        head: u32,
        width: u32,
        height: u32,
        refresh_mhz: u32,
    },
    /// Whether the host shows its own pointer over the guest's windows, so
    /// that the pictures leave out the guest's cursor.
    HostPointer(bool),
    /// Slows desktop display publishing in seamless mode while windows publish
    /// at full rate.
    DesktopPaced(bool),
    /// Sets link state on all network adapters; persists across resets in the
    /// session.
    NetworkCable(bool),
    /// Target bytes for the guest balloon to reclaim (`Some(0)` releases all;
    /// `None` returns to host memory-pressure tracking).
    Reclaim(Option<u64>),
    /// The wheel's turn in parts of a [`DETENT`], positive away from the user
    /// and to the right.
    Wheel {
        vertical: i16,
        horizontal: i16,
    },
    /// Crash-consistent disk-only snapshot: pauses briefly to snapshot all
    /// disks and copy `copies` `(src, dst)` atomically, then resumes.
    SnapshotDisks {
        name: String,
        copies: Vec<(PathBuf, PathBuf)>,
    },
}

/// Default first-head viewport before a console window sets one.
pub const VIEWPORT: (u32, u32) = (1920, 1080);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Event {
    Done {
        id: u64,
        result: Result<(), String>,
    },
    Running,
    Paused,
    Reset,
    NativeDisplay(bool),
    /// Whether the guest reads the tablet's positions: without, the host
    /// captures its pointer and sends motion.
    AbsolutePointer(bool),
    OpticalEjected,
    /// The guest ejected the removable disk, which stays empty for the rest
    /// of the session.
    RemovableEjected,
    UsbRemoved(u64),
    Notice(String),
    Report(Report),
    Exited(Exit),
    /// The guest put the machine to sleep, or it woke: a key press, a click or
    /// the power button wakes it.
    Asleep(bool),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Exit {
    PowerOff,
    /// [`Request::Quit`], or the manager closed the socket.
    Quit,
    Failed(String),
}

pub fn send<T: Serialize>(mut writer: impl Write, message: &T) -> io::Result<()> {
    let data = postcard::to_stdvec(message).map_err(io::Error::other)?;
    if data.len() > MAX_MESSAGE {
        return Err(io::Error::other("the message exceeds the size limit"));
    }
    let mut frame = (data.len() as u32).to_le_bytes().to_vec();
    frame.extend(data);
    writer.write_all(&frame)
}

/// Reads one message; `None` when the peer closed the stream between
/// messages.
pub fn receive<T: DeserializeOwned>(mut reader: impl Read) -> io::Result<Option<T>> {
    let mut length = [0; 4];
    match reader.read_exact(&mut length) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the message exceeds the size limit",
        ));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    postcard::from_bytes(&data)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
