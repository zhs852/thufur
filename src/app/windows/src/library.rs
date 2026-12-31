use crate::{
    agents::{self, Start},
    app::{Pending, Watch, shared},
    clipboard,
    editor::{Kept, Subject, storage::inspect},
    i18n::{tr, tr_f},
    layout, media,
    model::Operation,
    notifications,
    settings::Settings,
    window::{self, Event},
};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use thufur_manager::{
    Library as Listing, MachineView, UnavailableMachine, storage::images::MediaSelection,
};
use uuid::Uuid;
use windows_reactor::*;

mod commands;
mod dialogs;
mod order;
mod packages;
mod pages;
mod search;
mod settings;
mod still;

use commands::{open, shortcuts};
use order::dragging;
use pages::tag;
use still::Still;

const PROGRESS: Duration = Duration::from_millis(250);
const SELECT: Duration = Duration::from_millis(50);
const IDLE: Duration = Duration::from_secs(30);
const NEW: &str = "new";
const SETTINGS: &str = "settings";

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Item {
    Machine(Uuid),
    Package(PathBuf),
    New,
    Settings,
}

#[derive(Clone)]
pub enum Message {
    State,
    Select(Option<String>),
    Perform(Operation),
    Connect,
    OpenConsole(Uuid),
    New,
    Quick,
    Custom,
    Installer(Option<PathBuf>),
    Inspected(PathBuf, Result<MediaSelection, String>),
    Open,
    Edit,
    Closed(Item),
    Navigate(Option<Detail>),
    Licenses,
    Show,
    MoveTo,
    MoveInto(Uuid, Option<PathBuf>),
    CancelCopy(Uuid),
    TryAgain,
    Remove,
    Nothing,
    Capture,
    Captured(Uuid, Option<Vec<u8>>),
    Window(usize),
    Picked(Option<PathBuf>),
    Dropped(Vec<PathBuf>),
    Opened(Result<Option<Uuid>, String>),
    Conflict(PathBuf),
    Resolved(ContentDialogResult),
    CheckPackages,
    Done(Result<(), String>),
    DeleteClosed(ContentDialogResult),
    Confirmed(ContentDialogResult),
    AlertClosed,
    Dismiss(Uuid),
    RestoreUsb(u64),
    ExitRequested,
    ExitClosed(ContentDialogResult),
    Exited(Result<(), String>),
    Search(String),
    Suggested(String),
    Submit,
    Grab(Uuid, PointerEventInfo),
    Drag(PointerEventInfo),
    Move(isize),
    FocusSearch,
    PhysicalResolution(bool),
    ChooseLocation,
    SetLocation(Option<PathBuf>),
    AgentAccess(Option<usize>),
    CopyPrompt,
    Disconnect(Uuid),
    PaneOpen(bool),
    TogglePane,
    DisplayMode(NavigationViewDisplayMode),
    Hide,
    Leave,
}

#[derive(Clone)]
pub enum Detail {
    Snapshots,
    Logs,
    About,
    Licenses(Arc<str>),
    PrivacyPolicy,
}

pub struct Library {
    listing: Listing,
    selected: Option<Item>,
    detail: Option<Detail>,
    logs_search: ElementRef<AutoSuggestBox>,
    selecting: Option<ComponentTimer>,
    still: Still,
    capture: Option<ComponentTimer>,
    copying: Option<ComponentTimer>,
    packages: packages::Packages,
    window: usize,
    shortcuts: RoutedCallback<KeyEventInfo>,
    dragging: RoutedCallback<PointerEventInfo>,
    held: Rc<Cell<bool>>,
    /// An agent started the app and no window has opened yet.
    background: bool,
    hide: Option<ComponentTimer>,
    leave: Option<ComponentTimer>,
    resolving: Option<PathBuf>,
    capturing: bool,
    search: search::Search,
    dragged: Option<(Uuid, PointerEventInfo, usize)>,
    editors: HashMap<Item, (Subject, Kept)>,
    announced: HashSet<Start>,
    pane_open: bool,
    /// WinUI resets the user's pane preference when the display mode changes.
    pane_toggled: bool,
    mode: NavigationViewDisplayMode,
    alert: Option<String>,
    deleting: Option<Uuid>,
    confirming: Option<(Uuid, Operation)>,
    asking_exit: bool,
    exiting: bool,
    pending: Pending,
    _watch: Watch,
}

