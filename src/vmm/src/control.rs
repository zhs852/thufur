//! The VMM's side of `thufur-vmm-protocol`: builds the machine the manager
//! describes, runs it again after each reset, applies requests in order and
//! reports the machine's state.
use crate::report::{self, Source};
use crate::{
    Error, Result,
    device::storage::scsi::Ejected,
    device::{
        display::{self, Adapter, Adapters},
        network::NetworkAdapter,
        pci::Rom,
        system::{battery, battery::Battery, ged::Ged, i8042::I8042, power::Power},
        usb::{
            hid,
            passthrough::{Hub, Passthrough},
        },
    },
    exec::{
        ArmBackend, ArmTranslator, Stop, Vm,
        arm::{ArmVm, Host},
        x86::Model,
    },
    host::audio::{self, Microphone, Ring},
    host::display::Sender,
    host::net::{capture::Capture, user},
    host::serial::Port,
    host::usb::Accessory,
    machine::{
        Network, Nic, Pci, arm, flat, pc, runtime::Control, saved::Image, smbios::Processor,
    },
};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
};
use thufur_platform::hypervisor::Obstacle;
use thufur_vmm_protocol::{self as protocol, Envelope, Event, Exit, Platform, Request, Start};

pub type Events = Arc<dyn Fn(Event) + Send + Sync>;
pub type Log = Arc<dyn Fn() -> Box<dyn Write + Send> + Send + Sync>;

/// What the server needs of a machine, whatever its board.
pub trait Board {
    fn control(&self) -> Control;
    /// Loads a saved machine of the same configuration; the
    /// next run continues it.
    fn restore(&self, path: &Path) -> Result<()> {
        self.load(Image::open(path)?)
    }
    fn load(&self, image: Image) -> Result<()>;
    fn run(&self) -> Result<Stop>;
    fn inputs(&self) -> Inputs {
        Inputs::default()
    }
    /// The rings the sound cards play into, for the host output.
    fn sound(&self) -> Vec<Arc<Ring>> {
        Vec::new()
    }
}

pub trait PowerButton: Send + Sync {
    fn press(&self);
}

impl PowerButton for Ged {
    fn press(&self) {
        self.power_button();
    }
}

impl PowerButton for Power {
    fn press(&self) {
        self.power_button();
    }
}

/// A machine's keyboard, taking HID usages.
pub trait Keys: Send + Sync {
    fn key(&self, usage: u8, down: bool);
}

impl Keys for hid::Keyboard {
    fn key(&self, usage: u8, down: bool) {
        hid::Keyboard::key(self, usage, down);
    }
}

impl Keys for I8042 {
    fn key(&self, usage: u8, down: bool) {
        I8042::key(self, usage, down);
    }
}

/// A machine's tablet, at absolute positions.
pub trait Pointing: Send + Sync {
    /// Moves to `x` and `y` in 0..=0x7fff with `buttons` held, left, right
    /// and middle from bit 0.
    fn pointer(&self, x: u16, y: u16, buttons: u8);
    /// Scrolls by detents, vertically away from the user and horizontally
    /// to the right.
    fn scroll(&self, vertical: i8, horizontal: i8);
    fn reading(&self) -> bool;
    /// Says whom to tell whether the guest reads them, now and on each
    /// change.
    fn on_reading(&self, reading: hid::Reading);
}

impl<const MOUSE: bool> Pointing for hid::Hid<hid::Pointer<MOUSE>> {
    fn pointer(&self, x: u16, y: u16, buttons: u8) {
        hid::Hid::pointer(self, x, y, buttons);
    }

    fn scroll(&self, vertical: i8, horizontal: i8) {
        hid::Hid::scroll(self, vertical, horizontal);
    }

    fn reading(&self) -> bool {
        hid::Hid::reading(self)
    }

    fn on_reading(&self, reading: hid::Reading) {
        hid::Hid::on_reading(self, reading);
    }
}

