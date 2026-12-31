use crate::{
    agents::{AgentStatus, Start},
    console::Console,
    i18n::{gettext, gettext_f},
    library::Library,
    logs::Logs,
    model::{Key, Operation},
    preferences::Preferences,
    settings::Settings,
    snapshots::Snapshots,
};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use thufur_manager::{
    MachineView, Manager, Request, Resolution, Resources, agents::Agents, config::Architecture,
    session::Status,
};
use thufur_mcp::access::Access;
use uuid::Uuid;

pub const ID: &str = "moe.zhs.thufur";
const TOOLS: &str = "Thufur Tools.iso";
const POLL: Duration = Duration::from_millis(250);

const STYLE: &str = "
.grayscale { filter: grayscale(1); }
.screen { background: @view_bg_color; }
.scrim { background: alpha(@view_bg_color, 0.6); }
button.play { min-width: 64px; min-height: 64px; }
button.play image { -gtk-icon-size: 32px; }
.status-light { min-width: 8px; min-height: 8px; border-radius: 50%; }
.status-light.running { background: @success_bg_color; }
.status-light.agent { background: @accent_bg_color; }
.status-light.paused { background: @warning_bg_color; }
.status-light.failed { background: @error_bg_color; }
.artwork { border-radius: 4px; }
.snapshot { border-radius: 6px; background: alpha(currentColor, 0.1); }
box.now-playing > .artwork { border-radius: 10px; background: alpha(currentColor, 0.1); }
menubutton.now-playing > button { padding: 6px; }
box.now-playing { padding: 6px; }
box.now-playing scale { padding: 6px 0; }
scale.fixed slider { opacity: 0; }
.notice { padding: 18px; border-radius: 12px; }
.dark-screen { background: black; }
.dark-screen > .notice { background: none; box-shadow: none; }
flowbox.tiles > flowboxchild { padding: 0; }
window.guest, popover.guest > contents { background: none; min-width: 0; min-height: 0; }
window.guest, window.guest.csd { border-radius: 0; }
popover.guest > contents { padding: 0; border-radius: 0; }
window.guest.rounded, window.guest.csd.rounded, popover.guest.rounded > contents, .guest .rounded { border-radius: 4px; }
window.guest.round, window.guest.csd.round, popover.guest.round > contents, .guest .round { border-radius: 8px; }
toolbarview.over-picture > .top-bar { background-color: @headerbar_bg_color; color: @headerbar_fg_color; box-shadow: 0 1px @headerbar_shade_color; }
";