impl Library {
    fn items(&self) -> Vec<Item> {
        let machines = self.listing.machines.iter();
        let machines = machines.map(|view| Item::Machine(view.machine.config.id));
        let packages = self.listing.unavailable.iter();
        machines
            .chain(packages.map(|package| Item::Package(package.path.clone())))
            .collect()
    }

    fn narrow(&self) -> bool {
        self.mode == NavigationViewDisplayMode::Minimal
    }

    fn selected_machine(&self) -> Option<&MachineView> {
        match &self.selected {
            Some(Item::Machine(id)) => self.listing.machine(*id),
            _ => None,
        }
    }

    fn selected_package(&self) -> Option<&UnavailableMachine> {
        match &self.selected {
            Some(Item::Package(path)) => {
                (self.listing.unavailable.iter()).find(|p| p.path == *path)
            }
            _ => None,
        }
    }

    fn open_editor(&self) -> Option<(&Item, &(Subject, Kept))> {
        self.editors.get_key_value(self.selected.as_ref()?)
    }

    fn is_within(&self) -> bool {
        self.detail.is_some() || self.open_editor().is_some()
    }

    fn edit(&mut self, item: Item, subject: Subject) {
        self.editors.insert(item, (subject, Kept::default()));
    }

    fn show_item(&mut self, item: Item, context: &ComponentContext<Self>) {
        if !shared().saving.load(Ordering::Acquire) {
            if let Item::Machine(id) = item
                && shared().settings.lock().unwrap().selected_machine() != Some(id)
            {
                let _ = shared().change_settings(|settings| settings.set_selected_machine(id));
            }
            self.selected = Some(item);
            self.detail = None;
            self.follow_still(context);
        }
    }

    /// WinUI cannot mark an item selected while adding it.
    fn select(&mut self, id: Uuid, context: &ComponentContext<Self>) {
        let select = Message::Select(Some(tag(&Item::Machine(id))));
        self.selecting = Some(context.set_timeout(SELECT, select));
    }

    fn follow_state(&mut self, context: &ComponentContext<Self>) {
        self.listing = shared().manager.library();
        let order = shared().settings.lock().unwrap().machine_order();
        (self.listing.machines).sort_by_key(|view| {
            let id = view.machine.config.id;
            (order.iter().position(|&placed| placed == id)).unwrap_or(usize::MAX)
        });
        if let Some(alerts) = Some(shared().take_alerts()).filter(|alerts| !alerts.is_empty()) {
            self.alert = Some(alerts.join("\n\n"));
        }
        if let Some(id) = shared().take_selection() {
            self.select(id, context);
        }
        let items = self.items();
        if self
            .selected
            .as_ref()
            .is_none_or(|item| !matches!(item, Item::New | Item::Settings) && !items.contains(item))
        {
            let last = shared().settings.lock().unwrap().selected_machine();
            let last = last.map(Item::Machine).filter(|item| items.contains(item));
            self.selected = last.or_else(|| items.first().cloned()).or(Some(Item::New));
            self.detail = None;
        }
        self.editors
            .retain(|item, _| *item == Item::New || items.contains(item));
        self.follow_still(context);
        self.packages.follow(&self.listing.unavailable, context);
        let copying = self.listing.machines.iter().any(|view| {
            let operation = shared().operation(view.machine.config.id);
            operation.is_some_and(Operation::transfers)
        });
        self.copying = copying.then(|| context.set_timeout(PROGRESS, Message::State));
        if self.listing.notifications {
            for (tag, change) in shared().manager.take_notifications() {
                if let Some(note) = change {
                    let _ = notifications::show(
                        &tag,
                        note.machine,
                        &note.title,
                        &note.body,
                        self.listing
                            .machine(note.machine)
                            .map(|vm| vm.machine.config.name.as_str()),
                        context.completion(),
                    );
                } else {
                    let _ = notifications::withdraw(&tag);
                }
            }
        }
        let status = shared().agent_status();
        for start in &status.started {
            if !self.announced.insert(start.clone()) {
                continue;
            }
            if start.show {
                commands::connect(start.machine, context);
            } else if let Some(view) = self.listing.machine(start.machine) {
                let agent = agents::name(start.name.as_deref());
                let body = tr_f("StartedInBackground", &[("agent", &agent)]);
                let _ = notifications::show(
                    &start.pid.to_string(),
                    start.machine,
                    &view.machine.config.name,
                    &body,
                    None,
                    context.completion(),
                );
            }
        }
        self.announced
            .retain(|start| status.started.contains(start));
        if shared().presenting.swap(false, Ordering::AcqRel) && self.window != 0 {
            self.background = false;
            self.hide = None;
            window::cloak(self.window, false);
            window::activate(self.window);
        }
        if !self.background || !status.connected.is_empty() || shared().active() {
            self.leave = None;
        } else if self.leave.is_none() {
            self.leave = Some(context.set_timeout(IDLE, Message::Leave));
        }
    }

