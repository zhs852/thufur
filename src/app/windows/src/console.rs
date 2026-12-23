mod bar;
mod capture;
mod devices;
mod display;
mod drag;
mod drop;
mod folders;
mod input;
mod launcher;
mod now_playing;
mod seamless;
mod ves;

use crate::{
    app::{Pending, Watch, shared},
    dialog::{self, paragraph},
    i18n::{tr, tr_f},
    layout::{self, centered},
    model::{self, Operation},
    screen, sdk, sharing,
    window::{self, Event},
};
use devices::Peripherals;
use display::Signal;
use input::Input;
use launcher::Launcher;
use seamless::Seamless;
use std::{path::PathBuf, rc::Rc, sync::atomic::Ordering, time::Duration};
use thufur_manager::{
    MachineView, Request, config::sharing::Config as Sharing, session::Status, ves::Control,
};
use uuid::Uuid;
use windows_canvas::{Canvas, Invalidator};
use windows_reactor::*;

const SETTLE: Duration = Duration::from_millis(300);
/// How long a full-screen console says how to release the pointer.
const HINT: Duration = Duration::from_secs(4);

const SECURE_ATTENTION: [u8; 3] = [0xe0, 0xe2, 0x4c];

#[derive(Clone)]
pub enum Message {
    Frames,
    State,
    Resized,
    Settled,
    Perform(Operation),
    SecureAttention,
    Disconnect(Uuid),
    Nothing,
    Window(usize),
    Answered(ContentDialogResult),
    Failed(String),
    Held(bool),
    HintOver,
    Reveal(bool),
    FullScreen,
    Seamless,
    Search(String),
    Launch(u32),
    /// The drives' answer, or nothing when they could not be asked.
    Drives(Option<Peripherals>),
    Refresh,
    Menu(String),
    Insert(String, PathBuf),
    Folders(folders::Edit),
    Share(sharing::Kind),
    Shared(Vec<PathBuf>),
    Dark,
    Dismiss,
    Usb(u64),
    UsbFailed(String),
    Press(thufur_manager::ves::Button),
    Sense(ves::Sense),
    ResetSensors,
}

/// What the console asks or says over its screen.
enum Question {
    Confirm(Operation),
    Alert(String),
    InstallTools,
    Folders(Sharing),
}

/// Made once, so that each view passes the same callbacks and WinUI keeps
/// its handlers.
struct Handlers {
    key_down: RoutedCallback<KeyEventInfo>,
    key_up: RoutedCallback<KeyEventInfo>,
    pointer: RoutedCallback<PointerEventInfo>,
    entered: RoutedCallback<PointerEventInfo>,
    exited: RoutedCallback<PointerEventInfo>,
}

impl Handlers {
    fn new(input: &Rc<Input>) -> Self {
        let key = |down: bool| {
            let input = Rc::clone(input);
            RoutedCallback::new(move |info: KeyEventInfo| {
                input.key(&info, down);
                true
            })
        };
        let crossed = |inside: bool| {
            let input = Rc::clone(input);
            RoutedCallback::new(move |_: PointerEventInfo| {
                input.enter(inside);
                true
            })
        };
        let pointed = Rc::clone(input);
        Self {
            key_down: key(true),
            key_up: key(false),
            pointer: RoutedCallback::new(move |info: PointerEventInfo| {
                pointed.pointer(&info);
                true
            }),
            entered: crossed(true),
            exited: crossed(false),
        }
    }
}

pub struct Console {
    id: Uuid,
    view: Option<MachineView>,
    screen: screen::Shared,
    invalidator: Invalidator,
    border: ElementRef<Border>,
    shown: u64,
    state_pending: Pending,
    frames_pending: Pending,
    settle: Option<ComponentTimer>,
    /// Whether the machine takes the display's size, and has been told the
    /// one it keeps when it does not follow the window.
    ready: bool,
    sized: bool,
    /// The signal, with the resets and the sleep that start its grace anew.
    signal: (Signal, u64, bool),
    dark: bool,
    grace: Option<ComponentTimer>,
    input: Rc<Input>,
    seamless: Rc<Seamless>,
    launcher: Launcher,
    /// The artwork of the guest's player with the state's number for it.
    artwork: (u64, Option<EncodedImage>),
    handlers: Rc<Handlers>,
    question: Option<Question>,
    physical: bool,
    window: usize,
    full_screen: bool,
    revealed: bool,
    hint: Option<ComponentTimer>,
    drives: Option<Peripherals>,
    asking: bool,
    usb_failures: usize,
    sensors: ves::Sensors,
    _watch: Watch,
}