/// A machine's mouse, which moves by relative motion.
pub trait Mouse: Send + Sync {
    /// Moves by `dx` and `dy`, `dy` growing downward, with the tablet's
    /// buttons.
    fn motion(&self, dx: i32, dy: i32, buttons: u8);
    /// Scrolls by `vertical` detents away from the user.
    fn scroll(&self, vertical: i8);
}

impl Mouse for hid::TabletMouse {
    fn motion(&self, dx: i32, dy: i32, buttons: u8) {
        hid::TabletMouse::motion(self, dx, dy, buttons);
    }

    fn scroll(&self, vertical: i8) {
        hid::TabletMouse::scroll(self, vertical, 0);
    }
}

impl Mouse for I8042 {
    fn motion(&self, dx: i32, dy: i32, buttons: u8) {
        self.mouse(dx, dy, 0, buttons);
    }

    fn scroll(&self, vertical: i8) {
        self.mouse(0, 0, vertical.into(), 0);
    }
}

pub trait Disc: Send + Sync {
    fn change(&self, path: Option<&Path>) -> Result<()>;
    /// Says whom to tell when the guest ejects the disc.
    fn on_eject(&self, ejected: Ejected);
    /// Says whom to tell when the guest ejects the removable disk.
    fn on_removable_eject(&self, ejected: Ejected);
}

pub trait Diskette: Send + Sync {
    fn change(&self, path: Option<&Path>) -> Result<()>;
}

/// The devices requests reach, which a board without one leaves out.
#[derive(Clone, Default)]
pub struct Inputs {
    pub power: Option<Arc<dyn PowerButton>>,
    pub keyboard: Option<Arc<dyn Keys>>,
    pub tablet: Option<Arc<dyn Pointing>>,
    pub mouse: Option<Arc<dyn Mouse>>,
    pub battery: Option<Arc<Battery>>,
    pub display: Option<Arc<dyn Adapter>>,
    pub media: Option<Arc<dyn Disc>>,
    pub floppy: Option<Arc<dyn Diskette>>,
    /// The ports that take the host's USB devices.
    pub usb: Option<Arc<Hub>>,
    /// The network adapters, whose cables the host plugs.
    pub network: Vec<Arc<dyn NetworkAdapter>>,
}

/// What requests act on in the current machine.
#[derive(Clone)]
struct Controls {
    control: Control,
    inputs: Inputs,
}

/// What a request needs of the machine, or the error that it has none.
fn input<'a, T>(device: &'a Option<T>, what: &str) -> Result<&'a T> {
    device
        .as_ref()
        .ok_or_else(|| Error::Config(format!("the machine has no {what}")))
}

/// Builds each machine of a session around a log, with the disc the manager
/// last chose.
type Build = Box<dyn Fn(Box<dyn Write + Send>, &Slot) -> Result<Box<dyn Board>>>;

#[derive(Default)]
struct Slot {
    controls: Option<Controls>,
    /// The host's viewport for each display head, which every machine's
    /// display is given: width, height and refresh in millihertz.
    viewports: BTreeMap<u32, (u32, u32, u32)>,
    /// Whether the host shows its own pointer, which every machine's display
    /// is told.
    host_pointer: bool,
    /// Whether the host shows no display's picture, likewise.
    desktop_paced: bool,
    /// The host's network is gone, which every machine's adapters show as
    /// a pulled cable.
    network_unplugged: bool,
    /// The disc the manager last chose, which every later machine of the
    /// session starts with.
    optical: Option<Option<PathBuf>>,
    /// The floppy disk the manager last chose, likewise.
    floppy: Option<Option<PathBuf>>,
    /// The guest ejected the removable disk, which every later machine of
    /// the session has empty.
    removable_ejected: bool,
    /// The host's USB devices the manager gave, which every later machine
    /// of the session takes, by their names.
    usb: BTreeMap<u64, Arc<Passthrough>>,
    /// The manager closed its side: no machine starts again.
    closed: bool,
    /// The last machine ended.
    ended: bool,
}

