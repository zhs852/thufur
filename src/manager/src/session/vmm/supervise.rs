//! Supervising a running VMM: the machine's events, the session's actions
//! and, once the VMM ends, the session's state.
use super::*;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The keys and buttons the guest holds, so that they can be released.
#[derive(Default)]
struct Held {
    keys: BTreeSet<u8>,
    buttons: u8,
    position: (u16, u16),
    /// Relative motion for the next pointer request, instead of the position.
    motion: Option<(i32, i32)>,
}

impl Held {
    fn requests(&mut self, event: Event) -> Result<Vec<Request>, String> {
        let mut requests = Vec::new();
        match event {
            Event::Key { usage, down } => {
                let changed = if down {
                    self.keys.insert(usage)
                } else {
                    self.keys.remove(&usage)
                };
                if changed {
                    requests.push(Request::Key { usage, down });
                }
            }
            Event::Pointer {
                buttons,
                relative: true,
                dx,
                dy,
                ..
            } => {
                self.motion = Some((dx, dy));
                self.pointer(buttons, &mut requests);
            }
            Event::Pointer { x, y, buttons, .. } => {
                if x > 32767 || y > 32767 {
                    return Err(
                        "Absolute pointer coordinates exceed the normalized desktop range.".into(),
                    );
                }
                self.position = (x, y);
                self.pointer(buttons, &mut requests);
            }
            Event::Wheel {
                vertical,
                horizontal,
            } => requests.push(Request::Wheel {
                vertical,
                horizontal,
            }),
            Event::Release => {
                for usage in std::mem::take(&mut self.keys) {
                    requests.push(Request::Key { usage, down: false });
                }
                if self.buttons != 0 {
                    self.pointer(0, &mut requests);
                }
            }
        }
        Ok(requests)
    }

    /// The manager's buttons are left, middle and right from bit 0; the
    /// tablet's are left, right and middle.
    fn pointer(&mut self, buttons: u8, requests: &mut Vec<Request>) {
        self.buttons = buttons;
        let (x, y) = self.position;
        let buttons = buttons & 1 | (buttons & 4) >> 1 | (buttons & 2) << 1;
        requests.push(match self.motion.take() {
            Some((dx, dy)) => Request::Motion { dx, dy, buttons },
            None => Request::Pointer { x, y, buttons },
        });
    }
}

pub(in crate::session) struct Session {
    pub child: Child,
    pub control: Control,
    pub hardware: profile::Hardware,
    pub removable: peripherals::Removable,
    pub disks: Vec<PathBuf>,
    pub path: PathBuf,
    pub restore: bool,
    pub preview: Arc<Mutex<Option<Arc<crate::display::Preview>>>>,
    /// The session of Thufur Tools and VMware's guest RPC, which takes power
    /// operations before the power button when VMware Tools listens, and
    /// the window's size where the native display driver does not run.
    pub tools: Option<Arc<thufur_desktop::Tools>>,
    pub auto_resize: bool,
    /// When the machine pauses itself after a stretch without host input.
    pub power: crate::config::PowerConfig,
    /// The firmware setting the guest asked to start again with, and what
    /// starts it once the guest has shut down.
    pub firmware: Arc<Mutex<Option<FirmwareSetting>>>,
    pub relaunch: crate::session::Relaunch,
}