impl Console {
    fn read_state(&mut self) {
        self.view = shared().view(self.id);
        if !self
            .view
            .as_ref()
            .is_some_and(|view| view.state.status.active())
        {
            self.screen.borrow_mut().snapshot = None;
            self.shown = 0;
            self.drives = None;
        }
        if let Some(view) = &self.view {
            self.input
                .follow(&view.state, shared().agent(self.id).is_some());
        }
    }

    fn follow_state(&mut self, context: &ComponentContext<Self>) {
        self.state_pending.taken();
        if shared().exiting.load(Ordering::Acquire) {
            let _ = context.close_window();
            return;
        }
        self.read_state();
        self.follow_signal(context);
        let status = self.view.as_ref().map(|view| view.state.status);
        let ready = matches!(status, Some(Status::Running | Status::Paused));
        if std::mem::replace(&mut self.ready, ready) != ready {
            self.sized = false;
            self.settle = ready.then(|| context.set_timeout(SETTLE, Message::Settled));
        }
        if self.drives.is_none() {
            self.refresh(context);
        }
        if let Some(view) = &self.view
            && self.artwork.0 != view.state.artwork
        {
            let artwork = shared().manager.artwork(self.id).map(EncodedImage::new);
            self.artwork = (view.state.artwork, artwork);
        }
        match &self.view {
            Some(view) if ready && view.state.seamless => {
                self.launcher.follow(view);
                self.seamless.follow_tray(view.state.tray);
            }
            _ => self.set_seamless(false, context),
        }
        if self.full_screen && !self.view.as_ref().is_some_and(|v| v.state.status.active()) {
            self.set_full_screen(false);
        }
        let physical = shared().settings.lock().unwrap().physical_resolution();
        if physical != self.physical {
            self.physical = physical;
            self.sized = false;
            self.settle = Some(context.set_timeout(SETTLE, Message::Settled));
        }
    }

    fn watch_window(&mut self, window: usize, context: &ComponentContext<Self>) {
        self.window = window;
        shared().set_console(self.id, Some(Some(window)));
        self.input.set_window(window);
        let (input, seamless) = (Rc::clone(&self.input), Rc::clone(&self.seamless));
        window::intercept(window as *mut _, move |event| match event {
            Event::Close => true,
            Event::Active(active) => {
                if !seamless.shows() {
                    input.activate(window, active);
                }
                false
            }
            Event::Mouse(motion) => {
                input.mouse(motion);
                false
            }
            Event::CallBack => {
                input.drag_out();
                false
            }
            Event::EndSession => false,
        });
        self.input.activate(window, window::is_active(window));
        drop::accept_on_screen(self.id, window::content(window), Rc::clone(&self.screen));
        self.refresh(context);
    }

    fn answered(&mut self, result: ContentDialogResult, context: &ComponentContext<Self>) {
        let question = self.question.take();
        if result != ContentDialogResult::Primary {
            return;
        }
        match question {
            Some(Question::Confirm(operation)) => shared().perform(operation, self.id),
            Some(Question::InstallTools) => self.insert_tools(context),
            Some(Question::Folders(config)) => {
                let id = self.id;
                let _ = context.spawn_background(move |_| {
                    let answer = shared().manager.request(Request::Sharing { id, config });
                    // The manager announces no change of configuration.
                    shared().notify(false);
                    answer.map_or_else(Message::Failed, |_| Message::Nothing)
                });
            }
            Some(Question::Alert(_)) | None => {}
        }
    }

    fn sense(&self, controls: Vec<Control>, context: &ComponentContext<Self>) {
        let id = self.id;
        let _ = context.spawn_background(move |_| {
            let sent = (controls.into_iter()).try_for_each(|control| {
                shared()
                    .manager
                    .request(Request::Ves { id, control })
                    .map(drop)
            });
            sent.map_or_else(Message::Failed, |()| Message::Nothing)
        });
    }

    fn set_full_screen(&mut self, on: bool) {
        if sdk::full_screen(self.window, on).is_ok() {
            self.full_screen = on;
            self.revealed = false;
        }
    }