#[derive(Default)]
struct Current {
    slot: Mutex<Slot>,
    changed: Condvar,
}

/// What the front end that runs the VMM gives the machines of a session.
#[derive(Clone, Default)]
pub struct Frontend {
    /// The display adapters it registers; a machine that names a display
    /// does not build without them.
    pub adapters: Option<Arc<dyn Adapters>>,
    /// The leases of a front end that shows the display in this process,
    /// which take the place of the description's display service.
    pub leases: Option<Arc<Sender>>,
    /// Where the machine's serial port goes; without, a machine that has the
    /// port transmits into its log.
    pub serial: Option<Arc<Port>>,
    /// Starts the machine on the translator even where hardware
    /// virtualization could run it. A restored machine keeps its backend.
    pub translate: bool,
}

/// The machine and its saved state, opened once for inspection and restore.
pub struct Launch {
    pub machine: protocol::Machine,
    pub restore: Option<Image>,
}

impl TryFrom<Start> for Launch {
    type Error = Error;

    fn try_from(start: Start) -> Result<Self> {
        Ok(Self {
            machine: start.machine,
            restore: start.restore.as_deref().map(Image::open).transpose()?,
        })
    }
}

/// Runs the machine `start` describes on `host` until it powers off, is
/// quit or fails, taking `requests` and reporting through `events`, which
/// ends with [`Event::Exited`]. `log` opens the firmware's debug output for
/// each machine. Requests that end with the stream quit the machine. The
/// machine's [reports](crate::report) go to `events` while it runs.
pub fn serve(
    start: impl TryInto<Launch, Error: std::fmt::Display>,
    host: Host,
    requests: impl Iterator<Item = Envelope> + Send + 'static,
    events: Events,
    log: Log,
    mut front: Frontend,
) -> Exit {
    let start = match start.try_into() {
        Ok(start) => start,
        Err(error) => {
            let exit = Exit::Failed(error.to_string());
            events(Event::Exited(exit.clone()));
            return exit;
        }
    };
    front.serial = start
        .machine
        .serial
        .then(|| front.serial.take().unwrap_or_else(|| Port::new(log())));
    {
        let events = Arc::clone(&events);
        report::set_sink(Some(Arc::new(move |report| events(Event::Report(report)))));
    }
    let current = Arc::<Current>::default();
    {
        let (current, events) = (Arc::clone(&current), Arc::clone(&events));
        thread::spawn(move || {
            for Envelope { id, request } in requests {
                let result = apply(&current, &events, request).map_err(|error| error.to_string());
                events(Event::Done { id, result });
            }
            let mut slot = current.slot.lock().unwrap();
            slot.closed = true;
            if let Some(controls) = &slot.controls {
                let _ = controls.control.quit();
            }
        });
    }
    let exit = run(start, host, &current, &events, &log, &front);
    report::flush();
    report::set_sink(None);
    current.slot.lock().unwrap().ended = true;
    current.changed.notify_all();
    events(Event::Exited(exit.clone()));
    exit
}