pub(in crate::session) fn supervise(
    session: Session,
    logging: (Archive, Tail),
    state: Arc<SessionState>,
    display_worker: (Arc<Display>, JoinHandle<()>),
    receiver: Arc<Commands>,
) {
    let (log, stderr) = logging;
    let (display, display_worker) = display_worker;
    let Session {
        child,
        control,
        hardware,
        removable,
        disks,
        path: state_path,
        restore,
        preview,
        tools,
        auto_resize,
        power,
        firmware,
        relaunch,
    } = session;
    let mut child = Process(child);
    let mut result = Running::start(
        control,
        Machine {
            hardware,
            removable,
            disks,
            restore,
            preview,
            tools,
            auto_resize,
            power,
        },
        Context {
            child: &mut child.0,
            log: &log,
            state: &state,
            display: &display,
            receiver: &receiver,
            state_path: &state_path,
            firmware: &firmware,
        },
    )
    .and_then(|mut running| running.run());
    // A stop the user forced while a request waited ends the VMM as it is.
    let forced = matches!(&result, Err(error) if error == FORCED);
    if forced {
        state.update(|state| state.status = Status::Stopping);
        result = Ok(());
    }
    if result.is_err() || forced {
        let _ = child.0.kill();
    }
    if let Err(error) = wait_exit(&mut child.0, Duration::from_secs(5))
        && result.is_ok()
    {
        result = Err(error);
    }
    drop(child);
    display.close();
    receiver.close();
    let _ = display_worker.join();
    // The VMM has ended, and with it its standard error.
    let stderr = stderr.finish();
    if let Err(error) = &result {
        let _ = log.record(Severity::Error, error, stderr);
    }
    state.update(|state| {
        state.pid = None;
        state.save_ready = false;
        state.ves_ready = false;
        state.native_display_active = false;
        state.asleep = false;
        state.absolute_pointer = true;
        state.ports.clear();
        state.usb.clear();
        // What the guest's tools said held only while it ran.
        state.tools = None;
        state.tools_outdated = false;
        state.vmware_tools = None;
        state.seamless = false;
        state.pointer_held = None;
        state.guest_drag = None;
        state.media = None;
        state.status = if state_path.is_file() {
            Status::Saved
        } else {
            Status::Stopped
        };
        state.error = result.as_ref().err().cloned();
    });
    // A guest that shut down to have a firmware setting changed starts
    // again with it.
    let setting = *firmware.lock().unwrap();
    if result.is_ok()
        && !forced
        && !state_path.is_file()
        && let Some(setting) = setting
    {
        relaunch(setting);
    }
}

struct Machine {
    hardware: profile::Hardware,
    removable: peripherals::Removable,
    disks: Vec<PathBuf>,
    restore: bool,
    preview: Arc<Mutex<Option<Arc<crate::display::Preview>>>>,
    tools: Option<Arc<thufur_desktop::Tools>>,
    auto_resize: bool,
    power: crate::config::PowerConfig,
}

/// What the run borrows from the session that outlives it.
struct Context<'a> {
    child: &'a mut Child,
    log: &'a Archive,
    state: &'a SessionState,
    display: &'a Display,
    receiver: &'a Arc<Commands>,
    state_path: &'a Path,
    firmware: &'a Mutex<Option<FirmwareSetting>>,
}

struct Running<'a> {
    connection: Connection,
    machine: Machine,
    context: Context<'a>,
    /// The package, whose `State` holds the saved state.
    package: PathBuf,
    held: Held,
    /// Each head's size as the window asks for it, which VMware Tools lay
    /// out left to right.
    heads: BTreeMap<u32, (u32, u32)>,
    /// The status a save returns to if it does not complete.
    before_save: Status,
    commit_deadline: Option<Instant>,
    battery_check: Instant,
    battery: Option<crate::battery::Connection>,
    exit: Option<Exit>,
    next_ves_probe: Instant,
    ves: ves::Connection,
    /// When the machine pauses itself after a stretch without host input.
    power: crate::config::PowerConfig,
    /// How long it may go without host input now, which follows the agents
    /// the machine leaves to the default.
    pause_limit: Option<Duration>,
}