    /// Shows the guest's windows as this PC's, or the guest whole again.
    fn set_seamless(&mut self, on: bool, context: &ComponentContext<Self>) {
        if on == self.seamless.on() {
            return;
        }
        if on {
            if self.full_screen {
                self.set_full_screen(false);
            }
            if let Some(view) = &self.view {
                self.seamless.start(view, self.window);
            }
        } else {
            self.seamless.stop();
            self.sized = false;
            self.settle = Some(context.set_timeout(SETTLE, Message::Settled));
        }
        self.follow_seamless();
    }

    fn follow_seamless(&mut self) {
        let shown = self.seamless.shows();
        self.seamless.follow();
        let shows = self.seamless.shows();
        if shows != shown {
            // The launcher's input is this PC's own.
            let active = !shows && window::is_active(self.window);
            self.input.enter(false);
            self.input.activate(self.window, active);
            self.launcher.search.clear();
            // The picture takes the focus as it comes back.
            self.shown = 0;
        }
    }

    fn secure_attention(&self) {
        for down in [true, false] {
            for usage in SECURE_ATTENTION {
                send(Request::Key {
                    id: self.id,
                    usage,
                    down,
                });
            }
        }
    }

    fn perform(&mut self, operation: Operation) {
        if model::confirmation(operation).is_some() {
            self.question = Some(Question::Confirm(operation));
        } else {
            shared().perform(operation, self.id);
        }
    }

    fn picture(&self, view: &MachineView, context: &ViewContext<Self>) -> View {
        let screen = Rc::clone(&self.screen);
        let sender = context.sender();
        let canvas = Canvas::invalidated(&self.invalidator, move |draw| {
            if screen.borrow_mut().draw(draw)? {
                let _ = sender.send(Message::Resized);
            }
            Ok(())
        });
        let handlers = &self.handlers;
        Border::new()
            .element_ref(&self.border)
            .background(Color::rgb(0, 0, 0))
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .focus_on_pointer_release(true)
            .capture_pointer_on_press(true)
            .on_preview_key_down(handlers.key_down.clone())
            .on_key_up(handlers.key_up.clone())
            .on_pointer_moved(handlers.pointer.clone())
            .on_pointer_pressed(handlers.pointer.clone())
            .on_pointer_released(handlers.pointer.clone())
            .on_pointer_entered(handlers.entered.clone())
            .on_pointer_exited(handlers.exited.clone())
            .content(
                Grid::new().keyed_children(
                    [keyed("canvas", canvas)]
                        .into_iter()
                        .chain(self.notices(view)),
                ),
            )
            .into()
    }

    fn placeholder(&self, view: Option<&MachineView>, context: &ViewContext<Self>) -> View {
        let Some(view) = view else {
            return centered(TextBlock::new().text(tr("ConsoleMachineGone")));
        };
        let name = &view.machine.config.name;
        let (text, button) = match view.state.status {
            Status::Saved => (tr_f("ConsoleSaved", &[("name", name)]), tr("CommandStart")),
            Status::Paused => (
                tr_f("ConsolePaused", &[("name", name)]),
                tr("CommandResume"),
            ),
            _ => (tr_f("ConsoleOff", &[("name", name)]), tr("CommandStart")),
        };
        let starting = Operation::starting(view.state.status);
        StackPanel::new()
            .spacing(16.0)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(text)
                    .text_wrapping(TextWrapping::Wrap)
                    .text_alignment(TextAlignment::Center)
                    .max_width(480.0),
                Button::new()
                    .content(button)
                    .style(ButtonStyle::Accent)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .is_enabled(starting.is_some_and(|operation| shared().can(operation, view)))
                    .on_click(context.message(starting.map_or(Message::Nothing, Message::Perform))),
            ))
            .into()
    }

    fn dialog(&self, context: &ViewContext<Self>) -> ContentDialog {
        let open = ContentDialog::new().is_open(true);
        let dialog = match &self.question {
            None => ContentDialog::new().is_open(false),
            Some(Question::Confirm(operation)) => dialog::confirmation(Some(*operation)),
            Some(Question::Alert(text)) => open
                .title(tr("AppName"))
                .content(paragraph(text))
                .close_button_text(tr("Ok")),
            Some(Question::InstallTools) => open
                .title(tr_f("InstallToolsTitle", &[]))
                .content(paragraph(&tr_f("InstallToolsText", &[])))
                .primary_button_text(tr("Install"))
                .close_button_text(tr("Cancel"))
                .default_button(ContentDialogButton::Primary),
            Some(Question::Folders(config)) => folders::dialog(open, config, context),
        };
        dialog.on_closed(context.callback(Message::Answered))
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.seamless.stop();
        send(Request::HostPointer {
            id: self.id,
            on: false,
        });
        shared().set_console(self.id, None);
    }
}