    fn watch_window(&mut self, window: usize, context: &ComponentContext<Self>) {
        media::supply(window);
        self.window = window;
        self.search.scale = window::scale(window);
        if self.background {
            window::cloak(window, true);
            let shown = Duration::from_millis(500);
            self.hide = Some(context.set_timeout(shown, Message::Hide));
        }
        let sender = context.sender();
        window::intercept(window as *mut std::ffi::c_void, move |event| match event {
            Event::Close => {
                let shared = shared();
                if shared.saving.load(Ordering::Acquire) {
                    false
                } else if shared.exiting.load(Ordering::Acquire) || !shared.active() {
                    shared.exiting.store(true, Ordering::Release);
                    shared.notify(false);
                    true
                } else {
                    let _ = sender.send(Message::ExitRequested);
                    false
                }
            }
            Event::EndSession => {
                let _ = shared().save_all();
                true
            }
            _ => false,
        });
    }

    fn exit(&mut self, result: ContentDialogResult, context: &ComponentContext<Self>) {
        self.asking_exit = false;
        let save = match result {
            ContentDialogResult::Primary => true,
            ContentDialogResult::Secondary => false,
            _ => return,
        };
        self.exiting = true;
        let _ = context.spawn_background(move |_| {
            let shared = shared();
            Message::Exited(if save {
                shared.save_all()
            } else {
                shared.shut_down_all()
            })
        });
    }
}

impl Component for Library {
    type Input = ();
    type Message = Message;

