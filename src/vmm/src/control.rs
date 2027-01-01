mod launch;

use crate::report::{self, Source};
use crate::{
    Error, Result,
    device::storage::scsi::Ejected,
    device::{
        display::{Adapter, Adapters},
        network::NetworkAdapter,
        system::{battery::Battery, ged::Ged, i8042::I8042, power::Power},
        usb::{
            hid,
            passthrough::{Hub, Passthrough},
        },
    },
    exec::{Stop, arm::Host},
    host::audio::{self, Ring},
    host::display::Sender,
    host::serial::Port,
    host::usb::Accessory,
    machine::{runtime::Control, saved::Image},
};
use launch::{build, status};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
};
use thufur_vmm_protocol::{self as protocol, DETENT, Envelope, Event, Exit, Request, Start};

pub type Events = Arc<dyn Fn(Event) + Send + Sync>;
pub type Log = Arc<dyn Fn() -> Box<dyn Write + Send> + Send + Sync>;

pub trait Board {
    fn control(&self) -> Control;
    fn restore(&self, path: &Path) -> Result<()> {
        self.load(Image::open(path)?)
    }
    fn load(&self, image: Image) -> Result<()>;
    fn run(&self) -> Result<Stop>;
    fn inputs(&self) -> Inputs {
        Inputs::default()
    }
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

pub trait Pointing: Send + Sync {
    /// Moves to `x` and `y` in 0..=0x7fff with `buttons` held, left, right
    /// and middle from bit 0.
    fn pointer(&self, x: u16, y: u16, buttons: u8);
    /// Scrolls by parts of a [`DETENT`], vertically away from the user and
    /// horizontally to the right.
    fn scroll(&self, vertical: i16, horizontal: i16);
    fn reading(&self) -> bool;
    /// Says whom to tell whether the guest reads them, now and on each
    /// change.
    fn on_reading(&self, reading: hid::Reading);
}

impl<const MOUSE: bool> Pointing for hid::Hid<hid::Pointer<MOUSE>> {
    fn pointer(&self, x: u16, y: u16, buttons: u8) {
        hid::Hid::pointer(self, x, y, buttons);
    }

    fn scroll(&self, vertical: i16, horizontal: i16) {
        hid::Hid::scroll(self, vertical, horizontal);
    }

    fn reading(&self) -> bool {
        hid::Hid::reading(self)
    }

    fn on_reading(&self, reading: hid::Reading) {
        hid::Hid::on_reading(self, reading);
    }
}

pub trait Mouse: Send + Sync {
    /// Moves by `dx` and `dy`, `dy` growing downward, with the tablet's
    /// buttons.
    fn motion(&self, dx: i32, dy: i32, buttons: u8);
    /// Scrolls by `vertical` parts of a [`DETENT`] away from the user.
    fn scroll(&self, vertical: i16);
}

impl Mouse for hid::TabletMouse {
    fn motion(&self, dx: i32, dy: i32, buttons: u8) {
        hid::TabletMouse::motion(self, dx, dy, buttons);
    }

    fn scroll(&self, vertical: i16) {
        hid::TabletMouse::scroll(self, vertical, 0);
    }
}

impl Mouse for I8042 {
    fn motion(&self, dx: i32, dy: i32, buttons: u8) {
        self.mouse(dx, dy, 0, buttons);
    }

    fn scroll(&self, vertical: i16) {
        I8042::scroll(self, vertical);
    }
}

pub trait Disc: Send + Sync {
    fn change(&self, path: Option<&Path>) -> Result<()>;
    fn on_eject(&self, ejected: Ejected);
    fn on_removable_eject(&self, ejected: Ejected);
}

pub trait Diskette: Send + Sync {
    fn change(&self, path: Option<&Path>) -> Result<()>;
}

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
    pub usb: Option<Arc<Hub>>,
    pub network: Vec<Arc<dyn NetworkAdapter>>,
}

#[derive(Clone)]
struct Controls {
    control: Control,
    inputs: Inputs,
}

fn input<'a, T>(device: &'a Option<T>, what: &str) -> Result<&'a T> {
    device
        .as_ref()
        .ok_or_else(|| Error::Config(format!("the machine has no {what}")))
}

