//! Messages between the manager and its `thufur vm` worker over pipes, each a
//! little-endian `u32` length and its postcard encoding. The manager sends
//! the [`VERSION`] it speaks, then a [`Start`] describing the hardware of a VM and the files behind it, then
//! numbered [`Request`]s; the VMM builds exactly that machine, answers every
//! request with [`Event::Done`] and reports the machine's state as it
//! changes.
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

/// The version of these messages, the first one the manager sends. A worker
/// serves only a manager of its own version; a later version keeps every
/// released one it still serves beside it.
pub const VERSION: u32 = 1;

/// A wheel detent in [`Request::Wheel`]'s units, as HID and Windows count it.
pub const DETENT: i16 = 120;

/// The largest message either side accepts.
pub const MAX_MESSAGE: usize = 1 << 20;

/// Why a request that crossed the machine's end was rejected.
pub const STOPPED: &str = "the machine has stopped";

/// The first message: the machine, and the saved state it continues, if any.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Start {
    pub machine: Machine,
    pub restore: Option<PathBuf>,
}

/// The board, its fixed devices' backing and the optional devices.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Machine {
    pub guest: Guest,
    pub platform: Platform,
    pub cpus: u32,
    pub memory_mib: u32,
    pub firmware: Firmware,
    /// The hard disks' images, qcow2 or raw, which the board places in
    /// order on its controller's positions.
    pub disks: Vec<PathBuf>,
    /// A removable disk, which the board places after the hard disks: an ATA
    /// device that reports removable media, as Windows Setup needs to find an
    /// answer file on it, with its raw image or, once the guest ejected it,
    /// none.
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
    /// The TPM's permanent state file, if the machine has a TPM.
    pub tpm: Option<PathBuf>,
    /// The host battery's status, if the machine has a battery.
    pub battery: Option<Battery>,
    /// The catalog's devices in the order the board places them: each in its
    /// class's usual slot while that is free, the rest in the lowest free
    /// slots, so a device set keeps its slots every boot.
    pub devices: Vec<Device>,
    /// The Thufur Tools session's socket, which the carrier connects to on
    /// the machine's USB controller.
    pub tools: Option<PathBuf>,
    /// VMware's backdoor port beyond the display's own calls, on a PC or an
    /// ARM64 machine: its time and its guest RPC, which VMware Tools and
    /// open-vm-tools speak.
    pub vmport: Option<Vmport>,
    /// The entry to choose in BlackBerry 10's boot menu.
    pub boot_device: Option<String>,
    /// Whether the guest finds a serial port: the PL011 with an interrupt
    /// and a description on ARM64, a 16550A as COM1 on a PC.
    pub serial: bool,
    /// A kernel UEFI starts in place of the boot devices.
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

/// The backdoor port's guest RPC.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Vmport {
    /// The socket of the session that serves the guest RPC, which the port
    /// connects to; without one every request fails.
    pub session: Option<PathBuf>,
}

/// What passes between the backdoor port and the session serving its guest
/// RPC, each message as [`send`] frames it. A guest program opens channels of
/// two kinds: on an RPCI channel it sends requests and takes each reply at
/// once, so the port waits for the session's [`Relay::Reply`]; on a TCLO
/// channel it polls for the host's commands, sending the result of the last,
/// and the port hands it the next of the session's [`Relay::Command`]s, or
/// nothing. Each connection starts with the channels already open.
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
    /// A request on an RPCI channel, which waits for its reply.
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
    /// The session's reply to the channel's request.
    Reply {
        channel: u16,
        text: Vec<u8>,
    },
    /// A command for a TCLO channel, which the guest takes as it polls.
    Command {
        channel: u16,
        text: Vec<u8>,
    },
}

/// A device of the catalog with its options; every board carries each.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Device {
    /// The board's default display adapter.
    Display(Display),
    Network(NetworkModel, Network),
    Sound(SoundModel, Sound),
    /// The shared folder as virtio-fs, for guests that drive it.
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

    /// Whether the card records, from the host's sound input.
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

/// A display adapter's PCI identity.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Identity {
    /// VMware's, for VMware's drivers and every other guest's.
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
        /// Where a debugger may connect, stopping the running guest, as
        /// `tcp:ADDRESS` or `unix:PATH`.
        gdb: Option<String>,
    },
    /// The minimal x86 board, whose firmware is a flat image; a debugger
    /// connects at `gdb`, as `tcp:ADDRESS` or `unix:PATH`.
    Flat { gdb: Option<String> },
}

/// How many disks a machine holds beside its optical drive: PIIX IDE's
/// three free positions on i440FX, and AHCI's five free ports on Q35 and
/// ARM64. The configuration validates against these and the boards place by
/// them.
pub const IDE_DISKS: usize = 3;
pub const AHCI_DISKS: usize = 5;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Boot {
    /// The disk at this index of [`Machine::disks`].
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

/// A floppy drive, the smallest that takes every image of its machine.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum FloppyDrive {
    /// 360 KB, 5¼-inch.
    Dd525,
    /// 1.2 MB, 5¼-inch, which also reads 360 KB disks.
    Hd525,
    /// 1.44 MB, 3½-inch, which also reads 720 KB and DMF disks.
    Hd35,
    /// 2.88 MB, 3½-inch, which reads every 3½-inch disk.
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

    /// The smallest drive that takes every one of `media`, if one does.
    pub fn fitting(media: impl IntoIterator<Item = FloppyMedia>) -> Option<Self> {
        let media: Vec<_> = media.into_iter().collect();
        [Self::Dd525, Self::Hd525, Self::Hd35, Self::Ed35]
            .into_iter()
            .find(|drive| media.iter().all(|&media| drive.takes(media)))
    }
}