fn run(
    mut start: Launch,
    host: Host,
    current: &Arc<Current>,
    events: &Events,
    log: &Log,
    front: &Frontend,
) -> Exit {
    let build = match build(&start, host, events, front) {
        Ok(build) => build,
        Err(error) => return Exit::Failed(error.to_string()),
    };
    loop {
        let built = build(log(), &current.slot.lock().unwrap());
        let machine = match built.and_then(|machine| {
            if let Some(image) = start.restore.take() {
                machine.load(image)?;
            }
            Ok(machine)
        }) {
            Ok(machine) => machine,
            Err(error) => return Exit::Failed(error.to_string()),
        };
        {
            let mut slot = current.slot.lock().unwrap();
            if slot.closed {
                return Exit::Quit;
            }
            let inputs = machine.inputs();
            if let Some(display) = &inputs.display {
                for (&head, &(width, height, refresh_mhz)) in &slot.viewports {
                    display.display_info(head, width, height, refresh_mhz);
                }
                display.host_pointer(slot.host_pointer);
                display.desktop_paced(slot.desktop_paced);
            }
            for adapter in &inputs.network {
                adapter.plug(!slot.network_unplugged);
            }
            if let Some(tablet) = &inputs.tablet {
                let events = Arc::clone(events);
                tablet.on_reading(Arc::new(move |reading| {
                    events(Event::AbsolutePointer(reading));
                }));
            }
            if let Some(media) = &inputs.media {
                let (optical_current, optical_events) = (Arc::clone(current), Arc::clone(events));
                media.on_eject(Arc::new(move || {
                    optical_current.slot.lock().unwrap().optical = Some(None);
                    optical_events(Event::OpticalEjected);
                }));
                let (current, events) = (Arc::clone(current), Arc::clone(events));
                media.on_removable_eject(Arc::new(move || {
                    current.slot.lock().unwrap().removable_ejected = true;
                    events(Event::RemovableEjected);
                }));
            }
            if let Some(hub) = &inputs.usb {
                for (&id, device) in &slot.usb {
                    if let Err(error) = hub.plug(id, Arc::clone(device)) {
                        report::warning(Source::Vmm, format!("A host USB device: {error}"));
                    }
                }
            }
            let control = machine.control();
            let asleep = Arc::clone(events);
            control.watch_sleep(move |sleeping| asleep(Event::Asleep(sleeping)));
            slot.controls = Some(Controls { control, inputs });
        }
        current.changed.notify_all();
        events(Event::Running);
        let rings = machine.sound();
        // A host without an output device still runs the guest.
        let _output = (!rings.is_empty())
            .then(|| audio::play(rings))
            .and_then(|output| {
                output
                    .inspect_err(|error| {
                        report::warning(Source::Vmm, format!("No audio output: {error}"));
                    })
                    .ok()
            });
        let stop = machine.run();
        current.slot.lock().unwrap().controls = None;
        match stop {
            Ok(Stop::Reset) => events(Event::Reset),
            Ok(Stop::PowerOff) => return Exit::PowerOff,
            Ok(Stop::Requested) => return Exit::Quit,
            Err(error) => return Exit::Failed(error.to_string()),
        }
    }
}

enum Execution {
    Arm(Host, Option<arm::SavedHost>),
    Pc(pc::Backend),
    Flat(Option<String>),
}

impl Launch {
    fn execution(&self, host: Host, translate: bool) -> Result<Execution> {
        let machine = &self.machine;
        let image = self.restore.as_ref();
        if let Some(image) = image {
            image.check_machine(machine)?;
        }
        Ok(match &machine.platform {
            Platform::Arm64 { .. } => {
                let saved = image
                    .map(|image| arm::SavedHost::read(image, host))
                    .transpose()?;
                let host = match &saved {
                    Some(saved) => saved.host,
                    None if translate => ArmTranslator::host(),
                    None => host,
                };
                Execution::Arm(host, saved)
            }
            Platform::Pc { .. } => Execution::Pc(pc::Backend::select(machine, translate, image)?),
            Platform::Flat { gdb } => Execution::Flat(gdb.clone()),
        })
    }

    /// The backend a launch would use and why it fell back to translation.
    pub fn backend(&self, translate: bool) -> Result<(&'static str, Option<Obstacle>)> {
        let (hypervisor, fallback) = match self.execution(Host::probe(), translate)? {
            Execution::Arm(host, _) if host.translated => (None, host.fallback),
            Execution::Arm(..) => (ArmBackend::HYPERVISOR, None),
            Execution::Pc(backend) => (backend.hypervisor, backend.fallback),
            Execution::Flat(_) => (None, None),
        };
        if let Some(name) = hypervisor {
            return Ok((name, None));
        }
        thufur_translator::codegen::probe().map_err(Error::Config)?;
        Ok(("translator", fallback))
    }
}