impl<'a> Running<'a> {
    fn start(control: Control, machine: Machine, context: Context<'a>) -> Result<Self, String> {
        let mut connection =
            Connection::new(control, context.log.clone(), Arc::clone(context.receiver));
        // A fresh machine's head is connected before any console shows it;
        // a console that opens gives its own size after this. A restored
        // machine keeps the viewport it was saved with.
        if !machine.restore && machine.hardware.graphics.is_some() {
            let (width, height) = protocol::VIEWPORT;
            connection.send(Request::Viewport {
                head: 0,
                width,
                height,
                refresh_mhz: 60_000,
            })?;
        }
        let battery = machine
            .hardware
            .battery
            .is_some()
            .then(crate::battery::Connection::open)
            .transpose()?;
        let package = context
            .state_path
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .to_path_buf();
        let power = machine.power;
        let pause_limit = pause_limit(power, context.state.agents_enabled());
        Ok(Self {
            connection,
            machine,
            context,
            package,
            held: Held::default(),
            heads: BTreeMap::new(),
            before_save: Status::Running,
            commit_deadline: None,
            battery_check: Instant::now(),
            battery,
            exit: None,
            next_ves_probe: Instant::now(),
            ves: ves::Connection::default(),
            power,
            pause_limit,
        })
    }

