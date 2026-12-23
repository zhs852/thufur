use crate::{
    clipboard,
    i18n::{tr, tr_f},
    library::Library,
    model::Operation,
    settings::Settings,
    shell::{self, Instance},
    usb, window,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};
use thufur_manager::{
    MachineView, Manager, Request, Resources, UsbAccessory, agents::Agents, config::Architecture,
    session::Status,
};
use thufur_mcp::access::Access;
use uuid::Uuid;
use windows::Win32::UI::Shell::FOLDERID_Profile;
use windows_reactor::{App as Reactor, ComponentCompletion};

const TOOLS: &str = "Thufur Tools.iso";

pub struct Shared {
    pub manager: Arc<Manager>,
    runs: Mutex<Runs>,
    watchers: Mutex<Vec<Watcher>>,
    next: AtomicU64,
    consoles: Mutex<HashMap<Uuid, Option<usize>>>,
    pub exiting: AtomicBool,
    /// Set while the manager saves what the editor made.
    pub saving: AtomicBool,
    pub settings: Mutex<Settings>,
    pub agents: Mutex<Agents>,
    selection: Mutex<Option<Uuid>>,
    pub presenting: AtomicBool,
    /// The third-party notices.
    pub notices: PathBuf,
    /// The image that installs Thufur Tools in a guest.
    pub tools: Option<PathBuf>,
    pub usb: Mutex<Vec<UsbAccessory>>,
    /// Those of them that no machine gave back.
    pub usb_left: Mutex<Vec<UsbAccessory>>,
}

#[derive(Default)]
struct Runs {
    operations: HashMap<Uuid, Operation>,
    errors: HashMap<Uuid, String>,
    alerts: Vec<String>,
    /// The copies the user stopped, whose failure is not an error.
    cancelled: HashSet<Uuid>,
}

type Notify = Box<dyn Fn() + Send + Sync>;

struct Watcher {
    token: u64,
    state: Notify,
    frames: Option<Notify>,
}

#[derive(Clone, Default)]
pub struct Pending(Arc<AtomicBool>);

impl Pending {
    pub fn notify<M: Clone + Send + Sync + 'static>(
        &self,
        completion: &ComponentCompletion<M>,
        message: M,
    ) -> Notify {
        let (pending, completion) = (Arc::clone(&self.0), completion.clone());
        Box::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = completion.clone().complete(message.clone());
            }
        })
    }

    pub fn taken(&self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct Watch(u64);

impl Drop for Watch {
    fn drop(&mut self) {
        let mut watchers = shared().watchers.lock().unwrap();
        watchers.retain(|watcher| watcher.token != self.0);
    }
}

static SHARED: OnceLock<Shared> = OnceLock::new();

pub fn shared() -> &'static Shared {
    SHARED.get().expect("the app opens the manager first")
}

pub fn run() -> ExitCode {
    let background = std::env::var_os("THUFUR_BACKGROUND").is_some();
    let Some(instance) = Instance::claim(!background) else {
        return ExitCode::SUCCESS;
    };
    let opened = resources().and_then(|resources| {
        let notices = resources.firmware.join("Licenses.txt");
        let tools = resources.tools.clone();
        let manager = Manager::open(&library()?, resources)?;
        Ok(Shared {
            manager,
            runs: Mutex::default(),
            watchers: Mutex::default(),
            next: AtomicU64::new(1),
            consoles: Mutex::default(),
            exiting: AtomicBool::new(false),
            saving: AtomicBool::new(false),
            settings: Mutex::new(Settings::load()),
            agents: Mutex::default(),
            selection: Mutex::default(),
            presenting: AtomicBool::new(false),
            notices,
            tools,
            usb: Mutex::default(),
            usb_left: Mutex::default(),
        })
    });
    let state = match opened {
        Ok(shared) => SHARED.get_or_init(|| shared),
        Err(error) => {
            shell::message_box(&tr_f("StartFailed", &[]), &error);
            return ExitCode::FAILURE;
        }
    };
    shell::claim_identity();
    instance.watch(|| shared().present());
    let commits = committer();
    let updates = state.manager.updates();
    updates.state.set(Some(Box::new(move || {
        let _ = commits.send(());
        shared().notify(false);
    })));
    updates.frames.set(Some(Box::new(|| shared().notify(true))));
    updates
        .desktop
        .set(Some(Box::new(|| shared().notify(true))));
    clipboard::supply();
    usb::start();
    let access = state.settings.lock().unwrap().agent_access();
    if access != Access::Never {
        let _ = state.set_agent_access(access);
    }
    let result = Reactor::run_component::<Library>(());
    let _ = state.agents.lock().unwrap().set(&state.manager, None);
    updates.state.set(None);
    updates.frames.set(None);
    updates.desktop.set(None);
    state.manager.shutdown();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            shell::message_box(tr("AppName"), &error.message());
            ExitCode::FAILURE
        }
    }
}