fn scroll(inputs: &Inputs, vertical: i16, horizontal: i16) -> Result<()> {
    match (&inputs.tablet, &inputs.mouse) {
        (Some(tablet), Some(mouse)) if !tablet.reading() => mouse.scroll(vertical),
        _ => input(&inputs.tablet, "tablet")?.scroll(vertical, horizontal),
    }
    Ok(())
}

#[derive(Default)]
struct Slot {
    controls: Option<Controls>,
    /// `(width, height, refresh_mhz)` per head; reapplied after resets.
    viewports: BTreeMap<u32, (u32, u32, u32)>,
    host_pointer: bool,
    desktop_paced: bool,
    network_unplugged: bool,
    optical: Option<Option<PathBuf>>,
    floppy: Option<Option<PathBuf>>,
    removable_ejected: bool,
    usb: BTreeMap<u64, Arc<Passthrough>>,
    closed: bool,
    ended: bool,
}

#[derive(Default)]
struct Current {
    slot: Mutex<Slot>,
    changed: Condvar,
}

impl Current {
    fn network(self: &Arc<Self>, slot: &Slot, renew: bool) {
        let Some(controls) = &slot.controls else {
            return;
        };
        for adapter in &controls.inputs.network {
            adapter.plug(!renew && !slot.network_unplugged);
            if renew && !slot.network_unplugged {
                let adapter = Arc::downgrade(adapter);
                let current = Arc::clone(self);
                let control = controls.control.clone();
                thread::spawn(move || {
                    // A link pulse entirely inside a pause is invisible to the guest.
                    if !control.wait_running(std::time::Duration::from_millis(500)) {
                        return;
                    }
                    let slot = current.slot.lock().unwrap();
                    if !slot.network_unplugged
                        && !slot.closed
                        && let Some(adapter) = adapter.upgrade()
                    {
                        adapter.plug(true);
                    }
                });
            }
        }
    }

    fn renewal(self: &Arc<Self>) -> impl Fn() + use<> {
        let current = Arc::downgrade(self);
        move || {
            if let Some(current) = current.upgrade() {
                current.network(&current.slot.lock().unwrap(), true);
            }
        }
    }
}

pub type JoinNetwork =
    fn([u8; 6], Option<u8>) -> std::io::Result<(thufur_platform::LocalStream, u8)>;

#[derive(Clone, Default)]
pub struct Frontend {
    pub join_network: Option<JoinNetwork>,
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

/// Runs the machine until exit, ending `events` with [`Event::Exited`].
/// Closing `requests` quits the machine; [reports](crate::report) route to
/// `events` while it runs.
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
    let build = match build(&start, host, events, front, current) {
        Ok(build) => build,
        Err(error) => return Exit::Failed(error.to_string()),
    };
    loop {
        let renew = start.restore.is_some()
            && front.join_network.is_some()
            && start.machine.guest != protocol::Guest::BlackBerry10
            && start.machine.devices.iter().any(|device| {
                use protocol::{Device, NetworkBackend};
                matches!(device, Device::Network(_, nic) if matches!(nic.backend, NetworkBackend::User { .. }))
            });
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
            current.network(&slot, renew);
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
                    | Request::Wheel { .. }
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
        Request::SnapshotDisks { name, copies } => {
            controls.control.snapshot_disks(name, copies)?;
        }
        Request::Key { usage, down } => input(&inputs.keyboard, "keyboard")?.key(usage, down),
        Request::Pointer { x, y, buttons } => {
            input(&inputs.tablet, "tablet")?.pointer(x, y, buttons)
        }
        Request::Motion { dx, dy, buttons } => {
            input(&inputs.mouse, "mouse")?.motion(dx, dy, buttons)
        }
        Request::Scroll {
            vertical,
            horizontal,
        } => scroll(
            inputs,
            i16::from(vertical) * DETENT,
            i16::from(horizontal) * DETENT,
        )?,
        Request::Wheel {
            vertical,
            horizontal,
        } => scroll(inputs, vertical, horizontal)?,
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