pub fn run() -> ExitCode {
    let application = adw::Application::builder().application_id(ID).build();
    let app: Rc<RefCell<Option<Rc<App>>>> = Rc::default();
    application.connect_startup(|application| {
        gtk::Window::set_default_icon_name(ID);
        let style = gtk::CssProvider::new();
        style.load_from_string(STYLE);
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(
                &display,
                &style,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
        application.set_accels_for_action("app.new", &["<Control>n"]);
        application.set_accels_for_action("app.open", &["<Control>o"]);
        application.set_accels_for_action("app.quit", &["<Control>q"]);
        application.set_accels_for_action("app.preferences", &["<Control>comma"]);
        application.set_accels_for_action("win.show-help-overlay", &["<Control>question"]);
    });
    application.connect_activate(move |application| {
        if let Some(app) = app.borrow().as_ref() {
            app.library.present();
            return;
        }
        match App::open(application) {
            Ok(opened) => *app.borrow_mut() = Some(opened),
            Err(error) => failed(application, &error),
        }
    });
    if application.run() == glib::ExitCode::SUCCESS {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn failed(application: &adw::Application, error: &str) {
    let window = adw::ApplicationWindow::builder()
        .application(application)
        .default_width(360)
        .build();
    window.present();
    let alert = adw::AlertDialog::new(Some(gettext("Unable to Open Library")), Some(error));
    alert.add_response("quit", gettext("_Quit"));
    alert.connect_response(None, {
        let window = window.clone();
        move |_, _| window.close()
    });
    alert.present(Some(&window));
}

pub struct App {
    pub application: adw::Application,
    pub manager: Arc<Manager>,
    pub library: Library,
    consoles: RefCell<HashMap<Uuid, Console>>,
    logs: RefCell<HashMap<Option<Uuid>, Rc<Logs>>>,
    pub snapshots: RefCell<std::rc::Weak<Snapshots>>,
    operations: RefCell<HashMap<Uuid, Operation>>,
    errors: RefCell<HashMap<Uuid, String>>,
    /// Suppress errors from transfers the user cancelled.
    cancelled: RefCell<HashSet<Uuid>>,
    polling: RefCell<Option<glib::SourceId>>,
    /// A refresh can report the same save as ready until the commit finishes.
    committing: RefCell<HashSet<(Uuid, u64)>>,
    pub(crate) closing: Cell<bool>,
    pub(crate) settings: RefCell<Settings>,
    pub(crate) agents: RefCell<Agents>,
    pub(crate) agent_status: RefCell<AgentStatus>,
    pub(crate) announced: RefCell<HashSet<Start>>,
    pub(crate) preferences: RefCell<Option<Rc<Preferences>>>,
    /// An agent started the app and no window has opened yet.
    pub(crate) background: Cell<bool>,
    pub(crate) leaving: RefCell<Option<glib::SourceId>>,
    pub(crate) tools: Option<PathBuf>,
    pub(crate) notices: Option<PathBuf>,
    packages: crate::packages::Packages,
    pub(crate) usb: crate::usb::Devices,
}

type Action = fn(&Rc<App>);

thread_local! {
    static APP: RefCell<Option<std::rc::Weak<App>>> = const { RefCell::new(None) };
}

impl App {
    fn open(application: &adw::Application) -> Result<Rc<Self>, String> {
        crate::clipboard::supply();
        crate::mpris::supply();
        let resources = resources()?;
        let tools = resources.tools.clone();
        let notices = [
            resources.firmware.join("Licenses.txt"),
            resources.firmware.join("../licenses/linux/Licenses.txt"),
        ]
        .into_iter()
        .find(|notices| notices.is_file());
        let manager = Manager::open(&library()?, resources)?;
        let app = Rc::new_cyclic(|this| Self {
            application: application.clone(),
            library: Library::new(application, this.clone()),
            manager,
            consoles: RefCell::default(),
            logs: RefCell::default(),
            snapshots: RefCell::default(),
            operations: RefCell::default(),
            errors: RefCell::default(),
            cancelled: RefCell::default(),
            polling: RefCell::default(),
            committing: RefCell::default(),
            closing: Cell::default(),
            settings: RefCell::new(Settings::load()),
            agents: RefCell::default(),
            agent_status: RefCell::default(),
            announced: RefCell::default(),
            preferences: RefCell::default(),
            background: Cell::new(std::env::var_os("THUFUR_BACKGROUND").is_some()),
            leaving: RefCell::default(),
            tools,
            notices,
            packages: crate::packages::Packages::new(this.clone()),
            usb: crate::usb::Devices::default(),
        });
        APP.with(|current| *current.borrow_mut() = Some(Rc::downgrade(&app)));
        app.actions();
        let updates = app.manager.updates();
        updates.state.set(Some(signal(|app| app.state_changed())));
        updates.frames.set(Some(signal(|app| app.frames_changed())));
        (updates.desktop).set(Some(signal(|app| app.desktops_changed())));
        application.connect_shutdown({
            let manager = Arc::clone(&app.manager);
            let weak = Rc::downgrade(&app);
            move |_| {
                if let Some(app) = weak.upgrade() {
                    let _ = app.agents.borrow_mut().set(&app.manager, None);
                }
                manager.updates().state.set(None);
                manager.updates().frames.set(None);
                manager.updates().desktop.set(None);
                manager.shutdown();
            }
        });
        let access = app.settings.borrow().agent_access();
        if access != Access::Never {
            let _ = app.set_agent_access(access);
        }
        app.usb.start(&app);
        app.state_changed();
        let weak = Rc::downgrade(&app);
        app.library.window.connect_visible_notify(move |window| {
            if let Some(app) = weak.upgrade().filter(|_| window.is_visible()) {
                app.background.set(false);
            }
        });
        if !app.background.get() {
            app.library.present();
        }
        Ok(app)
    }

    fn actions(self: &Rc<Self>) {
        let entries: [(&str, Action); 6] = [
            ("new", |app| crate::editor::new_machine(app)),
            ("open", |app| app.library.choose_package()),
            ("preferences", |app| app.preferences()),
            ("logs", |app| app.logs(None)),
            ("about", |app| app.library.about()),
            ("quit", |app| app.quit()),
        ];
        for (name, run) in entries {
            let action = gio::SimpleAction::new(name, None);
            let app = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(app) = app.upgrade() {
                    run(&app);
                }
            });
            self.application.add_action(&action);
        }
        let show = gio::SimpleAction::new("show-machine", Some(glib::VariantTy::STRING));
        let app = Rc::downgrade(self);
        show.connect_activate(move |_, id| {
            let id = id
                .and_then(|id| id.str())
                .and_then(|id| Uuid::parse_str(id).ok());
            if let (Some(app), Some(id)) = (app.upgrade(), id) {
                app.set_seamless(id, false);
                app.console(id);
            }
        });
        self.application.add_action(&show);
        let app = Rc::downgrade(self);
        self.library.window.connect_close_request(move |_| {
            if let Some(app) = app.upgrade() {
                app.quit();
            }
            glib::Propagation::Stop
        });
        // SAFETY: The handler takes no data and runs on the main context.
        unsafe { g_unix_signal_add(libc::SIGTERM, Some(terminated), std::ptr::null_mut()) };
    }

    pub fn notify(&self, tag: &str, machine: Uuid, title: &str, body: &str) {
        let note = gio::Notification::new(title);
        if !body.trim().is_empty() {
            note.set_body(Some(body));
        }
        note.set_default_action_and_target_value(
            "app.show-machine",
            Some(&machine.to_string().to_variant()),
        );
        self.application.send_notification(Some(tag), &note);
    }

    pub fn state_changed(&self) {
        self.agents_changed();
        self.leave_when_idle();
        let library = self.manager.library();
        if library.notifications {
            for (tag, change) in self.manager.take_notifications() {
                if let Some(note) = change {
                    let title = if note.title.trim().is_empty() {
                        let Some(vm) = library.machine(note.machine) else {
                            continue;
                        };
                        &vm.machine.config.name
                    } else {
                        &note.title
                    };
                    self.notify(&tag, note.machine, title, &note.body);
                } else {
                    self.application.withdraw_notification(&tag);
                }
            }
        }
        self.library.show(&library);
        (self.packages).watch(
            library
                .unavailable
                .iter()
                .map(|package| package.path.clone()),
        );
        self.consoles
            .borrow_mut()
            .retain(|id, console| console.update(library.machine(*id)));
        if let Some(snapshots) = self.snapshots.borrow().upgrade() {
            snapshots.update(self);
        }
        for view in &library.machines {
            if view.state.save_ready {
                self.commit(view.machine.config.id, view.state.save_generation);
            }
        }
        self.poll();
    }

    /// No file grants need saving before the commit.
    fn commit(&self, id: Uuid, generation: u64) {
        if !self.committing.borrow_mut().insert((id, generation)) {
            return;
        }
        let manager = Arc::clone(&self.manager);
        glib::spawn_future_local(async move {
            let request = Request::CommitState { id, generation };
            let answer = gio::spawn_blocking(move || manager.request(request))
                .await
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            if let Err(error) = answer {
                with(|app| {
                    app.tell(id, error);
                    app.state_changed();
                });
            }
        });
    }

    fn poll(&self) {
        let copying = self.operations.borrow().values().any(|o| o.transfers());
        let mut polling = self.polling.borrow_mut();
        if copying && polling.is_none() {
            *polling = Some(glib::timeout_add_local(POLL, || {
                with(|app| app.state_changed());
                glib::ControlFlow::Continue
            }));
        } else if !copying && let Some(source) = polling.take() {
            source.remove();
        }
    }

    fn frames_changed(&self) {
        for console in self.consoles.borrow().values() {
            console.refresh(&self.manager);
        }
    }

    fn desktops_changed(&self) {
        for console in self.consoles.borrow().values() {
            console.follow_desktop(&self.manager);
        }
    }

    pub fn set_seamless(&self, id: Uuid, on: bool) {
        if let Some(console) = self.consoles.borrow().get(&id) {
            console.set_seamless(on);
        }
    }

    pub fn view(&self, id: Uuid) -> Option<MachineView> {
        (self.manager.views().into_iter()).find(|view| view.machine.config.id == id)
    }

    pub fn console(self: &Rc<Self>, id: Uuid) {
        if let Some(console) = self.consoles.borrow().get(&id) {
            console.present();
            return;
        }
        let Some(view) = self.view(id).filter(|view| view.state.status.active()) else {
            return;
        };
        let console = Console::new(self, &view);
        console.update(Some(&view));
        console.refresh(&self.manager);
        console.present();
        self.consoles.borrow_mut().insert(id, console);
    }

    pub fn logs(self: &Rc<Self>, id: Option<Uuid>) {
        if let Some(logs) = self.logs.borrow().get(&id) {
            logs.load();
            logs.window.present();
            return;
        }
        let name = id
            .and_then(|id| self.view(id))
            .map(|view| view.machine.config.name);
        let logs = Logs::new(self, id, name.as_deref().unwrap_or("Thufur"));
        let app = Rc::downgrade(self);
        logs.window.connect_close_request(move |_| {
            if let Some(app) = app.upgrade() {
                app.logs.borrow_mut().remove(&id);
            }
            glib::Propagation::Proceed
        });
        logs.window.present();
        self.logs.borrow_mut().insert(id, logs);
    }

    pub fn console_closed(&self, id: Uuid) {
        self.consoles.borrow_mut().remove(&id);
    }

    pub fn operation(&self, id: Uuid) -> Option<Operation> {
        self.operations.borrow().get(&id).copied()
    }

    pub fn state_label(&self, view: &MachineView) -> String {
        let id = view.machine.config.id;
        let activity = self.operation(id).and_then(|o| o.activity());
        (activity.map(str::to_owned))
            .or_else(|| self.agent_usage(id))
            .or_else(|| self.failure(view).map(|_| gettext("Failed").to_owned()))
            .unwrap_or_else(|| crate::model::status(view.state.status).to_owned())
    }

    pub fn keep_settings(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings.borrow_mut());
        if let Err(error) = self.settings.borrow().save() {
            self.library.alert(&error);
        }
    }

    pub fn change_settings(&self, change: impl FnOnce(&mut Settings)) {
        self.keep_settings(change);
        for console in self.consoles.borrow().values() {
            console.follow_settings(&self.settings.borrow());
        }
    }

    pub fn failure(&self, view: &MachineView) -> Option<String> {
        let id = view.machine.config.id;
        (self.errors.borrow().get(&id).cloned())
            .or_else(|| view.state.error.clone())
            .or_else(|| view.state.display_error.clone())
    }

    pub fn dismissible(&self, id: Uuid) -> bool {
        self.errors.borrow().contains_key(&id)
    }

    pub fn dismiss(&self, id: Uuid) {
        if self.errors.borrow_mut().remove(&id).is_some() {
            self.state_changed();
        }
    }

    pub fn unavailable(&self, view: &MachineView) -> bool {
        self.operations
            .borrow()
            .contains_key(&view.machine.config.id)
            || view.state.status == Status::Saving
    }

    /// A hung guest must still allow a forced stop during shutdown.
    pub fn can_force_stop(&self, view: &MachineView) -> bool {
        self.operation(view.machine.config.id) != Some(Operation::ForceStop)
            && view.state.status.active()
            && view.state.status != Status::Saving
    }

    pub fn can_cancel(&self, id: Uuid) -> bool {
        self.operation(id).is_some_and(Operation::transfers)
            && !self.cancelled.borrow().contains(&id)
    }

    pub fn perform(self: &Rc<Self>, operation: Operation, id: Uuid) {
        let (Some(view), Some(request)) = (self.view(id), operation.request(id)) else {
            return;
        };
        let allowed = if operation == Operation::ForceStop {
            self.can_force_stop(&view)
        } else {
            !self.unavailable(&view)
        };
        if !allowed {
            return;
        }
        let shows = view.machine.config.graphics.enabled;
        self.run(operation, id, request, move |app, answer| {
            if let Some(path) = answer["missing_image"].as_str() {
                app.library.alert(&gettext_f("“{path}” is unavailable. The virtual machine started with an empty optical drive.", &[("path", path)]));
            }
            if shows && matches!(operation, Operation::Start | Operation::Restore) {
                app.console(id);
            }
        });
    }

    pub fn duplicate(self: &Rc<Self>, id: Uuid) {
        let Some(view) = self.view(id).filter(|view| !self.unavailable(view)) else {
            return;
        };
        let name = gettext_f("{name} (copy)", &[("name", &view.machine.config.name)]);
        let destination = self.settings.borrow().default_location.clone();
        self.run(
            Operation::Duplicate,
            id,
            Request::Duplicate {
                id,
                name,
                destination,
            },
            |app, answer| {
                if let Some(copy) = identity(&answer) {
                    app.library.select(&Key::Machine(copy));
                }
            },
        );
    }

    pub fn move_to(self: &Rc<Self>, id: Uuid, destination: Option<PathBuf>) {
        if self.view(id).is_none_or(|view| self.unavailable(&view)) {
            return;
        }
        self.run(
            Operation::Move,
            id,
            Request::Move { id, destination },
            |_, _| {},
        );
    }

    pub fn cancel(self: &Rc<Self>, id: Uuid) {
        if !self.can_cancel(id) {
            return;
        }
        self.cancelled.borrow_mut().insert(id);
        self.state_changed();
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            let _ = app.ask(Request::Cancel { id }).await;
        });
    }

    pub fn open_package(self: &Rc<Self>, path: PathBuf, resolution: Option<Resolution>) {
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            let request = Request::Open {
                path: path.clone(),
                resolution,
            };
            match app.ask(request).await {
                Err(error) => app.library.alert(&error),
                Ok(answer) if answer.get("conflict").is_some() => app.library.resolve(path),
                Ok(answer) => {
                    app.state_changed();
                    if let Some(id) = identity(&answer) {
                        app.library.select(&Key::Machine(id));
                    }
                }
            }
        });
    }

    pub fn unlink(self: &Rc<Self>, id: Uuid) {
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            if let Err(error) = app.ask(Request::Unlink { id }).await {
                app.library.alert(&error);
            }
            app.state_changed();
        });
    }

    pub fn reload(self: &Rc<Self>, path: PathBuf) {
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            if let Err(error) = app.ask(Request::Reload { path }).await {
                app.library.alert(&error);
            }
            app.state_changed();
        });
    }

    pub fn run(
        self: &Rc<Self>,
        operation: Operation,
        id: Uuid,
        request: Request,
        done: impl FnOnce(&Rc<Self>, serde_json::Value) + 'static,
    ) {
        self.operations.borrow_mut().insert(id, operation);
        self.errors.borrow_mut().remove(&id);
        self.state_changed();
        let app = Rc::clone(self);
        glib::spawn_future_local(async move {
            let answer = app.ask(request).await;
            app.operations.borrow_mut().remove(&id);
            let cancelled = app.cancelled.borrow_mut().remove(&id);
            match answer {
                Ok(answer) => done(&app, answer),
                Err(_) if cancelled => {}
                Err(error) if operation.library() => app.library.alert(&error),
                Err(error) => app.tell(id, error),
            }
            app.state_changed();
        });
    }

    fn tell(&self, id: Uuid, error: String) {
        match self.consoles.borrow().get(&id) {
            Some(console) => self.library.alert_over(console.window(), &error),
            None => {
                self.errors.borrow_mut().insert(id, error);
            }
        }
    }

    pub async fn ask(&self, request: Request) -> Result<serde_json::Value, String> {
        let manager = Arc::clone(&self.manager);
        gio::spawn_blocking(move || manager.request(request))
            .await
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }
}

