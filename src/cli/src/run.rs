//! Running a machine in this process: a bundle from the command line, in a
//! window or headless, or the app's machine as its worker.
use crate::{
    bundle::{self, ResourceArgs},
    discard,
    monitor::{self, Monitor},
    serial,
    tools::{self, Tools},
    window,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Once, OnceLock, PoisonError,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
};
use thufur_guest::{Policy, protocol::message::FirmwareSetting};
use thufur_platform::SocketFile;
use thufur_vmm::{
    control,
    exec::arm::Host,
    host::{
        display::{PointerImage, Sender, Shown},
        serial::Port,
    },
};
use thufur_vmm_protocol::{self as protocol, Envelope, Event, Exit, Start};

fn frontend() -> control::Frontend {
    control::Frontend {
        adapters: Some(Arc::new(thufur_svga_adapter::Adapters)),
        ..Default::default()
    }
}

/// The running machine's requests, which the next signal quits.
static QUIT: Mutex<Option<mpsc::Sender<Envelope>>> = Mutex::new(None);

/// Quits the machine of this run when the terminal interrupts this process
/// or something asks it to end, so that it stops as from the monitor's
/// `quit` and its disks close in order; a second signal ends the process at
/// once. The first call, which blocks the signals, comes before any thread
/// starts, since threads inherit the blocked signals; a later run of the
/// same process only takes the signals over.
fn quit_on_signals(requests: mpsc::Sender<Envelope>) {
    *QUIT.lock().unwrap_or_else(PoisonError::into_inner) = Some(requests);
    static WATCH: Once = Once::new();
    WATCH.call_once(watch);
}

pub(crate) fn quit() -> bool {
    let requests = QUIT.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(requests) = requests else {
        serial::restore();
        return false;
    };
    let _ = requests.send(Envelope {
        id: SIGNAL,
        request: protocol::Request::Quit,
    });
    true
}

#[cfg(windows)]
use crate::windows::watch;

#[cfg(unix)]
fn watch() {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: sigemptyset initializes the set the other calls then read,
    // and the mask's previous value is not asked for.
    let set = unsafe {
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigaddset(set.as_mut_ptr(), libc::SIGINT);
        libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut());
        set.assume_init()
    };
    thread::spawn(move || {
        loop {
            let mut signal = 0;
            // SAFETY: both pointers are to live values.
            unsafe { libc::sigwait(&set, &mut signal) };
            if !quit() {
                std::process::exit(128 + signal);
            }
        }
    });
}

/// The identity of the request a signal makes, which answers to no one.
const SIGNAL: u64 = u64::MAX;

/// Where a run sends the firmware's log: to the serial port's connection,
/// or nowhere without one, since the firmware mirrors its whole console
/// there, terminal codes and all. The app's worker has none: the guest's
/// output is not the machine's log.
fn firmware_log(port: Option<&Arc<Port>>) -> control::Log {
    match port {
        Some(port) => {
            let port = Arc::clone(port);
            Arc::new(move || port.writer())
        }
        None => Arc::new(|| Box::new(io::sink())),
    }
}

fn result(exit: Exit) -> Result<(), String> {
    match exit {
        Exit::PowerOff | Exit::Quit => Ok(()),
        Exit::Failed(error) => Err(error),
    }
}

/// Tells the terminal what needs the user: notices, the machine's reports
/// and failed requests. The machine's states go to the monitor only.
fn report(event: &Event) {
    match event {
        Event::Notice(text) => eprintln!("thufur: {text}"),
        Event::Report(report) => eprintln!("{report}"),
        Event::Done {
            result: Err(error), ..
        } => eprintln!("thufur: {error}"),
        _ => {}
    }
}