    fn create(_input: &(), context: &ComponentContext<Self>) -> Self {
        let pending = Pending::default();
        let watch = shared().watch(pending.notify(&context.completion(), Message::State), None);
        let _ = context.run_window(|window| Message::Window(window.as_raw() as usize));
        let held = Rc::<Cell<bool>>::default();
        let mut library = Self {
            listing: shared().manager.library(),
            selected: None,
            detail: None,
            logs_search: ElementRef::default(),
            selecting: None,
            still: Still::None,
            capture: None,
            copying: None,
            packages: packages::Packages::default(),
            window: 0,
            shortcuts: shortcuts(context.sender()),
            dragging: dragging(context.sender(), held.clone()),
            held,
            background: std::env::var_os("THUFUR_BACKGROUND").is_some(),
            hide: None,
            leave: None,
            resolving: None,
            capturing: false,
            search: search::Search::default(),
            dragged: None,
            editors: HashMap::new(),
            announced: HashSet::new(),
            pane_open: true,
            pane_toggled: false,
            mode: NavigationViewDisplayMode::Expanded,
            alert: None,
            deleting: None,
            confirming: None,
            asking_exit: false,
            exiting: false,
            pending,
            _watch: watch,
        };
        library.follow_state(context);
        library
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::State => {
                self.pending.taken();
                self.follow_state(context);
            }
            Message::Select(selected) => {
                let mut items = self.items().into_iter().chain([Item::New, Item::Settings]);
                if let Some(item) = items.find(|item| Some(tag(item)) == selected) {
                    self.show_item(item, context);
                }
            }
            Message::Perform(operation) => self.perform(operation, context),
            Message::Connect => self.connect(context),
            Message::OpenConsole(id) => {
                if self
                    .listing
                    .machine(id)
                    .is_some_and(|view| view.state.status.active())
                {
                    commands::connect(id, context);
                }
            }
            Message::New => self.show_item(Item::New, context),
            Message::Quick => self.choose_installer(context),
            Message::Custom => self.edit(Item::New, Subject::Custom),
            Message::Installer(path) => {
                if let Some(path) = path {
                    let _ = context.spawn_background(move |_| {
                        let selection = inspect(vec![path.clone()], Vec::new(), Vec::new());
                        Message::Inspected(path, selection)
                    });
                }
            }
            Message::Inspected(path, Ok(selection)) => {
                self.edit(Item::New, Subject::Quick(path, selection));
            }
            Message::Inspected(_, Err(error)) => self.alert = Some(error),
            Message::Edit => {
                if let Some(Item::Machine(id)) = self.selected {
                    self.edit(Item::Machine(id), Subject::Machine(id));
                }
            }
            Message::Closed(item) => {
                self.editors.remove(&item);
            }
            Message::Open => self.open(context),
            Message::Navigate(detail) => self.detail = detail,
            Message::Licenses => match std::fs::read_to_string(&shared().notices) {
                Ok(text) => self.detail = Some(Detail::Licenses(text.into())),
                Err(error) => self.alert = Some(error.to_string()),
            },
            Message::MoveTo => self.choose_destination(context),
            Message::MoveInto(id, destination) => {
                if destination.is_some() {
                    shared().move_to(id, destination);
                }
            }
            Message::CancelCopy(id) => shared().cancel(id),
            Message::Show => self.show(),
            Message::TryAgain => self.reload(false, context),
            Message::Remove => self.reload(true, context),
            Message::Nothing => {}
            Message::Search(text) => self.look_for(text),
            Message::Suggested(name) => self.show_named(name, context),
            Message::Submit => self.submit(context),
            Message::Grab(id, at) => self.grab(id, at),
            Message::Drag(to) => self.drag(to),
            Message::Move(steps) => self.step(steps),
            Message::FocusSearch if matches!(self.detail, Some(Detail::Logs)) => {
                let _ = self.logs_search.request_focus();
            }
            Message::FocusSearch => self.search.focus(),
            Message::PhysicalResolution(physical) => {
                let change = |settings: &mut Settings| settings.set_physical_resolution(physical);
                if let Err(error) = shared().change_settings(change) {
                    self.alert = Some(error);
                }
            }
            Message::ChooseLocation => {
                let _ = context.run_window(|window| {
                    crate::pick::folder(window.as_raw(), tr("MachineLocation"))
                        .map_or(Message::Nothing, |path| Message::SetLocation(Some(path)))
                });
            }
            Message::SetLocation(path) => {
                let path = shared().manager.default_location(path);
                if let Err(error) =
                    path.and_then(|path| shared().change_settings(|s| s.set_default_location(path)))
                {
                    self.alert = Some(error);
                }
            }
            Message::AgentAccess(index) => {
                let access = index.and_then(|index| settings::ACCESS.get(index));
                if let Some(Err(error)) = access.map(|access| shared().set_agent_access(*access)) {
                    self.alert = Some(error);
                }
            }
            Message::CopyPrompt => clipboard::copy(&settings::setup_prompt()),
            Message::Disconnect(id) => shared().disconnect_agent(id),
            Message::PaneOpen(open) => self.pane_open = open,
            Message::TogglePane => {
                self.pane_toggled = true;
                self.pane_open = !self.pane_open;
            }
            Message::DisplayMode(mode) => {
                self.mode = mode;
                self.pane_toggled = false;
            }
            Message::Hide => {
                window::hide(self.window);
                window::cloak(self.window, false);
            }
            Message::Leave => {
                self.leave = None;
                if self.background {
                    shared().exiting.store(true, Ordering::Release);
                    shared().notify(false);
                    let _ = context.close_window();
                }
            }
            Message::Capture => self.take_still(context),
            Message::Captured(id, preview) => self.captured(id, preview, context),
            Message::Window(window) => self.watch_window(window, context),
            Message::Picked(path) => {
                if let Some(path) = path {
                    open(path, None, context);
                }
            }
            Message::Dropped(paths) => self.dropped(paths, context),
            Message::Conflict(path) => self.resolving = Some(path),
            Message::Resolved(result) => self.resolve(result, context),
            Message::CheckPackages => {
                self.packages.check();
                self.follow_state(context);
            }
            Message::Opened(answer) => {
                match answer {
                    Ok(Some(id)) => self.select(id, context),
                    Ok(None) => {}
                    Err(error) => self.alert = Some(error),
                }
                self.follow_state(context);
            }
            Message::Done(answer) => {
                if let Err(error) = answer {
                    self.alert = Some(error);
                }
                self.follow_state(context);
            }
            Message::DeleteClosed(result) => {
                if let Some(id) = self.deleting.take()
                    && result == ContentDialogResult::Primary
                {
                    shared().perform(Operation::Delete, id);
                }
            }
            Message::Confirmed(result) => {
                if let Some((id, operation)) = self.confirming.take()
                    && result == ContentDialogResult::Primary
                {
                    shared().perform(operation, id);
                }
            }
            Message::AlertClosed => self.alert = None,
            Message::Dismiss(id) => shared().dismiss(id),
            Message::RestoreUsb(id) => {
                let _ = context.spawn_background(move |_| Message::Done(crate::usb::restore(id)));
            }
            Message::ExitRequested => self.asking_exit = !self.exiting,
            Message::ExitClosed(result) => self.exit(result, context),
            Message::Exited(Ok(())) => {
                shared().exiting.store(true, Ordering::Release);
                shared().notify(false);
                let _ = context.close_window();
            }
            Message::Exited(Err(error)) => {
                self.exiting = false;
                self.alert = Some(error);
            }
        }
    }

    fn view(&self, _input: &(), context: &mut ViewContext<Self>) -> View {
        context.window_visuals(
            WindowVisuals::new()
                .backdrop(window::backdrop())
                .client_size(1100.0, 720.0)
                .constraints(WindowConstraints {
                    min_width: Some(400.0),
                    min_height: Some(360.0),
                    ..WindowConstraints::default()
                }),
        );
        let content = Border::new()
            .drop_policy(DragDropPolicy::new().storage_items(
                DragDropAction::new(DragDropOperation::Link).caption(tr("CommandOpen")),
            ))
            .on_drop(context.callback(|data: DroppedData| match data {
                DroppedData::StorageItems(items) => {
                    Message::Dropped(items.into_iter().map(|item| item.path.into()).collect())
                }
                _ => Message::Nothing,
            }))
            .content(Grid::new().children((self.navigation(context), self.dialogs(context))));
        let back = match (&self.selected, &self.detail) {
            (Some(item), None) => Message::Closed(item.clone()),
            (_, Some(Detail::PrivacyPolicy | Detail::Licenses(_))) => {
                Message::Navigate(Some(Detail::About))
            }
            _ => Message::Navigate(None),
        };
        let title_bar = layout::title_bar(context, tr("AppName").to_owned())
            .preferred_height(WindowTitleBarHeight::Tall)
            .is_back_button_visible(self.is_within())
            .is_back_button_enabled(!shared().saving.load(Ordering::Acquire))
            .on_back_requested(context.message(back))
            .is_pane_toggle_button_visible(self.mode != NavigationViewDisplayMode::Expanded)
            .on_pane_toggle_requested(context.message(Message::TogglePane))
            .content(self.search_box(context));
        Border::new()
            .on_pointer_moved(self.dragging.clone())
            .on_preview_key_down(self.shortcuts.clone())
            .content(layout::window_frame(title_bar, content))
            .into()
    }
}
