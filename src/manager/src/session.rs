mod queue;
mod state;
mod tools;
mod vmm;

use crate::{
    Resources,
    config::{BlackBerryDevice, PortMapping, Protocol},
    display::Display,
    input::{self, Event},
    logs::{self, Archive},
    profile,
    storage::{self, Machine},
    ves,
};
use queue::Commands;
use state::SessionState;
pub use state::{Desktop, State, Status, UsbDevice};
use std::{
    collections::BTreeSet,
    fs,
    net::{TcpListener, UdpSocket},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use thufur_guest::protocol::message::FirmwareSetting;
use thufur_network::{Bridge, Bridged};
use thufur_vmm_protocol::Severity;
use uuid::Uuid;

/// What the manager does once a guest that asked to restart with a firmware
/// setting changed has shut down.
pub(crate) type Relaunch = Box<dyn FnOnce(FirmwareSetting) + Send>;

/// What a session starts with: how the machine comes up, who may use it
/// and what starts it again after its guest asks.
pub(crate) struct Launch {
    /// Whether the machine comes up from a saved state.
    pub restore: bool,
    /// Whether agents may use the machines, which decides the idle pause of
    /// a machine that leaves it to the default.
    pub agents_enabled: Arc<AtomicBool>,
    pub relaunch: Relaunch,
}

/// How long a file an outside client moves may take to cross.
const FILE: std::time::Duration = std::time::Duration::from_secs(600);

pub enum Action {
    Peripheral(
        crate::peripherals::Operation,
        std::sync::mpsc::SyncSender<Result<crate::peripherals::Peripherals, String>>,
    ),
    Usb(Usb, std::sync::mpsc::SyncSender<Result<(), String>>),
    /// Takes the named snapshot of the machine as it runs.
    Snapshot(String, std::sync::mpsc::SyncSender<Result<Uuid, String>>),
    Pause,
    Resume,
    Stop,
    Restart,
    ForceStop,
    SaveState,
    CommitState(u64),
    CancelState(u64, String),
    Input(Event),
    DisplayInfo(crate::display::Info),
    HostPointer(bool),
    DesktopPaced(bool),
    /// Whether the bridge's network is there, which the guest sees as its
    /// adapter's cable.
    NetworkCable(bool),
    Ves(ves::Control),
}

/// What the app asks of a machine's USB devices from the host.
pub enum Usb {
    /// The host's handle for a device, as `api::UsbAccessory::accessory`,
    /// named by its ID.
    Attach {
        device: u64,
        name: String,
        accessory: Vec<u8>,
    },
    Detach(u64),
}

pub struct Session {
    pub(crate) memory: u32,
    /// The Thufur Tools session on the host's pasteboard, for machines that
    /// carry them, until the machine ends: the manager keeps this session
    /// for its state until the machine's next start.
    tools: Arc<Mutex<Option<Arc<thufur_desktop::Tools>>>>,
    artwork: Arc<Mutex<Option<Vec<u8>>>>,
    applications: Arc<Mutex<Vec<crate::api::GuestApplication>>>,
    window_icons: Arc<Mutex<Vec<crate::api::GuestWindowIcon>>>,
    tray: Arc<Mutex<Vec<crate::api::GuestTrayIcon>>>,
    graphics_reservation: u32,
    blackberry_device: Option<BlackBerryDevice>,
    state: Arc<SessionState>,
    pub display: Arc<Display>,
    commands: Arc<Commands>,
    worker: Mutex<Option<JoinHandle<()>>>,
    pub(crate) archive: Archive,
    recorded_transport_error: Mutex<Option<String>>,
    preview: Arc<Mutex<Option<Arc<crate::display::Preview>>>>,
    /// Whether seamless mode and the console show the host's own pointer.
    host_pointers: Mutex<[bool; 2]>,
    /// Whether the displays publish slowly, as no viewer shows them.
    desktop_paced: Arc<AtomicBool>,
}

/// The viewers that may show the host's own pointer over the guest.
const SEAMLESS: usize = 0;
const CONSOLE: usize = 1;

#[derive(Default)]
pub(crate) struct Reservations {
    pub ports: BTreeSet<(Protocol, u16)>,
    pub memory: u64,
    pub graphics: u64,
}

impl Reservations {
    // The configuration already rules out zero and duplicate host ports.
    fn reserve_ports(
        &self,
        mappings: &[PortMapping],
    ) -> Result<(Vec<TcpListener>, Vec<UdpSocket>), String> {
        let (mut tcp, mut udp) = (Vec::new(), Vec::new());
        for mapping in mappings {
            let port = mapping.host_port;
            let protocol = mapping.protocol;
            if self.ports.contains(&(protocol, port)) {
                return Err(format!(
                    "{} port {port} is already assigned to another running VM.",
                    protocol.name()
                ));
            }
            let address = ("127.0.0.1", port);
            match protocol {
                Protocol::Tcp => TcpListener::bind(address).map(|listener| tcp.push(listener)),
                Protocol::Udp => UdpSocket::bind(address).map(|socket| udp.push(socket)),
            }
            .map_err(|e| format!("Cannot allocate {} host port {port}: {e}", protocol.name()))?;
        }
        Ok((tcp, udp))
    }
}

impl Session {
    pub(crate) fn graphics_reservation(&self) -> u64 {
        u64::from(self.graphics_reservation) + self.display.pool_bytes().div_ceil(1024 * 1024)
    }

    pub(crate) fn launch(
        machine: &mut Machine,
        resources: &Resources,
        logs: &logs::Store,
        occupied: &Reservations,
        updates: &crate::updates::Channels,
        launch: Launch,
    ) -> Result<Self, String> {
        let Launch {
            restore,
            agents_enabled,
            relaunch,
        } = launch;
        machine.config.validate()?;
        machine.config.check_host()?;
        let host = crate::host::Resources::read()?;
        let lock = storage::lock(&machine.path)?;
        let disks = storage::standalone_disks(resources, &machine.path, &machine.config)?;
        let removable_disk = thufur_config::bundle::removable(&machine.path, &machine.config)?;
        let iso = machine
            .config
            .storage
            .optical_images()
            .next()
            .map(|name| storage::images::path(&machine.path, name))
            .transpose()?;
        let floppies = machine
            .config
            .storage
            .floppy_images()
            .map(|name| thufur_config::bundle::floppy(&machine.path, name))
            .collect::<Result<Vec<_>, _>>()?;
        let floppy_drive = (!floppies.is_empty())
            .then(|| thufur_config::bundle::floppy_drive(&floppies))
            .transpose()?;
        let reservations = occupied.reserve_ports(&machine.config.network.port_mappings)?;
        let runtime = thufur_config::bundle::runtime_directory("display")?;
        let archive = logs.archive(&machine.config.name);
        for key in storage::unknown_keys(&machine.path).unwrap_or_default() {
            let message = format!("config.toml has no key {key}; it stays as written.");
            let _ = archive.record(Severity::Warning, &message, None);
        }
        // The Thufur Tools session reports its agent once the state exists.
        let reported = Arc::new(tools::Reported::default());
        if !restore {
            storage::write_config(&machine.path, &machine.config)
                .map_err(|error| format!("Cannot save VM configuration: {error}"))?;
        }
        let display = Arc::new(Display::new(
            Arc::clone(&updates.frames),
            Arc::clone(&updates.state),
        ));
        let (display_worker, service) = display.listen(&runtime)?;
        let setup = (|| {
            fs::create_dir(runtime.join("tmp")).map_err(|e| e.to_string())?;
            let images = machine
                .config
                .storage
                .optical_images()
                .map(|name| storage::images::path(&machine.path, name))
                .collect::<Result<Vec<_>, _>>()?;
            thufur_config::bundle::variables(
                &machine.path,
                &machine.config,
                &resources.firmware,
                restore,
            )?;
            let hardware = profile::Hardware::for_launch(
                &machine.config,
                &machine.path,
                restore,
                |memory, svga3| {
                    host.graphics_memory(
                        machine.config.hardware.memory,
                        occupied.memory,
                        occupied.graphics,
                        memory,
                        svga3,
                    )
                },
            )?;
            let architecture = machine.config.hardware.architecture;
            let vmport = machine.config.has_vmport();
            let tools = tools::start(&machine.config, &runtime, &reported, &archive)?;
            let source = resources.firmware.join(machine.config.firmware());
            let firmware = if architecture == crate::config::Architecture::Aarch64 {
                let code = runtime.join("uefi-code.fd");
                crate::firmware::copy(architecture, &source, &code)?;
                code
            } else {
                source
            };
            // The VMM keeps the TPM's permanent state in one file.
            let tpm = hardware
                .tpm
                .then(|| thufur_config::bundle::tpm_state(&machine.path, !restore))
                .transpose()?;
            let saved = hardware
                .optical
                .as_ref()
                .and_then(|optical| optical.image.as_ref())
                .map(|image| machine.path.join(image));
            let optical = if hardware.optical.is_some() {
                saved
            } else {
                iso.clone()
            };
            let floppy = match restore {
                true => hardware
                    .floppy
                    .as_ref()
                    .map(|image| machine.path.join(image)),
                false => floppies.first().cloned(),
            };
            let bridge = machine
                .config
                .network
                .bridged()
                .then(|| {
                    Bridge::start(
                        machine.config.network.interface.as_deref(),
                        &machine.config.id,
                        &runtime.join("net"),
                        &runtime.join("net.vm"),
                    )
                })
                .transpose()?;
            let start = thufur_vmm_protocol::Start {
                machine: vmm::machine(
                    &machine.config,
                    &hardware,
                    bridge
                        .as_ref()
                        .map(|bridge| thufur_vmm_protocol::NetworkBackend::Bridge {
                            socket: runtime.join("net.vm"),
                            peer: runtime.join("net"),
                            mac: bridge.mac(),
                        }),
                    thufur_config::machine::Files {
                        bundle: &machine.path,
                        disks: &disks,
                        // A guest that ejected the disk before its state was
                        // saved has the drive empty.
                        removable: if hardware.removable_ejected {
                            Some(None)
                        } else {
                            removable_disk.as_deref().map(Some)
                        },
                        optical: optical.as_deref(),
                        floppy: floppy_drive.map(|drive| thufur_vmm_protocol::Floppy {
                            drive,
                            image: floppy.clone(),
                        }),
                        firmware: &firmware,
                        variables: machine.path.join(architecture.vars_file()),
                        tpm,
                        tools: tools.as_ref().map(|_| runtime.join("g")),
                        vmport: tools.as_ref().filter(|_| vmport).map(|_| runtime.join("v")),
                        shared_folder: (tools.as_ref())
                            .filter(|_| machine.config.has_shared_folder_device())
                            .map(|_| runtime.join("f")),
                        backend: &resources.backend,
                        service: Some(&service),
                    },
                ),
                restore: restore.then(|| machine.path.join(thufur_config::bundle::SAVED_STATE)),
            };
            drop(reservations);
            let translate = !machine.config.hardware.accelerated;
            let (child, control) = vmm::spawn(resources, &runtime, &start, translate)?;
            let removable = crate::peripherals::Removable {
                images,
                optical,
                floppy_drive,
                floppies,
                floppy,
                disk_ejected: hardware.removable_ejected,
                tools_after_setup: resources.tools.clone().filter(|_| {
                    !hardware.removable_ejected
                        && machine.config.storage.removable.as_deref()
                            == Some(storage::setup::ENTRY)
                        && machine.config.supports_guest_tools()
                }),
            };
            Ok((child, archive, hardware, removable, control, tools, bridge))
        })();
        let (mut child, archive, hardware, removable, control, tools, bridge) = match setup {
            Ok(values) => values,
            Err(error) => {
                display.close();
                let _ = display_worker.join();
                return Err(error);
            }
        };
        if let Some(bridge) = &bridge {
            let commands = Arc::clone(&reported.commands);
            bridge.on_link(move |plugged| {
                let _ = commands.send(Action::NetworkCable(plugged));
            });
        }
        let state = Arc::new(SessionState {
            value: Mutex::new(State {
                status: Status::Starting,
                ports: machine.config.network.port_mappings.clone(),
                pid: Some(child.id()),
                ..State::default()
            }),
            updates: Arc::clone(&updates.state),
            changed: Condvar::new(),
            desktop: Mutex::default(),
            desktop_updates: Arc::clone(&updates.desktop),
            activity: Mutex::new(Instant::now()),
            agents_enabled,
        });
        let _ = reported.state.set(Arc::clone(&state));
        let receiver = Arc::clone(&reported.commands);
        let shared_state = Arc::clone(&state);
        let shared_display = Arc::clone(&display);
        let stderr = logs::Tail::follow(child.stderr.take().unwrap());
        let session_archive = archive.clone();
        let blackberry_device = machine.config.guest.blackberry_device;
        let state_path = machine.path.join(thufur_config::bundle::SAVED_STATE);
        let preview = Arc::new(Mutex::new(None));
        let saved_preview = Arc::clone(&preview);
        let graphics_reservation = hardware.graphics_reservation();

        let guest_power = tools.clone();
        let tools = Arc::new(Mutex::new(tools));
        let ended = Arc::clone(&tools);
        let auto_resize = machine.config.graphics.resizes();
        let power = machine.config.power;
        let asked_firmware = Arc::clone(&reported.firmware);
        let worker = thread::spawn(move || {
            let _lock = lock;
            // Close the bridge before removing its sockets.
            let _runtime = runtime;
            let _bridge = bridge;
            vmm::supervise(
                vmm::Session {
                    child,
                    control,
                    hardware,
                    removable,
                    disks,
                    path: state_path,
                    restore,
                    preview: saved_preview,
                    tools: guest_power,
                    auto_resize,
                    power,
                    firmware: asked_firmware,
                    relaunch,
                },
                (session_archive, stderr),
                shared_state,
                (shared_display, display_worker),
                receiver,
            );
            ended.lock().unwrap().take();
        });
        Ok(Self {
            memory: machine.config.hardware.memory,
            tools,
            artwork: Arc::clone(&reported.artwork),
            applications: Arc::clone(&reported.applications),
            window_icons: Arc::clone(&reported.window_icons),
            tray: Arc::clone(&reported.tray),
            graphics_reservation,
            blackberry_device,
            state,
            display,
            commands: Arc::clone(&reported.commands),
            worker: Mutex::new(Some(worker)),
            archive,
            recorded_transport_error: Mutex::new(None),
            preview,
            host_pointers: Mutex::new([false; 2]),
            desktop_paced: Arc::clone(&reported.desktop_paced),
        })
    }

    pub fn desktop(&self) -> Desktop {
        self.state.desktop()
    }

    pub fn state(&self) -> State {
        let mut state = self.state.get();
        let transport = self.display.error.lock().unwrap().clone();
        let mut recorded = self.recorded_transport_error.lock().unwrap();
        if transport != *recorded {
            if let Some(error) = &transport {
                let _ = self.archive.record(Severity::Error, error, None);
            }
            recorded.clone_from(&transport);
        }
        state.display_error = transport.or(state.display_error);
        state
    }

    pub fn action(&self, action: Action) -> Result<(), String> {
        let status = self.state().status;
        let valid = match action {
            Action::Peripheral(_, _) | Action::Usb(_, _) | Action::Snapshot(_, _) => {
                matches!(status, Status::Running | Status::Paused)
            }
            Action::Pause => status == Status::Running,
            Action::Resume => status == Status::Paused,
            Action::Stop => status.active() && status != Status::Stopping,
            Action::ForceStop => status.active(),
            Action::SaveState => {
                matches!(status, Status::Starting | Status::Running | Status::Paused)
            }
            Action::Restart => {
                matches!(status, Status::Running | Status::Paused)
            }
            Action::CommitState(generation) | Action::CancelState(generation, _) => {
                let state = self.state();
                status == Status::Saving && state.save_ready && state.save_generation == generation
            }
            Action::Input(_) | Action::DisplayInfo(_) | Action::NetworkCable(_) => {
                matches!(status, Status::Running | Status::Paused)
            }
            // How the viewers show the pointer holds for the whole run, from
            // its start on.
            Action::HostPointer(_) | Action::DesktopPaced(_) => status.active(),
            Action::Ves(_) => status == Status::Running,
        };
        if !valid {
            // Window focus and queued input can outlive a save or shutdown.
            if matches!(
                action,
                Action::Input(_)
                    | Action::DisplayInfo(_)
                    | Action::HostPointer(_)
                    | Action::DesktopPaced(_)
            ) {
                return Ok(());
            }
            return Err(
                "This action is unavailable in the virtual machine's current state.".into(),
            );
        }
        // A cable plugged by the bridge, or the console looking at the
        // machine's drives every couple of seconds, is not someone using it.
        if !matches!(
            action,
            Action::NetworkCable(_) | Action::Peripheral(crate::peripherals::Operation::Query, _)
        ) {
            self.state.touch();
        }
        if !matches!(
            action,
            Action::Input(_)
                | Action::DisplayInfo(_)
                | Action::HostPointer(_)
                | Action::DesktopPaced(_)
                | Action::Peripheral(crate::peripherals::Operation::Query, _)
        ) {
            self.state.update(|state| state.error = None);
        }
        // A paused machine's player gives Now Playing back until it resumes.
        if let Ok(tools) = self.tools() {
            match action {
                Action::Pause => tools.set_media(false),
                Action::Resume => {
                    tools.set_media(tools.policy().media);
                    // The agent sends its player again.
                    tools.set_policy(tools.policy());
                }
                _ => {}
            }
        }
        self.commands
            .send(action)
            .map_err(|_| "The session has ended.".to_string())
    }

    pub(crate) fn usb(&self, usb: Usb) -> Result<(), String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.action(Action::Usb(usb, sender))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .map_err(|_| "The USB request did not complete.")?
    }

    pub(crate) fn snapshot(&self, name: String) -> Result<Uuid, String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.action(Action::Snapshot(name, sender))?;
        // The VMM bounds how long the machine's disks may take.
        receiver
            .recv()
            .map_err(|_| "The virtual machine stopped before the snapshot was complete.")?
    }

    pub(crate) fn peripherals(
        &self,
        operation: crate::peripherals::Operation,
    ) -> Result<crate::peripherals::Peripherals, String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.action(Action::Peripheral(operation, sender))?;
        receiver
            .recv_timeout(std::time::Duration::from_secs(15))
            .map_err(|_| "The peripheral request did not complete.")?
    }

    pub(crate) fn sharing(
        &self,
        package: &std::path::Path,
        config: crate::sharing::Config,
    ) -> Result<(), String> {
        let tools = self
            .tools()
            .map_err(|_| "File sharing needs Thufur Tools in this virtual machine.")?;
        crate::sharing::write_config(package, &config)?;
        let items = crate::sharing::folder_items(&config);
        tools.set_policy(thufur_guest::Policy {
            folders: !items.is_empty(),
            ..tools.policy()
        });
        tools.share(items);
        Ok(())
    }

    pub fn preview(&self) -> Option<Arc<crate::display::Preview>> {
        if matches!(self.state().status, Status::Saving | Status::Saved) {
            return self.preview.lock().ok()?.clone();
        }
        let frame = self.display.primary()?;
        Some(Arc::new(crate::display::Preview::copy(&frame)))
    }

    pub(crate) fn handle(&self) -> SessionHandle {
        SessionHandle {
            state: self.state.clone(),
            commands: self.commands.clone(),
            archive: self.archive.clone(),
        }
    }

    /// The machine's window gained or lost focus, which the clipboard needs
    /// to cross. A machine without Thufur Tools has no clipboard to care.
    pub fn focus(&self, focused: bool) {
        if focused {
            self.state.touch();
        }
        if let Ok(tools) = self.tools() {
            tools.focus(focused);
        }
    }

    fn tools(&self) -> Result<Arc<thufur_desktop::Tools>, String> {
        self.tools
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "This virtual machine has no Thufur Tools.".to_string())
    }

    pub fn write_clipboard(&self, text: &str) -> Result<(), String> {
        self.tools()?.write_clipboard(text)
    }

    pub fn query(
        &self,
        query: thufur_guest::protocol::message::Query,
    ) -> Result<thufur_guest::protocol::message::Answer, String> {
        self.tools()?.query(query)
    }

    pub fn control_window(
        &self,
        window: u64,
        control: thufur_guest::protocol::message::WindowControl,
    ) -> Result<(), String> {
        self.tools()?.window_control(window, control);
        Ok(())
    }

    pub fn read_clipboard(&self) -> Result<thufur_guest::Clipboard, String> {
        self.tools()?.read_clipboard()
    }

    /// As the guest's signed-in user, ending the program after `limit`.
    pub fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: std::time::Duration,
    ) -> Result<thufur_guest::Ran, String> {
        self.state.touch();
        self.tools()?.run(program, arguments, directory, limit)
    }

    /// As the guest's signed-in user.
    pub fn put_file(&self, path: &str, bytes: Vec<u8>) -> Result<u64, String> {
        self.state.touch();
        let size = bytes.len() as u64;
        let source = Box::new(std::io::Cursor::new(bytes));
        self.tools()?.put_file(path, source, size, FILE)
    }

    pub fn get_file(&self, path: &str, limit: usize) -> Result<Vec<u8>, String> {
        self.state.touch();
        let sink = thufur_guest::protocol::transfer::Bytes::new(limit);
        self.tools()?.get_file(path, Box::new(sink.clone()), FILE)?;
        Ok(sink.take())
    }

    pub fn drag(&self, event: crate::api::Drag) -> Result<(), String> {
        self.state.touch();
        use crate::api::Drag;
        use thufur_desktop::DragEvent;
        use thufur_guest::protocol::message::Position;
        let tools = self.tools()?;
        let at = |head, x, y| Position { head, x, y };
        tools.drag(match event {
            Drag::Enter { paths, head, x, y } => DragEvent::Enter {
                paths,
                position: at(head, x, y),
            },
            Drag::Move { head, x, y } => DragEvent::Move(at(head, x, y)),
            Drag::Drop => DragEvent::Drop,
            Drag::Leave => DragEvent::Leave,
            Drag::Query { head, x, y } => DragEvent::Query(at(head, x, y)),
        });
        Ok(())
    }

    pub fn seamless(&self, on: bool) -> Result<(), String> {
        let tools = self.tools()?;
        if on && !self.state.get().seamless {
            return Err(
                "This feature isn't supported by the virtual machine's operating system.".into(),
            );
        }
        tools.set_seamless(on);
        if !on {
            self.state.update_desktop(|desktop| desktop.windows = None);
            self.tray.lock().unwrap().clear();
            self.state.update(|state| state.tray += 1);
            if self.desktop_paced.swap(false, Ordering::SeqCst) {
                self.action(Action::DesktopPaced(false))?;
            }
        }
        self.host_pointer(SEAMLESS, on)
    }

    /// Shows the guest's pointer as the console's host pointer from now on,
    /// or draws it in the console's pictures again.
    pub fn console_pointer(&self, on: bool) -> Result<(), String> {
        self.host_pointer(CONSOLE, on)
    }

    /// Records whether a viewer shows the host's own pointer; the pictures
    /// leave the guest's out while any does.
    fn host_pointer(&self, viewer: usize, on: bool) -> Result<(), String> {
        let mut viewers = self.host_pointers.lock().unwrap();
        viewers[viewer] = on;
        self.action(Action::HostPointer(viewers.contains(&true)))
    }

    pub fn media_command(
        &self,
        command: thufur_guest::protocol::message::MediaCommand,
    ) -> Result<(), String> {
        self.state.touch();
        self.tools()?.media_command(command);
        Ok(())
    }

    pub fn applications(&self) -> Vec<crate::api::GuestApplication> {
        self.applications.lock().unwrap().clone()
    }

    pub fn window_icons(&self) -> Vec<crate::api::GuestWindowIcon> {
        self.window_icons.lock().unwrap().clone()
    }

    pub fn tray(&self) -> Vec<crate::api::GuestTrayIcon> {
        self.tray.lock().unwrap().clone()
    }

    /// Clicks an icon of the guest's notification area, whose program shows
    /// what it opens at `at`.
    pub fn tray_click(
        &self,
        icon: u32,
        click: thufur_guest::protocol::message::TrayClick,
        at: thufur_guest::protocol::message::Position,
    ) -> Result<(), String> {
        self.state.touch();
        self.tools()?.tray_click(icon, click, at);
        Ok(())
    }

    /// Closes the menu the last secondary click on an icon of the guest's
    /// notification area opened, if it is still open.
    pub fn tray_dismiss(&self) -> Result<(), String> {
        self.tools()?.tray_dismiss();
        Ok(())
    }

    pub fn launch_application(&self, application: u32) -> Result<(), String> {
        self.state.touch();
        self.tools()?.launch(application);
        Ok(())
    }

    pub fn artwork(&self) -> Option<Vec<u8>> {
        self.artwork.lock().unwrap().clone()
    }

    pub fn window_control(
        &self,
        window: u64,
        control: crate::api::WindowControl,
    ) -> Result<(), String> {
        use crate::api::WindowControl as Api;
        use thufur_guest::protocol::message::{Rect, WindowControl};
        self.state.touch();
        let tools = self.tools()?;
        tools.window_control(
            window,
            match control {
                Api::Activate => WindowControl::Activate,
                Api::Frame {
                    x,
                    y,
                    width,
                    height,
                } => WindowControl::Frame(Rect {
                    x,
                    y,
                    width,
                    height,
                }),
                Api::Minimize => WindowControl::Minimize,
                Api::Close => WindowControl::Close,
            },
        );
        Ok(())
    }

    pub fn ves(&self, control: ves::Control) -> Result<(), String> {
        let state = self.state();
        if state.status != Status::Running {
            return Err(
                "VES controls require a running virtual machine with its VES service active."
                    .into(),
            );
        }
        if !state
            .ports
            .iter()
            .any(|port| port.protocol == Protocol::Tcp && port.guest_port == 11811)
        {
            return Err(
                "Enable networking and a TCP mapping to virtual machine port 11811 for VES controls.".into(),
            );
        }
        if !state.ves_ready {
            return Err("The virtual machine's VES service is not ready.".into());
        }
        if let ves::Control::Button { button } = &control
            && button.navigation()
            && self.blackberry_device != Some(BlackBerryDevice::Classic720x720)
        {
            return Err("These navigation keys require the Classic device type.".into());
        }
        self.action(Action::Ves(control))
    }

    pub fn join(&self) {
        let worker = self.worker.lock().unwrap().take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    pub(crate) fn request_shutdown(&self) {
        self.commands.close();
    }
}
impl Drop for Session {
    /// Closing the commands presses the power button of a running machine
    /// and waits for it to power off.
    fn drop(&mut self) {
        self.commands.close();
        self.join();
    }
}