#[derive(Clone, clap::Args)]
pub struct Options {
    /// Continues the bundle's saved state.
    #[arg(long)]
    pub restore: bool,
    /// Leaves the bundle as it was: the machine writes to clones of its
    /// disks, UEFI variables and TPM state, dropped when the run ends,
    /// and refuses to save.
    #[arg(long)]
    pub discard: bool,
    /// Takes requests line by line from `stdio` or `unix:PATH`.
    #[arg(long, value_parser = monitor::Monitor::parse)]
    pub monitor: Option<monitor::Monitor>,
    /// Runs without a window. The guest still has its display at
    /// 1920×1080 until the monitor's `viewport` changes or disconnects it.
    #[arg(long)]
    pub headless: bool,
    /// Prints the device trace points a comma-separated list names to
    /// standard error. A trailing `*` matches a prefix.
    #[arg(long)]
    pub trace: Option<String>,
    /// Lets a debugger connect to an x86 guest at `tcp:ADDRESS`. Connecting stops the guest.
    #[cfg_attr(unix, doc = " A local debugger can also use `unix:PATH`.")]
    #[arg(long)]
    pub gdb: Option<String>,
    /// Connects the machine's serial port, `stdio` to this terminal or
    /// `unix:PATH` to a socket's client, with the firmware's log. A
    /// machine without a port sends only that log, which takes no
    /// input. Without this option, both go nowhere.
    #[arg(long)]
    pub serial: Option<String>,
    /// Records the network adapter's frames, both ways, in a pcap file
    /// at PATH for Wireshark or tcpdump.
    #[arg(long, value_name = "PATH")]
    pub pcap: Option<PathBuf>,
}

/// Runs the bundle at `path` until the guest powers off or the machine is
/// quit, in a window unless `headless`. A headless run whose guest shut down
/// to have a firmware setting changed changes it in the bundle and starts
/// the machine again.
pub fn run(path: &Path, mut options: Options, resources: &ResourceArgs) -> Result<(), String> {
    // The app's workers inherit the limit its manager raised; a run here
    // starts from the shell's, too few for the user network's sockets.
    thufur_config::host::prepare_file_limits()?;
    if thufur_config::snapshot::pending(path)? {
        let _lock = thufur_config::bundle::lock(path)?;
        crate::snapshot::recover(path)?;
    }
    while let Some(setting) = run_once(path, options.clone(), resources)? {
        let _lock = thufur_config::bundle::lock(path)?;
        match setting {
            FirmwareSetting::SecureBoot(on) => thufur_config::bundle::set_secure_boot(path, on)?,
            FirmwareSetting::ThufurDisplay { secure_boot } => {
                thufur_config::bundle::set_thufur_display(path, secure_boot)?;
            }
        }
        options.restore = false;
    }
    Ok(())
}