impl Shared {
    /// The callbacks run on the manager's threads.
    pub fn watch(&self, state: Notify, frames: Option<Notify>) -> Watch {
        let token = self.next.fetch_add(1, Ordering::Relaxed);
        self.watchers.lock().unwrap().push(Watcher {
            token,
            state,
            frames,
        });
        Watch(token)
    }

    pub fn notify(&self, frames: bool) {
        for watcher in self.watchers.lock().unwrap().iter() {
            match (frames, &watcher.frames) {
                (false, _) => (watcher.state)(),
                (true, Some(notify)) => notify(),
                (true, None) => {}
            }
        }
    }

    /// Notes the window of machine `id`, `Some(None)` while WinUI makes it.
    pub fn set_console(&self, id: Uuid, window: Option<Option<usize>>) {
        let mut consoles = self.consoles.lock().unwrap();
        match window {
            Some(window) => consoles.insert(id, window),
            None => consoles.remove(&id),
        };
    }

    /// Brings the window of machine `id` to the front, or has `open` make it.
    pub fn show_console(&self, id: Uuid, open: impl FnOnce()) {
        let window = self.consoles.lock().unwrap().get(&id).copied();
        match window {
            Some(Some(window)) => window::activate(window),
            Some(None) => {}
            None => open(),
        }
    }

    pub fn view(&self, id: Uuid) -> Option<MachineView> {
        (self.manager.views().into_iter()).find(|view| view.machine.config.id == id)
    }

    pub fn operation(&self, id: Uuid) -> Option<Operation> {
        self.runs.lock().unwrap().operations.get(&id).copied()
    }

    pub fn failure(&self, view: &MachineView) -> Option<String> {
        let id = view.machine.config.id;
        let error = self.runs.lock().unwrap().errors.get(&id).cloned();
        (error.or_else(|| view.state.error.clone())).or_else(|| view.state.display_error.clone())
    }

    pub fn dismiss(&self, id: Uuid) {
        if self.runs.lock().unwrap().errors.remove(&id).is_some() {
            self.notify(false);
        }
    }

    /// Has the library show machine `id`, once it lists it.
    pub fn select(&self, id: Option<Uuid>) {
        *self.selection.lock().unwrap() = id;
        self.notify(false);
    }

    pub fn take_selection(&self) -> Option<Uuid> {
        self.selection.lock().unwrap().take()
    }

    /// Has the library tell `error`.
    pub fn alert(&self, error: String) {
        self.runs.lock().unwrap().alerts.push(error);
        self.notify(false);
    }

    pub fn take_alerts(&self) -> Vec<String> {
        std::mem::take(&mut self.runs.lock().unwrap().alerts)
    }

    /// A turn-off overrides a running operation, so that a guest that never
    /// powers off cannot hold its machine.
    pub fn can(&self, operation: Operation, view: &MachineView) -> bool {
        let running = self.operation(view.machine.config.id);
        operation.allowed(view.state.status)
            && match operation {
                Operation::TurnOff => running != Some(Operation::TurnOff),
                _ => running.is_none() && view.state.status != Status::Saving,
            }
    }

    pub fn perform(&'static self, operation: Operation, id: Uuid) {
        if let Some(request) = operation.request(id) {
            self.run(operation, id, request);
        }
    }

    pub fn duplicate(&'static self, id: Uuid) {
        if let Some(view) = self.view(id) {
            let name = tr_f("CopyName", &[("name", &view.machine.config.name)]);
            self.run(Operation::Duplicate, id, Request::Duplicate { id, name });
        }
    }

    /// Moves the machine's package into `destination`, or into the library.
    pub fn move_to(&'static self, id: Uuid, destination: Option<PathBuf>) {
        self.run(Operation::Move, id, Request::Move { id, destination });
    }