    fn run(&mut self) -> Result<(), String> {
        loop {
            for event in self.connection.poll() {
                self.event(event);
            }
            if let Some(status) = self.context.child.try_wait().map_err(|e| e.to_string())? {
                return match self.exit.take() {
                    Some(Exit::Failed(error)) => Err(error),
                    _ if status.success() => Ok(()),
                    _ => Err(format!("The VMM exited with {status}. See its log.")),
                };
            }
            let next = self.checks()?;
            // Commands and the VMM's events wake the loop; otherwise it waits
            // for the next of its once-a-second checks.
            match self
                .context
                .receiver
                .recv_timeout(next.saturating_duration_since(Instant::now()))
            {
                Ok(action) => {
                    if self.action(action)? {
                        return Ok(());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return self.disconnected(),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn state(&self) -> &SessionState {
        self.context.state
    }

    fn log_error(&self, error: &str) {
        let _ = self.context.log.record(Severity::Error, error, None);
    }

    fn usable(&self) -> bool {
        matches!(self.state().get().status, Status::Running | Status::Paused)
    }

    /// The guest's tools, Thufur's or else VMware's, shut it down as the user
    /// asked, where the power button might only put it to sleep.
    fn guest_shutdown(&self) -> bool {
        self.machine
            .tools
            .as_ref()
            .is_some_and(|tools| tools.guest_power(false))
    }

    fn event(&mut self, event: protocol::Event) {
        let state = self.context.state;
        match event {
            protocol::Event::Running => {
                let state_path = self.context.state_path;
                if self.machine.restore && state_path.is_file() {
                    // The VMM read the state before it ran.
                    let _ = fs::remove_file(state_path);
                    let _ = fs::remove_file(state_path.with_file_name("hardware.json"));
                    let _ = fs::remove_file(state_path.with_file_name("preview.png"));
                }
                if state.get().status != Status::Saving {
                    state.update(|state| state.status = Status::Running);
                }
            }
            protocol::Event::Paused => {
                if state.get().status != Status::Saving {
                    state.update(|state| state.status = Status::Paused);
                }
            }
            protocol::Event::Reset => {
                // A guest that restarts rather than powering off no longer
                // waits for its firmware setting.
                *self.context.firmware.lock().unwrap() = None;
                self.held = Held::default();
                self.ves.disconnect();
                state.update(|state| {
                    state.ves_ready = false;
                    state.resets = state.resets.wrapping_add(1);
                });
            }
            protocol::Event::NativeDisplay(active) => {
                state.update(|state| state.native_display_active = active);
                // Thufur's display driver takes the window's size, so VMware
                // Tools registering later get none.
                if active && let Some(tools) = &self.machine.tools {
                    tools.guest_topology(&[]);
                }
                if active
                    && self.machine.hardware.identity == protocol::Identity::Vmware
                    && let Err(error) = follow_driver(&self.package)
                {
                    self.log_error(&error);
                }
            }
            protocol::Event::Asleep(asleep) => state.update(|state| state.asleep = asleep),
            protocol::Event::AbsolutePointer(reading) => {
                state.update(|state| state.absolute_pointer = reading);
            }
            protocol::Event::OpticalEjected => self.machine.removable.optical = None,
            protocol::Event::UsbRemoved(device) => {
                state.update(|state| state.usb.retain(|usb| usb.id != device));
            }
            protocol::Event::RemovableEjected => self.removable_ejected(),
            protocol::Event::Notice(text) => {
                let _ = self.context.log.report(protocol::Report {
                    source: protocol::Source::Vmm,
                    severity: Severity::Warning,
                    message: text.clone(),
                    detail: None,
                    count: 1,
                });
                state.update(|state| state.error = Some(text));
            }
            protocol::Event::Report(report) => {
                // Failed GPU work leaves the guest's picture wrong; anything
                // else, such as a rejected draw, is logged.
                if report.breaks_display() && state.get().display_error.is_none() {
                    let message = report.message.clone();
                    state.update(|state| state.display_error = Some(message));
                }
                let _ = self.context.log.report(report);
            }
            protocol::Event::Exited(reason) => self.exit = Some(reason),
            protocol::Event::Done { .. } => {}
        }
    }

    fn removable_ejected(&mut self) {
        self.machine.removable.disk_ejected = true;
        if let Err(error) = thufur_config::bundle::forget_removable(&self.package) {
            self.log_error(&error);
        }
        // As Install Thufur Tools does; the installed agent ejects the image
        // again.
        if let Some(image) = self.machine.removable.tools_after_setup.take() {
            let operation = peripherals::Operation::Media {
                device: peripherals::OPTICAL.into(),
                image: Some(image),
            };
            if let Err(error) = change(&mut self.connection, operation, &mut self.machine.removable)
            {
                self.log_error(&error);
            }
        }
    }

    /// The once-a-second checks and a save the app takes too long to commit;
    /// when the next is due.
    fn checks(&mut self) -> Result<Instant, String> {
        let state = self.context.state;
        if self
            .commit_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.commit_deadline = None;
            let error = "The saved state was not committed in time.";
            cancel(
                &mut self.connection,
                self.context.state_path,
                self.before_save,
            )?;
            self.log_error(error);
            state.update(|state| {
                state.save_ready = false;
                state.error = Some(error.into());
            });
        }
        let limit = pause_limit(self.power, state.agents_enabled());
        if limit != self.pause_limit {
            // The agents a machine leaves its pause to may come and go while
            // it runs; the stretch it now has counts from this moment.
            self.pause_limit = limit;
            state.touch();
        }
        if let Some(limit) = limit
            && state.get().status == Status::Running
            && state.idle() >= limit
        {
            // A machine nobody has touched for long enough pauses itself,
            // keeping its memory and open programs as they are.
            let released = release(&mut self.connection, &mut self.held);
            let paused = released.and_then(|()| self.connection.request(Request::Pause));
            match paused {
                Ok(()) => {
                    self.ves.suspend();
                    state.update(|state| state.ves_ready = false);
                }
                Err(error) => {
                    let message = format!("Could not pause the idle virtual machine: {error}");
                    let _ = self.context.log.record(Severity::Warning, &message, None);
                }
            }
            // A failed attempt waits another full stretch before trying again.
            state.touch();
        }
        if self.battery_check.elapsed() >= Duration::from_secs(1) {
            self.battery_check = Instant::now();
            let connection = &mut self.connection;
            if !matches!(state.get().status, Status::Saving | Status::Stopping)
                && let Some(battery) = &mut self.battery
                && let Err(error) = battery.update(false, |status| {
                    connection
                        .send(Request::Battery(status.protocol()))
                        .map(drop)
                })
                && state.get().error.as_ref() != Some(&error)
            {
                self.log_error(&error);
                state.update(|state| state.error = Some(error));
            }
        }
        if Instant::now() >= self.next_ves_probe {
            self.next_ves_probe = Instant::now() + Duration::from_secs(1);
            probe_ves(&mut self.ves, state);
        }
        Ok([
            self.next_ves_probe,
            self.battery_check + Duration::from_secs(1),
        ]
        .into_iter()
        .chain(self.commit_deadline)
        .min()
        .unwrap_or_else(Instant::now))
    }

    /// Carries out a session's action; whether the VMM has ended.
    fn action(&mut self, action: Action) -> Result<bool, String> {
        const UNAVAILABLE: &str =
            "This action is unavailable in the virtual machine's current state.";
        let state = self.context.state;
        match action {
            Action::Peripheral(operation, reply) => {
                let query = matches!(operation, peripherals::Operation::Query);
                let result = if self.usable() && (query || !state.get().ves_ready) {
                    change(&mut self.connection, operation, &mut self.machine.removable)
                        .map(|()| peripherals::listed(&self.machine.disks, &self.machine.removable))
                } else {
                    Err(UNAVAILABLE.into())
                };
                let _ = reply.send(result);
            }
            Action::Snapshot(name, reply) => {
                let result = if self.usable() {
                    self.snapshot(&name)
                } else {
                    Err(UNAVAILABLE.into())
                };
                let forced = matches!(&result, Err(error) if error == FORCED);
                let _ = reply.send(result);
                if forced {
                    return Err(FORCED.into());
                }
            }
            Action::Pause => {
                release(&mut self.connection, &mut self.held)?;
                self.connection.request(Request::Pause)?;
                self.ves.suspend();
                state.update(|state| state.ves_ready = false);
            }
            Action::Resume => {
                if let Some(battery) = &mut self.battery {
                    let connection = &mut self.connection;
                    battery.update(true, |status| {
                        connection.request(Request::Battery(status.protocol()))
                    })?;
                }
                self.connection.request(Request::Resume)?;
                release(&mut self.connection, &mut self.held)?;
            }
            // Reset is the machine's own, as its reset button: tools that
            // still answer for a guest that sleeps or is shutting down would
            // take a restart and never carry it out.
            Action::Restart => {
                release(&mut self.connection, &mut self.held)?;
                self.connection.request(Request::Reset)?;
            }
            Action::SaveState => self.save_state()?,
            Action::CommitState(generation) => return self.commit_state(generation),
            Action::CancelState(generation, error) => self.cancel_state(generation, error)?,
            // The guest's tools shut it down as its user would, or else one
            // press of the power button does, as on hardware. Either way the
            // guest may ask its user first, and the machine runs, taking
            // input, until it powers off. A paused one runs again so that it
            // can hear the request.
            Action::Stop => {
                if state.get().status == Status::Paused {
                    self.connection.request(Request::Resume)?;
                    release(&mut self.connection, &mut self.held)?;
                }
                // A sleeping guest's tools cannot hear; the button wakes it.
                if state.get().asleep || !self.guest_shutdown() {
                    self.connection.send(Request::PowerButton)?;
                }
            }
            Action::ForceStop => {
                *self.context.firmware.lock().unwrap() = None;
                state.update(|state| state.status = Status::Stopping);
                return self.quit();
            }
            Action::Input(event) => {
                if self.usable() {
                    for request in self.held.requests(event)? {
                        self.connection.send(request)?;
                    }
                }
            }
            Action::DisplayInfo(info) => {
                if self.usable() {
                    self.connection.send(Request::Viewport {
                        head: info.head,
                        width: info.width,
                        height: info.height,
                        refresh_mhz: info.refresh,
                    })?;
                    // Thufur's display driver takes the size itself.
                    self.heads.insert(info.head, (info.width, info.height));
                    if self.machine.auto_resize
                        && !state.get().native_display_active
                        && let Some(tools) = &self.machine.tools
                    {
                        tools.guest_topology(&self.heads.values().copied().collect::<Vec<_>>());
                    }
                }
            }
            Action::Usb(request, reply) => {
                let result = if self.usable() {
                    usb(&mut self.connection, request, state)
                } else {
                    Err(UNAVAILABLE.into())
                };
                let _ = reply.send(result);
            }
            // The VMM keeps these for every machine of the session, from the
            // first on.
            Action::HostPointer(on) => {
                self.connection.send(Request::HostPointer(on))?;
            }
            Action::DesktopPaced(paced) => {
                self.connection.send(Request::DesktopPaced(paced))?;
            }
            Action::NetworkCable(plugged) => {
                self.connection.send(Request::NetworkCable(plugged))?;
            }
            Action::Ves(control) => {
                if let Err(error) = self.ves.send(control) {
                    self.log_error(&error);
                    self.ves.disconnect();
                    state.update(|state| {
                        state.ves_ready = false;
                        state.error = Some(error);
                    });
                }
            }
        }
        Ok(false)
    }

    fn quit(&mut self) -> Result<bool, String> {
        self.connection.send(Request::Quit)?;
        wait_exit(self.context.child, Duration::from_secs(5))?;
        Ok(true)
    }

    /// Takes the snapshot `name` while the machine holds still. One that
    /// fails partway goes when the machine next starts.
    fn snapshot(&mut self, name: &str) -> Result<Uuid, String> {
        let staged = thufur_config::snapshot::begin(&self.package, name)?;
        if let Some(frame) = self.context.display.primary() {
            let picture = staged.preview();
            // The snapshot is whole without its picture, but not with part of one.
            if (crate::display::Preview::copy(&frame).write_png(&picture)).is_err() {
                let _ = std::fs::remove_file(picture);
            }
        }
        let id = staged.snapshot.id;
        self.connection.request(Request::SnapshotDisks {
            name: id.to_string(),
            copies: staged.copies.clone(),
        })?;
        staged.commit().map(|()| id)
    }

    fn save_state(&mut self) -> Result<(), String> {
        let state = self.context.state;
        if !self.usable() {
            return Ok(());
        }
        self.before_save = state.get().status;
        state.update(|state| {
            state.status = Status::Saving;
            state.save_generation += 1;
        });
        let machine = &mut self.machine;
        let result = peripherals::record(&mut machine.hardware, &self.package, &machine.removable)
            .and_then(|()| {
                save(
                    &mut self.connection,
                    self.context.display,
                    &mut self.held,
                    self.context.state_path,
                    &machine.preview,
                    &machine.hardware,
                )
            });
        match result {
            Ok(()) => {
                self.commit_deadline = Some(Instant::now() + Duration::from_secs(60));
                state.update(|state| state.save_ready = true);
            }
            Err(error) => {
                self.log_error(&error);
                if self.before_save == Status::Running {
                    self.connection.request(Request::Resume)?;
                }
                let before_save = self.before_save;
                state.update(|state| {
                    state.status = before_save;
                    state.error = Some(error);
                });
            }
        }
        Ok(())
    }

    /// Whether save transaction `generation` is the one waiting for its
    /// commit; a late commit must not end a later one.
    fn save_waits(&self, generation: u64) -> bool {
        let snapshot = self.state().get();
        snapshot.save_ready && snapshot.save_generation == generation
    }

    fn commit_state(&mut self, generation: u64) -> Result<bool, String> {
        if !self.save_waits(generation) {
            return Ok(false);
        }
        self.commit_deadline = None;
        let state_path = self.context.state_path;
        let image = state_path.with_file_name("preview.pending.png");
        let committed = (|| -> Result<(), String> {
            if self.machine.hardware.graphics.is_some() {
                thufur_config::bundle::rename(&image, &state_path.with_file_name("preview.png"))
                    .map_err(|e| e.to_string())?;
            }
            thufur_config::bundle::rename(&state_path.with_file_name("pending.vmstate"), state_path)
                .map_err(|e| e.to_string())
        })();
        let state = self.context.state;
        state.update(|state| state.save_ready = false);
        match committed {
            Ok(()) => self.quit(),
            Err(error) => {
                cancel(&mut self.connection, state_path, self.before_save)?;
                let before_save = self.before_save;
                state.update(|state| {
                    state.status = before_save;
                    state.error = Some(error);
                });
                Ok(false)
            }
        }
    }

    fn cancel_state(&mut self, generation: u64, error: String) -> Result<(), String> {
        if !self.save_waits(generation) {
            return Ok(());
        }
        self.commit_deadline = None;
        let state = self.context.state;
        state.update(|state| state.save_ready = false);
        cancel(
            &mut self.connection,
            self.context.state_path,
            self.before_save,
        )
        .map_err(|cleanup| format!("{error}; cannot cancel saved state: {cleanup}"))?;
        let before_save = self.before_save;
        state.update(|state| {
            state.status = before_save;
            if !error.is_empty() {
                state.error = Some(error.clone());
            }
        });
        if !error.is_empty() {
            self.log_error(&error);
        }
        Ok(())
    }

    /// The session ended: the guest powers off as the user asked, unless the
    /// user forces a stop.
    fn disconnected(&mut self) -> Result<(), String> {
        let _ = release(&mut self.connection, &mut self.held);
        let state = self.context.state;
        let paused = state.get().status == Status::Paused;
        state.update(|state| state.status = Status::Stopping);
        // A paused VM must run to service the power button.
        if paused {
            let _ = self.connection.request(Request::Resume);
        }
        if !self.guest_shutdown() {
            let _ = self.connection.request(Request::PowerButton);
        }
        loop {
            if self
                .context
                .child
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_some()
            {
                return Ok(());
            }
            if self.context.receiver.force_stop_pending() {
                return self.action(Action::ForceStop).map(drop);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Thufur's display driver runs, so an automatic identity becomes Thufur's
/// from the next start.
fn follow_driver(package: &Path) -> Result<(), String> {
    let mut config = crate::storage::read_config(package)?;
    if config.graphics.identity != crate::graphics::Identity::Automatic {
        return Ok(());
    }
    config.graphics.identity = crate::graphics::Identity::Thufur;
    crate::storage::write_config(package, &config)
}

/// Follows BlackBerry 10's VES service through its forwarded port.
fn probe_ves(ves: &mut ves::Connection, state: &SessionState) {
    let snapshot = state.get();
    let port = snapshot
        .ports
        .iter()
        .find(|port| port.protocol == Protocol::Tcp && port.guest_port == 11811);
    if let (Status::Running, Some(port)) = (snapshot.status, port) {
        let ready = ves.update(port.host_port);
        state.update(|state| state.ves_ready = ready);
    } else {
        if matches!(snapshot.status, Status::Paused | Status::Saving) {
            ves.suspend();
        } else {
            ves.disconnect();
        }
        state.update(|state| state.ves_ready = false);
    }
}

fn release(connection: &mut Connection, held: &mut Held) -> Result<(), String> {
    for request in held.requests(Event::Release)? {
        connection.send(request)?;
    }
    Ok(())
}

/// How long the machine may go without host input before it pauses itself,
/// which its own setting gives, or the default when it leaves that unset.
fn pause_limit(power: crate::config::PowerConfig, agents: bool) -> Option<Duration> {
    let minutes = power.pause_minutes(agents);
    (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60))
}

/// Gives the machine a USB device of the host's, or takes one off, and
/// lists it as the VMM answered.
fn usb(connection: &mut Connection, usb: Usb, state: &SessionState) -> Result<(), String> {
    match usb {
        Usb::Attach {
            device,
            name,
            accessory,
        } => {
            connection.request(Request::UsbAttach {
                id: device,
                accessory,
            })?;
            state.update(|state| state.usb.push(UsbDevice { id: device, name }));
        }
        // A device the VMM said left is off already.
        Usb::Detach(device) if !state.get().usb.iter().any(|usb| usb.id == device) => {}
        Usb::Detach(device) => {
            connection.request(Request::UsbDetach(device))?;
            state.update(|state| state.usb.retain(|usb| usb.id != device));
        }
    }
    Ok(())
}

/// Changes the disc or the floppy disk, or does nothing for a query.
fn change(
    connection: &mut Connection,
    operation: peripherals::Operation,
    removable: &mut peripherals::Removable,
) -> Result<(), String> {
    let peripherals::Operation::Media { device, image } = operation else {
        return Ok(());
    };
    match device.as_str() {
        peripherals::OPTICAL => {
            let image = image.as_deref().map(peripherals::insertable).transpose()?;
            connection.request(Request::Optical(image.clone()))?;
            if let Some(image) = &image
                && !removable.images.contains(image)
            {
                removable.images.push(image.clone());
            }
            removable.optical = image;
        }
        peripherals::FLOPPY if let Some(drive) = removable.floppy_drive => {
            let image = image
                .as_deref()
                .map(|image| peripherals::insertable_floppy(image, drive))
                .transpose()?;
            connection.request(Request::Floppy(image.clone()))?;
            if let Some(image) = &image
                && !removable.floppies.contains(image)
            {
                removable.floppies.push(image.clone());
            }
            removable.floppy = image;
        }
        _ => return Err("Only an existing removable drive can change media.".into()),
    }
    Ok(())
}

/// Pauses the machine, takes the preview of a machine with a display
/// adapter and saves the machine to `pending.vmstate` beside `path`, leaving
/// it paused.
fn save(
    connection: &mut Connection,
    display: &Display,
    held: &mut Held,
    path: &Path,
    preview: &Mutex<Option<Arc<crate::display::Preview>>>,
    hardware: &profile::Hardware,
) -> Result<(), String> {
    if path.exists() {
        return Err("A saved state already exists.".into());
    }
    release(connection, held)?;
    connection.request(Request::Pause)?;
    let picture = match hardware.graphics {
        Some(_) => {
            let frame = display
                .primary()
                .ok_or("No display frame is available for saving.")?;
            Some(Arc::new(crate::display::Preview::copy(&frame)))
        }
        None => None,
    };
    *preview.lock().unwrap() = picture.clone();
    let temporary = path.with_file_name("pending.vmstate");
    let hardware_path = path.with_file_name("hardware.json");
    let picture_path = path.with_file_name("preview.pending.png");
    let result = (|| {
        // The saved state and what goes with it live in `State`.
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        if let Some(picture) = &picture {
            picture.write_png(&picture_path)?;
        }
        let file = fs::File::create(&hardware_path).map_err(|e| e.to_string())?;
        serde_json::to_writer(&file, hardware).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        connection.request(Request::Save(temporary.clone()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
        let _ = fs::remove_file(hardware_path);
        let _ = fs::remove_file(picture_path);
    }
    result
}

/// Drops a saved state that was not committed and continues as before.
fn cancel(connection: &mut Connection, path: &Path, original: Status) -> Result<(), String> {
    for name in thufur_config::bundle::UNCOMMITTED_STATE {
        let _ = fs::remove_file(path.with_file_name(name));
    }
    if original == Status::Running {
        connection.request(Request::Resume)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine that leaves its pause unset follows the agents, and one
    /// that sets it keeps its own stretch.
    #[test]
    fn an_unset_pause_follows_the_agents() {
        let unset = crate::config::PowerConfig::default();
        assert_eq!(pause_limit(unset, true), None);
        assert_eq!(pause_limit(unset, false), Some(Duration::from_secs(60)));
        let own = crate::config::PowerConfig {
            pause_after_idle_minutes: Some(5),
        };
        assert_eq!(pause_limit(own, true), Some(Duration::from_secs(300)));
        let off = crate::config::PowerConfig {
            pause_after_idle_minutes: Some(0),
        };
        assert_eq!(pause_limit(off, false), None);
    }
}