/// Runs the bundle once, returning the firmware setting its guest asked to
/// start again with, if it shut down for one.
fn run_once(
    path: &Path,
    options: Options,
    resources: &ResourceArgs,
) -> Result<Option<FirmwareSetting>, String> {
    let Options {
        restore,
        discard,
        monitor,
        headless,
        trace,
        gdb,
        serial,
        pcap,
    } = options;
    if let Some(patterns) = &trace {
        thufur_svga_adapter::trace(patterns).map_err(|error| error.to_string())?;
    }
    let mode = if discard {
        bundle::Mode::Discard
    } else {
        bundle::Mode::Run
    };
    let mut opened = bundle::open(path, &resources.resolve()?, restore, mode)?;
    let guest_tools = opened.guest_tools;
    // The session serves the backdoor port's guest RPC too.
    let vmport = opened.start.machine.vmport.is_some();
    if let Some(path) = pcap {
        let network = opened
            .start
            .machine
            .devices
            .iter_mut()
            .find_map(|device| match device {
                protocol::Device::Network(_, network) => Some(network),
                _ => None,
            });
        let Some(network) = network else {
            return Err(
                "the machine has no network adapter; set network.enabled in its config.toml".into(),
            );
        };
        network.capture = Some(path);
    }
    if gdb.is_some() {
        let protocol::Platform::Pc { gdb: slot, .. } = &mut opened.start.machine.platform else {
            return Err("only x86 machines take a debugger".into());
        };
        *slot = gdb;
    }
    let host = Host::probe();
    // The machine runs until its requests end; this sender keeps them open.
    let (sender, requests) = mpsc::channel();
    quit_on_signals(sender.clone());
    let serial = serial.map(|at| serial::open(&at, &monitor)).transpose()?;
    let port = serial.as_ref().map(|serial| Arc::clone(&serial.port));
    let input = Arc::new(window::Input::new(sender.clone()));
    let cable = Arc::clone(&input);
    opened.on_link(move |plugged| cable.send(protocol::Request::NetworkCable(plugged)));
    let display = opened.start.machine.devices.iter().any(|device| {
        matches!(
            device,
            protocol::Device::Display(_) | protocol::Device::NativeDisplay(_)
        )
    });
    if display {
        input.viewport(protocol::VIEWPORT.0, protocol::VIEWPORT.1);
    }
    let session = Arc::new(OnceLock::new());
    let (events, said): (control::Events, tools::Report) = match &monitor {
        Some(monitor) => {
            let (answer, said) = monitor::serve(monitor, sender.clone(), Arc::clone(&session))?;
            let events = Arc::new(move |event| match event {
                Event::Done { id, .. } if window::owns(id) => report(&event),
                Event::Report(_) => report(&event),
                event => answer(event),
            });
            (events, said)
        }
        None => (Arc::new(|event| report(&event)), Arc::new(|_| {})),
    };
    let _socket = monitor.as_ref().and_then(Monitor::socket);
    // A removable disk the guest ejected leaves the bundle, as in the app,
    // unless the run leaves the bundle as it was.
    let events: control::Events = if discard {
        events
    } else {
        let bundle = path.to_path_buf();
        Arc::new(move |event| {
            if matches!(event, Event::RemovableEjected)
                && let Err(error) = thufur_config::bundle::forget_removable(&bundle)
            {
                eprintln!("thufur: {error}");
            }
            events(event)
        })
    };
    // This run's Thufur Tools session: on the host's pasteboard and the
    // shared items for the window, and on the monitor without one.
    let items: Vec<thufur_guest::folders::Item> = match opened.sharing.enabled {
        true => opened
            .sharing
            .entries
            .iter()
            .filter_map(|entry| thufur_guest::folders::Item::new(&entry.path, entry.writable))
            .collect(),
        false => Vec::new(),
    };
    let policy = Policy {
        clipboard_to_guest: opened.clipboard.crosses_to_guest(),
        clipboard_to_host: opened.clipboard.crosses_to_host(),
        drag: true,
        folders: !items.is_empty(),
        media: false,
        windows: false,
        commands: opened.commands,
        resolution: opened.auto_resize,
        firmware: false,
    };
    let own = if (guest_tools || vmport) && headless {
        // A headless run's monitor can ask for the guest's windows, and
        // hears of its player.
        // It also restarts the machine with a firmware setting changed,
        // which a discarded run could not keep.
        let policy = Policy {
            windows: true,
            media: true,
            firmware: !discard,
            ..policy
        };
        let (tools, socket) = Tools::start(said, policy)?;
        tools.share(items);
        let _ = session.set(Arc::new(tools));
        Some(socket)
    } else if guest_tools || vmport {
        let (tools, socket) = tools::pasteboard(said, policy)?;
        tools.share(items);
        let window = Arc::clone(&tools);
        let _ = input
            .focused
            .set(Box::new(move |focused| window.focus(focused)));
        let _ = session.set(tools);
        Some(socket)
    } else {
        None
    };
    if let Some(socket) = own.as_ref().filter(|_| guest_tools) {
        opened.start.machine.tools = Some(socket.clone());
    }
    let _cleanup = own.as_deref().map(SocketFile::bound);
    let mut _vmport_cleanup = None;
    if let (Some(port), Some(tools)) = (&mut opened.start.machine.vmport, session.get()) {
        let socket = tools::socket("vmport")?;
        tools.serve_vmport(&socket)?;
        port.session = Some(socket.clone());
        _vmport_cleanup = Some(SocketFile::bound(&socket));
    }
    let mut _files_cleanup = None;
    let folder = (opened.start.machine.devices.iter_mut()).find_map(|device| match device {
        protocol::Device::SharedFolder(folder) => Some(folder),
        _ => None,
    });
    if let (Some(folder), Some(tools)) = (folder, session.get()) {
        let socket = tools::socket("files")?;
        tools.serve_files(&socket)?;
        folder.session = Some(socket.clone());
        _files_cleanup = Some(SocketFile::bound(&socket));
    }
    let start = opened.start;
    let refusing = Arc::clone(&events);
    let redirect = opened.clones.as_ref().map(discard::Clones::floppies);
    let requests = requests
        .into_iter()
        .filter(move |envelope| !discard || discard::takes(envelope, &*refusing))
        .map(move |envelope| match &redirect {
            Some(floppies) => floppies.redirect(envelope),
            None => envelope,
        });
    let log = firmware_log(port.as_ref());
    let mut front = control::Frontend {
        serial: port,
        translate: !opened.accelerated,
        ..frontend()
    };
    if headless {
        let exit = control::serve(start, host, requests, events, log, front);
        let restart = matches!(exit, Exit::PowerOff)
            .then(|| session.get().and_then(|tools| tools.firmware_restart()))
            .flatten();
        return result(exit).map(|()| restart);
    }
    // The window shows the primary head, and that head's pointer as the
    // host's.
    input.takes_pointer();
    let primary = Arc::new(AtomicU32::new(0));
    let frames = Arc::<window::Frames>::default();
    let showing = Arc::clone(&primary);
    let show = Arc::new(move |index, shown: Option<Shown>| match shown {
        Some(shown) if shown.primary => {
            showing.store(index, Ordering::Relaxed);
            frames.show(Some(shown));
        }
        None if index == showing.load(Ordering::Relaxed) => frames.show(None),
        _ => {}
    });
    let pointer = Arc::new(move |index, image: Option<&PointerImage>| {
        if index == primary.load(Ordering::Relaxed) {
            window::pointer(image);
        }
    });
    front.leases = Some(Arc::new(Sender::local(show, pointer)));
    let window = window::open()?;
    let machine = thread::spawn(move || {
        let exit = control::serve(start, host, requests, events, log, front);
        window::stop();
        exit
    });
    let title = path
        .file_stem()
        .map_or("Thufur".into(), |name| name.to_string_lossy());
    let status = window::run(
        window,
        &title,
        protocol::VIEWPORT.0,
        protocol::VIEWPORT.1,
        input,
    );
    if status.is_err() {
        quit();
    }
    drop(sender);
    let exit = machine.join().map_err(|_| "the machine panicked")?;
    status?;
    result(exit).map(|()| None)
}