    pub fn run(&'static self, operation: Operation, id: Uuid, request: Request) {
        if !self.view(id).is_some_and(|view| self.can(operation, &view)) {
            return;
        }
        {
            let mut runs = self.runs.lock().unwrap();
            runs.operations.insert(id, operation);
            runs.errors.remove(&id);
        }
        self.notify(false);
        std::thread::spawn(move || {
            let answer = self.manager.request(request);
            let mut runs = self.runs.lock().unwrap();
            runs.operations.remove(&id);
            let cancelled = runs.cancelled.remove(&id);
            let mut copy = None;
            match answer {
                Ok(answer) if operation == Operation::Duplicate => copy = identity(&answer),
                Ok(_) => {}
                Err(_) if cancelled => {}
                Err(error) if operation.library() => runs.alerts.push(error),
                Err(error) => {
                    runs.errors.insert(id, error);
                }
            }
            drop(runs);
            if copy.is_some() {
                self.select(copy);
            }
            self.notify(false);
        });
    }

    pub fn can_cancel(&self, id: Uuid) -> bool {
        let runs = self.runs.lock().unwrap();
        runs.operations.get(&id).is_some_and(|o| o.transfers()) && !runs.cancelled.contains(&id)
    }

    /// Stops the copy that makes or changes machine `id`, which then fails
    /// as cancelled.
    pub fn cancel(&'static self, id: Uuid) {
        if self.can_cancel(id) {
            self.runs.lock().unwrap().cancelled.insert(id);
            self.notify(false);
            std::thread::spawn(move || self.manager.request(Request::Cancel { id }));
        }
    }

    /// Brings the library's window to the front.
    pub fn present(&self) {
        self.presenting.store(true, Ordering::Release);
        self.notify(false);
    }

    pub fn active(&self) -> bool {
        (self.manager.views().iter()).any(|view| view.state.status.active())
    }

    pub fn save_all(&self) -> Result<(), String> {
        let mut ids = Vec::new();
        for view in self.manager.views() {
            let id = view.machine.config.id;
            match view.state.status {
                Status::Starting | Status::Running | Status::Paused => {
                    self.manager.request(Request::SaveState { id })?;
                    ids.push(id);
                }
                Status::Saving => ids.push(id),
                _ => {}
            }
        }
        self.manager.request(Request::WaitSaved { ids }).map(drop)
    }

    pub fn change_settings(&self, change: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let mut settings = self.settings.lock().unwrap();
        change(&mut settings);
        let saved = settings.save();
        drop(settings);
        self.notify(false);
        saved
    }

    pub fn shut_down_all(&self) -> Result<(), String> {
        self.manager.request(Request::Shutdown).map(drop)
    }
}

/// Off the UI thread, so that a save finishes while the windows wait for it
/// or are gone.
fn committer() -> mpsc::Sender<()> {
    let (wake, woken) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let mut committed = HashSet::new();
        while woken.recv().is_ok() {
            while woken.try_recv().is_ok() {}
            for view in shared().manager.views() {
                let (id, generation) = (view.machine.config.id, view.state.save_generation);
                if view.state.save_ready && committed.insert((id, generation)) {
                    let request = Request::CommitState { id, generation };
                    if let Err(error) = shared().manager.request(request) {
                        shared().runs.lock().unwrap().errors.insert(id, error);
                        shared().notify(false);
                    }
                }
            }
        }
    });
    wake
}

pub fn identity(answer: &serde_json::Value) -> Option<Uuid> {
    Uuid::parse_str(answer.get("id")?.as_str()?).ok()
}

/// Disks stay out of local app data, which a packaged app's uninstall
/// removes and another channel of the app cannot see.
fn library() -> Result<PathBuf, String> {
    let profile = shell::known_folder(&FOLDERID_Profile).ok_or(tr("DataFolderUnknown"))?;
    Ok(profile.join("Thufur"))
}

fn resources() -> Result<Resources, String> {
    let data = thufur_mcp::package::folder().ok_or(tr("DataFolderUnknown"))?;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = executable.parent().ok_or(tr("AppFolderUnknown"))?;
    let firmware = bin.join("../share/thufur");
    if !firmware.join(Architecture::HOST.firmware()).is_file() {
        return Err(tr_f("FirmwareMissing", &[]));
    }
    let tools = Some(firmware.join(TOOLS)).filter(|image| image.is_file());
    Ok(Resources {
        vmm: bin.join("thufur.exe"),
        firmware: canonical(&firmware)?,
        // The device library draws through its own backend here.
        backend: PathBuf::new(),
        tools: tools.as_deref().map(canonical).transpose()?,
        trash: true,
        logs: Some(data.join("Logs").join("Global")),
    })
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(|e| e.to_string())
}