fn send(request: Request) {
    let _ = shared().manager.request(request);
}

impl Component for Console {
    type Input = Uuid;
    type Message = Message;

    fn create(id: &Uuid, context: &ComponentContext<Self>) -> Self {
        let id = *id;
        let (state_pending, frames_pending) = (Pending::default(), Pending::default());
        let completion = context.completion();
        let watch = shared().watch(
            state_pending.notify(&completion, Message::State),
            Some(frames_pending.notify(&completion, Message::Frames)),
        );
        shared().set_console(id, Some(None));
        let _ = context.run_window(|window| Message::Window(window.as_raw() as usize));
        let screen = screen::Shared::default();
        let input = Input::new(id, Rc::clone(&screen), context.sender());
        let handlers = Rc::new(Handlers::new(&input));
        let seamless = Seamless::new(id, Rc::clone(&input), Rc::clone(&screen));
        let mut console = Self {
            id,
            view: None,
            screen,
            invalidator: Invalidator::new(),
            border: ElementRef::new(),
            shown: 0,
            state_pending,
            frames_pending,
            settle: None,
            ready: false,
            sized: false,
            signal: Default::default(),
            dark: false,
            grace: None,
            physical: shared().settings.lock().unwrap().physical_resolution(),
            input,
            seamless,
            launcher: Launcher::default(),
            artwork: (0, None),
            handlers,
            question: None,
            window: 0,
            full_screen: false,
            revealed: false,
            hint: None,
            drives: None,
            asking: false,
            usb_failures: 0,
            sensors: ves::Sensors::default(),
            _watch: watch,
        };
        console.read_state();
        console
    }

    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Frames => {
                self.frames_pending.taken();
                if let Some(snapshot) = shared().manager.frame(self.id, self.shown) {
                    if self.shown == 0 {
                        let _ = self.border.request_focus();
                    }
                    self.shown = snapshot.sequence;
                    self.screen.borrow_mut().snapshot = Some(snapshot);
                    self.invalidator.invalidate();
                    self.input.follow_cursor();
                    self.follow_signal(context);
                }
                if self.seamless.on() {
                    self.follow_seamless();
                }
            }
            Message::State => self.follow_state(context),
            Message::Window(window) => self.watch_window(window, context),
            Message::Resized => self.settle = Some(context.set_timeout(SETTLE, Message::Settled)),
            Message::Settled => {
                self.settle = None;
                self.send_size();
            }
            Message::Perform(operation) => self.perform(operation),
            Message::SecureAttention => self.secure_attention(),
            Message::Disconnect(agent) => shared().disconnect_agent(agent),
            Message::Nothing => {}
            Message::Answered(result) => self.answered(result, context),
            Message::Failed(error) => {
                self.question = Some(Question::Alert(error));
                self.refresh(context);
            }
            Message::Held(held) => {
                self.hint = held.then(|| context.set_timeout(HINT, Message::HintOver));
            }
            Message::HintOver => self.hint = None,
            Message::Reveal(revealed) => self.revealed = revealed,
            Message::FullScreen => self.set_full_screen(!self.full_screen),
            Message::Seamless => self.set_seamless(!self.seamless.on(), context),
            Message::Search(search) => self.launcher.search = search,
            Message::Launch(application) => {
                self.launcher.search.clear();
                self.seamless.launch(application);
            }
            Message::Drives(drives) => {
                self.asking = false;
                if drives.is_some() {
                    self.drives = drives;
                }
            }
            Message::Refresh => self.refresh(context),
            Message::Menu(key) => self.chosen(&key, context),
            Message::Insert(device, image) => self.change_media(device, Some(image), context),
            Message::Folders(edit) => {
                if let Some(Question::Folders(config)) = &mut self.question {
                    folders::edit(config, edit);
                }
            }
            Message::Dark => {
                self.grace = None;
                self.dark = true;
            }
            Message::Dismiss => shared().dismiss(self.id),
            Message::Share(kind) => {
                let _ = context.run_window(move |window| Message::Shared(kind.pick(window)));
            }
            Message::Shared(items) => {
                if let Some(Question::Folders(config)) = &mut self.question {
                    sharing::share(&mut config.entries, items);
                }
            }
            Message::Usb(device) => {
                let request = (self.view.as_ref()).and_then(|v| devices::toggle_usb(v, device));
                if let Some(request) = request {
                    let _ = context.spawn_background(move |_| {
                        let answer = shared().manager.request(request);
                        answer.map_or_else(Message::UsbFailed, |_| Message::Nothing)
                    });
                }
            }
            Message::UsbFailed(error) => {
                self.usb_failures += 1;
                self.question = Some(Question::Alert(error));
            }
            Message::Press(button) => self.sense(vec![Control::Button { button }], context),
            Message::Sense(sense) => {
                let control = self.sensors.sense(sense);
                self.sense(vec![control], context);
            }
            Message::ResetSensors => {
                self.sensors = ves::Sensors::default();
                self.sense(self.sensors.all(), context);
            }
        }
        let alone = self.full_screen && !self.revealed && self.question.is_none();
        self.input.capture(alone);
    }

    fn view(&self, _id: &Uuid, context: &mut ViewContext<Self>) -> View {
        context.window_visuals(WindowVisuals::new().backdrop(SystemBackdrop::Mica));
        let view = self.view.as_ref();
        let name = view.map_or(tr("AppName"), |view| view.machine.config.name.as_str());
        let active = view.is_some_and(|view| view.state.status.active());
        let screen: View = if self.seamless.shows() {
            self.launcher.view(context)
        } else if let Some(view) = view.filter(|_| active) {
            self.picture(view, context)
        } else {
            self.placeholder(view, context)
        };
        let commands = Grid::new()
            .columns([GridLength::STAR, GridLength::Auto])
            .margin(Thickness::new(8.0, 4.0, 8.0, 4.0))
            .children((
                self.toolbar(view, context),
                self.end(context).grid_column(1),
            ));
        let hint = tr("ReleasePointerHint");
        let outdated = view
            .is_some_and(|view| view.state.status == Status::Running && view.tools_need_update());
        let subtitle = if self.input.holding() {
            hint.to_owned()
        } else if outdated {
            tr_f("ToolsOutdated", &[])
        } else {
            String::new()
        };
        let title = layout::title_bar(context, tr_f("ConsoleTitle", &[("name", name)]))
            .subtitle(subtitle)
            .max_height(if self.full_screen { 0.0 } else { f64::INFINITY });
        // In full screen the bar comes down over the screen, which keeps its
        // place among the children so that its canvas stays.
        let first = if self.full_screen { 0 } else { 2 };
        let mut children = vec![
            keyed("title", title),
            keyed(
                "screen",
                Border::new()
                    .grid_row(first)
                    .grid_row_span(3 - first)
                    .content(screen),
            ),
        ];
        if let Some(failure) = view.and_then(|view| shared().failure(view)) {
            let failure = InfoBar::new()
                .title(tr("ErrorTitle"))
                .message(failure)
                .severity(InfoBarSeverity::Error)
                .is_open(true)
                .on_closed(context.message(Message::Dismiss));
            children.push(keyed(
                "failure",
                Border::new()
                    .grid_row(first)
                    .grid_row_span(3 - first)
                    .vertical_alignment(VerticalAlignment::Top)
                    .margin(Thickness::uniform(8.0))
                    .content(failure),
            ));
        }
        if !self.full_screen || self.revealed {
            let bar = Border::new().content(commands);
            children.push(keyed(
                "bar",
                if self.full_screen {
                    bar.grid_row_span(3)
                        .vertical_alignment(VerticalAlignment::Top)
                        .background(ThemeBrush::SolidBackground)
                } else {
                    bar.grid_row(1)
                },
            ));
        }
        if self.full_screen && self.hint.is_some() {
            let hint = Border::new()
                .grid_row_span(3)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Top)
                .margin(Thickness::uniform(24.0))
                .padding(Thickness::new(16.0, 8.0, 16.0, 8.0))
                .corner_radius(CornerRadius::uniform(4.0))
                .background(ThemeBrush::SolidBackground)
                .content(TextBlock::new().text(hint));
            children.push(keyed("hint", hint));
        }
        let dialog = Border::new().content_dialog(self.dialog(context));
        children.push(keyed("dialog", dialog));
        Grid::new()
            .rows([GridLength::Auto, GridLength::Auto, GridLength::STAR])
            .keyed_children(children)
            .into()
    }
}