#[derive(Clone)]
pub(crate) struct SessionHandle {
    state: Arc<SessionState>,
    commands: Arc<Commands>,
    archive: Archive,
}

impl SessionHandle {
    pub(crate) fn display_info(&self, info: crate::display::Info) -> Result<(), String> {
        if !info.valid() {
            return Err("Invalid host display information.".into());
        }
        let state = self.state.get();
        // Every board takes the window's size: SVGA 3 through its own
        // monitor, SVGA II through VMware Tools.
        if matches!(state.status, Status::Running | Status::Paused) {
            self.state.touch();
            self.commands.send(Action::DisplayInfo(info))?;
        }
        Ok(())
    }

    pub(crate) fn input(&self, event: Event, request: &serde_json::Value) -> Result<(), String> {
        let state = self.state.get();
        if !matches!(state.status, Status::Running | Status::Paused) {
            return Ok(());
        }
        self.state.touch();
        let result = match &event {
            Event::Key { usage, .. } if !input::KEYBOARD_USAGES.contains(usage) => {
                return Err("This key is unsupported.".into());
            }
            Event::Pointer { buttons, .. } if buttons & !7 != 0 => {
                Err("Unsupported pointer button mask.".into())
            }
            _ => self.commands.send(Action::Input(event)),
        };
        if let Err(error) = &result {
            let _ = self
                .archive
                .failure(request, serde_json::to_value(state).ok(), error);
        }
        result
    }