fn build(start: &Launch, host: Host, events: &Events, front: &Frontend) -> Result<Build> {
    match start.execution(host, front.translate)? {
        Execution::Flat(gdb) => {
            let machine = start.machine.clone();
            Ok(Box::new(move |log, _| {
                Ok(Box::new(flat::Machine::new(flat::Config {
                    cpus: machine.cpus,
                    memory: u64::from(machine.memory_mib) << 20,
                    image: machine.firmware.code.clone(),
                    log,
                    gdb: gdb.clone(),
                })?))
            }))
        }
        Execution::Pc(backend) => {
            let configure = pc_configuration(start.machine.clone(), events, front)?;
            Ok(Box::new(move |log, slot| {
                let mut config = configure(log);
                if let Some(optical) = &slot.optical {
                    config.optical.clone_from(optical);
                }
                if let (Some(removable), true) = (&mut config.removable, slot.removable_ejected) {
                    *removable = None;
                }
                if let (Some(floppy), Some(image)) = (&mut config.floppy, &slot.floppy) {
                    floppy.image.clone_from(image);
                }
                (backend.build)(config)
            }))
        }
        Execution::Arm(host, saved) => {
            let configure = arm_configuration(start.machine.clone(), host, events, front)?;
            Ok(Box::new(move |log, slot| {
                let mut config = configure(log);
                if let Some(optical) = &slot.optical {
                    config.optical.clone_from(optical);
                }
                if let (Some(removable), true) = (&mut config.removable, slot.removable_ejected) {
                    *removable = None;
                }
                arm::build(config, saved.as_ref())
            }))
        }
    }
}

/// Checks that this VMM has the machine and returns what builds its
/// configuration around a log.
fn arm_configuration(
    machine: protocol::Machine,
    host: Host,
    events: &Events,
    front: &Frontend,
) -> Result<impl Fn(Box<dyn Write + Send>) -> arm::Config + use<>> {
    let unsupported = |what: &str| Err(Error::Config(format!("{what} is not available")));
    let Platform::Arm64 { secure_boot, .. } = machine.platform else {
        return unsupported("this machine");
    };
    if machine.guest == protocol::Guest::BlackBerry10 {
        return unsupported("BlackBerry 10 on ARM64");
    }
    if machine.floppy.is_some() {
        return unsupported("a floppy drive on ARM64");
    }
    let Some(variables) = machine.firmware.variables.clone() else {
        return Err(Error::Config("UEFI needs a variable store".into()));
    };
    let devices = catalog(&machine, events, front)?;
    let serial = front.serial.clone();
    let processor = Processor {
        name: machine.processor.name.clone(),
        mhz: machine.processor.mhz,
    };
    Ok(move |log| arm::Config {
        host,
        cpus: machine.cpus,
        memory: u64::from(machine.memory_mib) << 20,
        firmware: machine.firmware.code.clone(),
        variables: variables.clone(),
        disks: machine.disks.clone(),
        removable: machine.removable.clone(),
        optical: machine.optical.clone(),
        boot: machine.boot.clone(),
        zone: machine.zone,
        processor: processor.clone(),
        tpm: machine.tpm.clone(),
        battery: machine.battery.map(status),
        tools: machine.tools.clone(),
        vmport: machine.vmport.clone(),
        devices: devices.clone(),
        secure_boot,
        log,
        serial: serial.clone(),
        kernel: machine.kernel.clone(),
        el1_start: machine.guest == protocol::Guest::Windows,
    })
}