/// Runs the flat image at `image` on the minimal x86 board until it powers
/// off or the machine is quit; its console is standard output.
pub fn flat(
    image: PathBuf,
    cpus: u32,
    memory_mib: u32,
    restore: Option<PathBuf>,
    monitor: Option<Monitor>,
    gdb: Option<String>,
) -> Result<(), String> {
    let start = Start {
        machine: protocol::Machine {
            guest: protocol::Guest::Other,
            platform: protocol::Platform::Flat { gdb },
            cpus,
            memory_mib,
            firmware: protocol::Firmware {
                code: image,
                variables: None,
            },
            disks: Vec::new(),
            removable: None,
            optical: None,
            floppy: None,
            boot: Vec::new(),
            zone: 0,
            processor: protocol::Processor::default(),
            tpm: None,
            battery: None,
            devices: Vec::new(),
            tools: None,
            vmport: None,
            boot_device: None,
            kernel: None,
            serial: false,
        },
        restore,
    };
    // The machine runs until its requests end; this sender keeps them open.
    let (sender, requests) = mpsc::channel();
    quit_on_signals(sender.clone());
    let events: control::Events = match &monitor {
        Some(monitor) => monitor::serve(monitor, sender.clone(), Arc::default())?.0,
        None => Arc::new(|event| report(&event)),
    };
    let _socket = monitor.as_ref().and_then(Monitor::socket);
    let console: control::Log = Arc::new(|| Box::new(io::stdout()));
    result(control::serve(
        start,
        Host::probe(),
        requests.into_iter(),
        events,
        console,
        frontend(),
    ))
}

pub fn worker(translate: bool) -> Result<(), String> {
    use std::io::Write;
    thufur_vmm::report::report_panics();
    let reader = io::stdin();
    match protocol::receive::<u32>(&reader) {
        Ok(Some(protocol::VERSION)) => {}
        Ok(Some(version)) => {
            return Err(format!(
                "the app speaks control version {version}, this worker {}",
                protocol::VERSION
            ));
        }
        Ok(None) => return Ok(()),
        Err(error) => return Err(format!("reading the control version: {error}")),
    }
    let start = match protocol::receive::<Start>(&reader) {
        Ok(Some(start)) => start,
        Ok(None) => return Ok(()),
        Err(error) => return Err(format!("reading the machine: {error}")),
    };
    let requests = std::iter::from_fn(move || {
        protocol::receive::<Envelope>(&reader)
            .inspect_err(|error| {
                let message = format!("Reading a request failed: {error}");
                thufur_vmm::report::error(protocol::Source::Vmm, message);
            })
            .ok()
            .flatten()
    });
    // The app may have gone; the machine then stops when its requests end.
    let events = Arc::new(move |event: Event| {
        let mut writer = io::stdout().lock();
        let _ = protocol::send(&mut writer, &event).and_then(|()| writer.flush());
    });
    result(control::serve(
        start,
        Host::probe(),
        requests,
        events,
        firmware_log(None),
        control::Frontend {
            translate,
            ..frontend()
        },
    ))
}