    pub(crate) fn wait_saved(&self, deadline: Instant) -> Result<(), String> {
        let mut state = self.state.value.lock().unwrap();
        loop {
            if let Some(error) = &state.error {
                return Err(error.clone());
            }
            if state.status == Status::Saved {
                return Ok(());
            }
            if state.status == Status::Stopped {
                return Err("The virtual machine stopped before saving its state.".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Saving the virtual machine's state timed out.".into());
            }
            state = self.state.changed.wait_timeout(state, remaining).unwrap().0;
        }
    }
}

/// Whether a seamless window list leaves no picture of the desktop to show:
/// every window the app shows has its own window head, as a crop would show
/// the desktop, and so would a window in full screen, whose head is the
/// desktop's. A list the guest cannot give shows the console.
fn paces_desktop(windows: Option<&[thufur_guest::protocol::message::Window]>) -> bool {
    use thufur_guest::protocol::message::WindowKind;
    windows.is_some_and(|windows| {
        windows.iter().all(|window| {
            window.minimized
                || window.surface.is_some_and(|head| head != window.head)
                || window.kind == WindowKind::Overlay
        })
    })
}

#[cfg(test)]
mod tests {
    use super::paces_desktop;
    use thufur_guest::protocol::message::{Rect, Window, WindowKind};

    fn window(kind: WindowKind, surface: Option<u32>, minimized: bool) -> Window {
        Window {
            id: 1,
            head: 0,
            frame: Rect::default(),
            radius: 0,
            kind,
            owner: None,
            title: String::new(),
            maximized: false,
            minimized,
            resizable: true,
            topmost: false,
            focused: false,
            surface,
        }
    }

    #[test]
    fn the_desktop_waits_only_while_no_window_is_a_crop() {
        let captured = window(WindowKind::Normal, Some(8), false);
        assert!(paces_desktop(Some(std::slice::from_ref(&captured))));
        // A pet's layer and a minimized window show no crop.
        let layer = window(WindowKind::Overlay, None, false);
        let minimized = window(WindowKind::Normal, None, true);
        assert!(paces_desktop(Some(&[captured.clone(), layer, minimized])));
        let menu = window(WindowKind::Menu, None, false);
        assert!(!paces_desktop(Some(&[captured.clone(), menu])));
        // A game in exclusive full screen shows as the desktop's head.
        let full_screen = window(WindowKind::Normal, Some(0), false);
        assert!(!paces_desktop(Some(&[captured, full_screen])));
        // The console shows the guest when it cannot list its windows.
        assert!(!paces_desktop(None));
    }
}