/// The catalog's devices `machine` names, its display one of the front end's adapters.
fn catalog(machine: &protocol::Machine, events: &Events, front: &Frontend) -> Result<Vec<Pci>> {
    let nic = |network: &protocol::Network| {
        let backend = match &network.backend {
            protocol::NetworkBackend::User { forwards } => {
                let forwards = forwards.iter().map(|forward| user::Forward {
                    protocol: match forward.protocol {
                        protocol::Protocol::Tcp => user::Protocol::Tcp,
                        protocol::Protocol::Udp => user::Protocol::Udp,
                    },
                    host: forward.host,
                    guest: forward.guest,
                });
                Network::User(user::Config {
                    forwards: forwards.collect(),
                    ..if machine.guest == protocol::Guest::BlackBerry10 {
                        user::Config::blackberry()
                    } else {
                        user::Config::default()
                    }
                })
            }
            protocol::NetworkBackend::Bridge { socket, peer, .. } => Network::Socket {
                local: socket.clone(),
                peer: peer.clone(),
            },
        };
        let capture = network
            .capture
            .as_deref()
            .map(|path| {
                Capture::create(path)
                    .map_err(|e| Error::Config(format!("creating {}: {e}", path.display())))
            })
            .transpose()?;
        Ok(Nic {
            mac: network.mac,
            network: backend,
            capture,
        })
    };
    let display = |options: &protocol::Display, board| -> Result<Pci> {
        let adapters = front.adapters.as_ref().ok_or_else(|| {
            Error::Config("this VMM has no display adapter for the machine's display".into())
        })?;
        let leases = match &front.leases {
            Some(leases) => Some(Arc::clone(leases)),
            None => options
                .service
                .as_deref()
                .map(Sender::connect)
                .transpose()?
                .map(Arc::new),
        };
        let native: display::Native = {
            let events = Arc::clone(events);
            Arc::new(move |on| events(Event::NativeDisplay(on)))
        };
        let card = adapters.card(display::Request {
            options,
            board,
            guest: machine.guest,
            leases,
            native,
        })?;
        Ok(Pci::Display(card))
    };
    let devices = machine
        .devices
        .iter()
        .map(|device| match device {
            protocol::Device::Display(options) => match machine.platform {
                Platform::Arm64 { identity, .. } => {
                    display(options, display::Board::Mmio { identity })
                }
                Platform::Pc { .. } => {
                    let rom = std::fs::read(machine.firmware.code.with_file_name(pc::VGA_BIOS))
                        .map_err(|e| Error::Config(format!("reading the VGA BIOS: {e}")))?;
                    display(
                        options,
                        display::Board::Vga {
                            vga_bios: Arc::new(Rom(rom)),
                        },
                    )
                }
                Platform::Flat { .. } => Err(Error::Config("this board has no display".into())),
            },
            protocol::Device::NativeDisplay(options) => match machine.platform {
                Platform::Pc {
                    chipset: protocol::Chipset::Q35,
                    cpu: protocol::X86Cpu::X86_64,
                    firmware: protocol::X86Firmware::Ovmf { .. },
                    ..
                } if machine.guest == protocol::Guest::Windows => display(
                    options,
                    display::Board::Mmio {
                        identity: protocol::Identity::Thufur,
                    },
                ),
                _ => Err(Error::Config(
                    "the native PC display requires x64 Windows on Q35 with UEFI".into(),
                )),
            },
            &protocol::Device::Network(model, ref network) => {
                Ok(Pci::Network(model, nic(network)?))
            }
            &protocol::Device::Sound(model, ref sound) => {
                Ok(Pci::Sound(model, sound.input.then(Microphone::new)))
            }
            protocol::Device::SharedFolder(options) => Ok(Pci::SharedFolder(options.clone())),
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(devices)
}

/// Checks that this VMM has the PC machine and returns what builds its
/// configuration around a log.
fn pc_configuration(
    machine: protocol::Machine,
    events: &Events,
    front: &Frontend,
) -> Result<impl Fn(Box<dyn Write + Send>) -> pc::Config + use<>> {
    let Platform::Pc {
        chipset,
        cpu,
        gdb,
        firmware,
    } = machine.platform.clone()
    else {
        return Err(Error::Config("this is not a PC machine".into()));
    };
    if machine.kernel.is_some() && firmware == protocol::X86Firmware::SeaBios {
        return Err(Error::Config("direct kernel boot needs UEFI".into()));
    }
    let blackberry = machine.guest == protocol::Guest::BlackBerry10;
    let devices = catalog(&machine, events, front)?;
    let serial = front.serial.clone();
    let processor = Processor {
        name: machine.processor.name.clone(),
        mhz: machine.processor.mhz,
    };
    let notice: pc::Notice = {
        let events = Arc::clone(events);
        Arc::new(move |text| events(Event::Notice(text)))
    };
    Ok(move |log| pc::Config {
        chipset: match chipset {
            protocol::Chipset::I440fx => pc::Chipset::I440fx,
            protocol::Chipset::Q35 => pc::Chipset::Q35,
        },
        model: match cpu {
            protocol::X86Cpu::P6 => Model::P6,
            protocol::X86Cpu::X86_64 => Model::X86_64,
        },
        cpus: machine.cpus,
        memory: u64::from(machine.memory_mib) << 20,
        firmware: machine.firmware.code.clone(),
        variables: machine.firmware.variables.clone(),
        secure_boot: firmware == protocol::X86Firmware::Ovmf { secure_boot: true },
        disks: machine.disks.clone(),
        removable: machine.removable.clone(),
        optical: machine.optical.clone(),
        floppy: machine.floppy.clone(),
        boot: machine.boot.clone(),
        zone: machine.zone,
        processor: processor.clone(),
        devices: devices.clone(),
        tpm: machine.tpm.clone(),
        battery: machine.battery.map(status),
        blackberry,
        boot_device: machine.boot_device.clone(),
        vmport: machine.vmport.clone(),
        notice: Arc::clone(&notice),
        gdb: gdb.clone(),
        log,
        serial: serial.clone(),
        kernel: machine.kernel.clone(),
        tools: machine.tools.clone(),
    })
}

fn status(battery: protocol::Battery) -> battery::Status {
    battery::Status {
        present: battery.present,
        online: battery.online,
        charging: battery.charging,
        critical: battery.critical,
        percent: battery.percent,
    }
}

/// Applies one request to the current machine, waiting for one while the
/// machine restarts.
fn apply(current: &Arc<Current>, events: &Events, request: Request) -> Result<()> {
    let controls = {
        let mut slot = current
            .changed
            .wait_while(current.slot.lock().unwrap(), |slot| {
                slot.controls.is_none() && !slot.ended
            })
            .unwrap();
        match request {
            Request::Viewport {
                head,
                width,
                height,
                refresh_mhz,
            } => {
                slot.viewports.insert(head, (width, height, refresh_mhz));
            }
            Request::HostPointer(on) => slot.host_pointer = on,
            Request::DesktopPaced(paced) => slot.desktop_paced = paced,
            Request::NetworkCable(plugged) => slot.network_unplugged = !plugged,
            _ => {}
        }
        match slot.controls.clone() {
            Some(controls) => controls,
            // The window's input that raced the guest's power off reaches a
            // machine that takes none any more: moot rather than refused.
            None if matches!(
                request,
                Request::Key { .. }
                    | Request::Pointer { .. }
                    | Request::Motion { .. }
                    | Request::Scroll { .. }
                    | Request::Viewport { .. }
                    | Request::HostPointer(_)
                    | Request::DesktopPaced(_)
                    | Request::NetworkCable(_)
                    | Request::Battery(_)
            ) =>
            {
                return Ok(());
            }
            None => return Err(Error::State(protocol::STOPPED.into())),
        }
    };
    let inputs = &controls.inputs;
    match request {
        // The power button, a key press or a click that wakes a sleeping
        // machine does only that, as on a PC, where the guest would
        // otherwise take a press of its power button after waking.
        Request::PowerButton if controls.control.wake() => {}
        Request::Key { down: true, .. } if controls.control.wake() => {}
        Request::Pointer { buttons, .. } | Request::Motion { buttons, .. }
            if buttons != 0 && controls.control.wake() => {}
        Request::PowerButton => input(&inputs.power, "power button")?.press(),
        Request::Pause => {
            controls.control.pause()?;
            events(Event::Paused);
        }
        Request::Resume => {
            controls.control.resume()?;
            events(Event::Running);
        }
        Request::Reset => controls.control.reset()?,
        Request::Quit => controls.control.quit()?,
        Request::Save(path) => {
            controls.control.save(path)?;
            events(Event::Paused);
        }
        Request::Snapshot { name, state } => {
            controls.control.snapshot(name, state)?;
            events(Event::Paused);
        }
        Request::Key { usage, down } => input(&inputs.keyboard, "keyboard")?.key(usage, down),
        Request::Pointer { x, y, buttons } => {
            input(&inputs.tablet, "tablet")?.pointer(x, y, buttons)
        }
        Request::Motion { dx, dy, buttons } => {
            input(&inputs.mouse, "mouse")?.motion(dx, dy, buttons)
        }
        // The wheel turns on the device the guest reads.
        Request::Scroll {
            vertical,
            horizontal,
        } => match (&inputs.tablet, &inputs.mouse) {
            (Some(tablet), Some(mouse)) if !tablet.reading() => mouse.scroll(vertical),
            _ => input(&inputs.tablet, "tablet")?.scroll(vertical, horizontal),
        },
        Request::Battery(battery) => input(&inputs.battery, "battery")?.set(status(battery))?,
        Request::Screenshot { path, head } => display(&controls)?
            .frame(head)
            .ok_or_else(|| Error::State("the display is off or shows no signal".into()))?
            .write_png(&path)?,
        Request::Viewport {
            head,
            width,
            height,
            refresh_mhz,
        } => display(&controls)?.display_info(head, width, height, refresh_mhz),
        Request::HostPointer(on) => display(&controls)?.host_pointer(on),
        Request::DesktopPaced(paced) => display(&controls)?.desktop_paced(paced),
        Request::Reclaim(bytes) => display(&controls)?
            .reclaim()
            .ok_or_else(|| Error::Config("the machine's guest returns no memory".into()))?
            .hold(bytes),
        Request::NetworkCable(plugged) => {
            if inputs.network.is_empty() {
                return Err(Error::Config("the machine has no network adapter".into()));
            }
            for adapter in &inputs.network {
                adapter.plug(plugged);
            }
        }
        // A reset rebuilds the machine with the disc and the diskette the
        // drives took, not with one they refused.
        Request::Optical(image) => {
            input(&inputs.media, "optical drive")?.change(image.as_deref())?;
            current.slot.lock().unwrap().optical = Some(image);
        }
        Request::Floppy(image) => {
            input(&inputs.floppy, "floppy drive")?.change(image.as_deref())?;
            current.slot.lock().unwrap().floppy = Some(image);
        }
        Request::UsbAttach { id, accessory } => {
            let hub = input(&inputs.usb, "USB port for host devices")?;
            let device = Passthrough::new(Accessory::open(&accessory).map_err(Error::Config)?);
            let (removed, events) = (Arc::downgrade(current), Arc::clone(events));
            device.on_gone(Box::new(move || {
                if let Some(current) = removed.upgrade() {
                    detach(&current, id);
                }
                events(Event::UsbRemoved(id));
            }));
            hub.plug(id, Arc::clone(&device)).map_err(Error::Config)?;
            current.slot.lock().unwrap().usb.insert(id, device);
        }
        Request::UsbDetach(id) => {
            if !detach(current, id) {
                return Err(Error::Config("the machine has no such USB device".into()));
            }
        }
    }
    Ok(())
}

/// Takes host USB device `id` off the session and the current machine;
/// false if neither had it.
fn detach(current: &Current, id: u64) -> bool {
    let mut slot = current.slot.lock().unwrap();
    let held = slot.usb.remove(&id).is_some();
    let hub = slot
        .controls
        .as_ref()
        .and_then(|controls| controls.inputs.usb.clone());
    drop(slot);
    let plugged = hub.is_some_and(|hub| hub.unplug(id));
    held || plugged
}

fn display(controls: &Controls) -> Result<&dyn Adapter> {
    input(&controls.inputs.display, "display").map(Arc::as_ref)
}