/// The floppy drive A:, which a machine has while its storage holds floppy
/// images.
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
    /// The render backend the device library loads.
    pub backend: PathBuf,
    /// Whether the guest's desktop follows the host's display size.
    pub auto_resize: bool,
    /// The Mach service of the manager's display receiver, which takes the heads'
    /// leases.
    pub service: Option<String>,
}

/// The firmware image and, for UEFI, its variable store.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Firmware {
    pub code: PathBuf,
    pub variables: Option<PathBuf>,
}

/// The processor the firmware tables report.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Processor {
    /// The host's brand string, or Thufur's virtual processor name.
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

/// What a network adapter's frames connect to.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum NetworkBackend {
    /// The user network, with its port forwards from the host's loopback.
    User { forwards: Vec<Forward> },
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
    /// Presses the power button, which asks the guest to shut down.
    PowerButton,
    /// Stops the vCPUs and the virtual clock; done once they stopped.
    Pause,
    Resume,
    /// Restarts the machine from its firmware.
    Reset,
    /// Ends the machine without asking the guest.
    Quit,
    /// Saves the machine to a file and leaves it paused; should saving fail,
    /// the machine keeps the state it had.
    Save(PathBuf),
    /// Saves the machine to `state` and takes the disk's internal snapshot
    /// `name` of the same moment, leaving the machine paused like
    /// [`Request::Save`]. Applying the disk snapshot and restoring `state`
    /// returns to it.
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
    /// The mouse's motion by device units, with the same buttons held, which
    /// a program that holds the pointer reads.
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
    /// Writes what a display head shows to a file as a PNG image.
    Screenshot {
        path: PathBuf,
        head: u32,
    },
    /// Puts an image in the optical drive, or empties it, as a disc change
    /// the guest sees.
    Optical(Option<PathBuf>),
    Floppy(Option<PathBuf>),
    /// Gives the machine a USB device of the host's as `id`, which later
    /// requests and events name: the host's handle for it, which the VMM
    /// opens for itself (on macOS an AccessoryAccess accessory's XPC
    /// representation, on Linux its usbfs node's path). The device
    /// stays through the machine's resets; a save carries it off, so the
    /// guest of a restored machine sees it leave.
    UsbAttach {
        id: u64,
        accessory: Vec<u8>,
    },
    /// Takes host USB device `id` off the machine and closes it.
    UsbDetach(u64),
    /// The host's viewport for a display head: its size in pixels and its
    /// nominal refresh in millihertz, which the native driver offers as the
    /// head's preferred mode. A zero size disconnects the head; a head that
    /// was never given one starts disconnected, so every front end gives the
    /// first head [`VIEWPORT`] until it shows the machine at another size.
    Viewport {
        head: u32,
        width: u32,
        height: u32,
        refresh_mhz: u32,
    },
    /// Whether the host shows its own pointer over the guest's windows, so
    /// that the pictures leave out the guest's cursor.
    HostPointer(bool),
    /// Whether the host shows no display's picture, as seamless mode does
    /// while every guest window shows its own, so that the displays publish
    /// at a slow pace and only the windows at the guest's.
    DesktopPaced(bool),
    /// Plugs the network adapters' cables in or pulls them out, as the
    /// host's network behind them comes and goes: the guest sees the link
    /// change, and no frame passes while they are out. Every later machine
    /// of the session starts so.
    NetworkCable(bool),
    /// Holds what the host would like a guest to return of its memory while
    /// it runs at this many bytes, which a guest whose driver can returns
    /// as far as it can spare them, and zero lets it take everything back;
    /// or lets that follow how short of memory the host is again, as it
    /// does from the start.
    Reclaim(Option<u64>),
    /// The wheel's turn in parts of a [`DETENT`], positive away from the user
    /// and to the right.
    Wheel {
        vertical: i16,
        horizontal: i16,
    },
    /// Takes the internal snapshot `name` of every disk without the
    /// machine's memory, and copies the files `copies` names, each a source
    /// and a new file, of the same moment. The machine holds still
    /// meanwhile and then goes on as it was, so its guest finds the
    /// snapshot as after a power loss.
    SnapshotDisks {
        name: String,
        copies: Vec<(PathBuf, PathBuf)>,
    },
}

/// The viewport a fresh machine's first head starts with, in pixels, where
/// no window gives another: headless runs, and the app's machines before
/// their console opens.
pub const VIEWPORT: (u32, u32) = (1920, 1080);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Event {
    /// A request finished, or was rejected with the reason.
    Done {
        id: u64,
        result: Result<(), String>,
    },
    /// The machine runs: after starting, resuming or a reset.
    Running,
    Paused,
    /// The machine restarts from its firmware, at the guest's or the manager's
    /// request.
    Reset,
    /// The guest's native display driver started or stopped presenting.
    NativeDisplay(bool),
    /// Whether the guest reads the tablet's positions: without, the host
    /// captures its pointer and sends motion.
    AbsolutePointer(bool),
    /// The guest ejected the disc in the optical drive.
    OpticalEjected,
    /// The guest ejected the removable disk, which stays empty for the rest
    /// of the session.
    RemovableEjected,
    /// Host USB device `id` left the host, and with it the machine.
    UsbRemoved(u64),
    /// Something the user needs to do, which the machine could not.
    Notice(String),
    /// An error or warning of the machine's, for its log.
    Report(Report),
    /// The machine ended; nothing follows.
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
    /// The machine could not be built or failed while running.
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