pub(crate) fn identity(answer: &serde_json::Value) -> Option<Uuid> {
    Uuid::parse_str(answer.get("id")?.as_str()?).ok()
}

unsafe extern "C" {
    fn g_unix_signal_add(
        signal: libc::c_int,
        handler: glib::ffi::GSourceFunc,
        data: glib::ffi::gpointer,
    ) -> libc::c_uint;
}

unsafe extern "C" fn terminated(_: glib::ffi::gpointer) -> glib::ffi::gboolean {
    with(|app| app.save_and_quit());
    glib::ffi::G_SOURCE_REMOVE
}

pub(crate) fn with(action: impl FnOnce(&Rc<App>)) {
    APP.with(|current| {
        if let Some(app) = current.borrow().as_ref().and_then(std::rc::Weak::upgrade) {
            action(&app);
        }
    });
}

fn signal(action: fn(&App)) -> Box<dyn Fn() + Send + Sync> {
    let pending = Arc::new(AtomicBool::new(false));
    Box::new(move || {
        if pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = Arc::clone(&pending);
        // `invoke` can reenter the request that triggered this update.
        glib::MainContext::default().spawn(async move {
            pending.store(false, Ordering::Release);
            with(|app| action(app));
        });
    })
}

fn library() -> Result<PathBuf, String> {
    let data = glib::user_data_dir();
    if !data.is_absolute() {
        return Err(gettext("The data folder is unknown.").into());
    }
    Ok(data.join(ID).join("Machines"))
}

fn resources() -> Result<Resources, String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = executable
        .parent()
        .ok_or(gettext("The app’s folder is unknown."))?;
    let firmware = [
        bin.join("../share/thufur"),
        bin.join("../../.build/firmware"),
    ]
    .into_iter()
    .find(|folder| folder.join(Architecture::HOST.firmware()).is_file())
    .ok_or(gettext("The app’s firmware is missing."))?;
    let tools = [firmware.join(TOOLS), firmware.join("../tools").join(TOOLS)]
        .into_iter()
        .find(|image| image.is_file());
    Ok(Resources {
        vmm: bin.join("thufur"),
        firmware: canonical(&firmware)?,
        backend: PathBuf::new(),
        tools: tools.as_deref().map(canonical).transpose()?,
        trash: true,
        logs: None,
    })
}

fn canonical(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(|e| e.to_string())
}
