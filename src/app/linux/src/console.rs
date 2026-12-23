//! A machine's console: its picture, which offers the guest the window's
//! size, the keyboard, pointer and wheel as the guest's, and its removable
//! drives.
mod agent;
mod drag_out;
mod files;
mod folders;
mod hold;
mod lock;
mod media;
mod notice;
mod now_playing;
mod seamless;
mod sensors;
mod sizes;
mod takeover;
mod tools;
mod usb;
mod ves;

use crate::{
    actions,
    app::App,
    i18n::gettext,
    keys,
    screen::{Cursor, Screen},
    settings::Settings,
};
use adw::prelude::*;
use agent::AgentButton;
use drag_out::DragOut;
use folders::Folders;
use gtk::{gdk, gio, glib};
use hold::Hold;
use media::Media;
use notice::Notices;
use now_playing::NowPlaying;
use seamless::Seamless;
use sizes::Sizes;
use std::{
    cell::Cell,
    rc::{Rc, Weak},
    sync::Arc,
};
use takeover::Takeover;
use thufur_manager::{DETENT, MachineView, Manager, Request, session::Status};
use tools::Tools;
use usb::Usb;
use uuid::Uuid;
use ves::Ves;

pub struct Console {
    app: Weak<App>,
    window: adw::ApplicationWindow,
    title: adw::WindowTitle,
    more: gtk::MenuButton,
    now_playing: Rc<NowPlaying>,
    agent: Rc<AgentButton>,
    media: Rc<Media>,
    folders: Rc<Folders>,
    usb: Rc<Usb>,
    tools: Rc<Tools>,
    ves: Ves,
    hold: Rc<Hold>,
    takeover: Rc<Takeover>,
    sizes: Rc<Sizes>,
    notices: Rc<Notices>,
    seamless: Rc<Seamless>,
    seamless_action: gio::SimpleAction,
    toasts: adw::ToastOverlay,
    /// The picture, or in seamless mode the guest's launcher.
    pages: gtk::Stack,
    screen: Screen,
    id: Uuid,
    shown: Cell<u64>,
}

/// How near the top edge the pointer brings back a full-screen console's
/// header bar, and how far below it the bar hides again, in points.
const REVEAL: f64 = 2.0;
const CONCEAL: f64 = 96.0;

/// What the pointer holds, as the manager numbers its buttons: left 1,
/// middle 2 and right 4.
#[derive(Default)]
struct Pointing {
    buttons: Cell<u8>,
    position: Cell<(u16, u16)>,
}

impl Console {
    pub fn new(app: &Rc<App>, view: &MachineView) -> Self {
        let id = view.machine.config.id;
        let screen = Screen::new();
        let title = adw::WindowTitle::new(&view.machine.config.name, "");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .build();
        header.pack_end(&more);
        let manager = Arc::clone(&app.manager);
        // Input only joins the session's queue, so it goes at once.
        let send = move |request: Request| {
            let _ = manager.request(request);
        };
        let now_playing = NowPlaying::new(Rc::new(send.clone()), id);
        header.pack_end(&now_playing.button);
        let agent = AgentButton::new(app, id);
        header.pack_end(&agent.button);
        let content = adw::ToolbarView::new();
        content.add_top_bar(&header);
        let toasts = adw::ToastOverlay::new();
        let notices = Notices::new(&screen);
        let pages = gtk::Stack::new();
        pages.add_child(&notices.overlay);
        toasts.set_child(Some(&pages));
        content.set_content(Some(&toasts));
        let window = adw::ApplicationWindow::builder()
            .application(&app.application)
            .title(&view.machine.config.name)
            .default_width(1024)
            .default_height(800)
            .content(&content)
            .build();
        let full_screen = gio::SimpleAction::new_stateful("fullscreen", None, &false.to_variant());
        full_screen.connect_change_state({
            let window = window.downgrade();
            move |_, state| {
                if let (Some(window), Some(on)) =
                    (window.upgrade(), state.and_then(bool::from_variant))
                {
                    window.set_fullscreened(on);
                }
            }
        });
        let view_actions = gio::SimpleActionGroup::new();
        view_actions.add_action(&full_screen);
        let seamless_action =
            gio::SimpleAction::new_stateful("seamless", None, &false.to_variant());
        seamless_action.connect_change_state({
            let app = Rc::downgrade(app);
            move |_, state| {
                if let (Some(app), Some(on)) = (app.upgrade(), state.and_then(bool::from_variant)) {
                    app.set_seamless(id, on);
                }
            }
        });
        view_actions.add_action(&seamless_action);
        window.insert_action_group("console", Some(&view_actions));
        // Every key goes to the guest, so full screen keeps its header bar
        // within the pointer's reach: over the picture, which keeps its size.
        window.connect_fullscreened_notify({
            let content = content.downgrade();
            move |window| {
                let Some(content) = content.upgrade() else {
                    return;
                };
                let on = window.is_fullscreen();
                full_screen.set_state(&on.to_variant());
                if on {
                    content.add_css_class("over-picture");
                } else {
                    content.remove_css_class("over-picture");
                }
                content.set_extend_content_to_top_edge(on);
                content.set_reveal_top_bars(!on);
            }
        });
        let edge = gtk::EventControllerMotion::new();
        edge.connect_motion({
            let (window, content) = (window.downgrade(), content.downgrade());
            let menus = [&more, &now_playing.button, &agent.button].map(|menu| menu.downgrade());
            move |_, _, y| {
                let (Some(window), Some(content)) = (window.upgrade(), content.upgrade()) else {
                    return;
                };
                if !window.is_fullscreen() {
                    return;
                }
                if y <= REVEAL {
                    content.set_reveal_top_bars(true);
                } else if y > CONCEAL
                    && !(menus.iter().filter_map(|menu| menu.upgrade()))
                        .any(|menu| menu.is_active())
                {
                    content.set_reveal_top_bars(false);
                }
            }
        });
        content.add_controller(edge);
        files::accept(app, id, &screen, {
            let screen = screen.downgrade();
            move |x, y| screen.upgrade()?.head_position(x, y)
        });
        let media = Media::new(app, id, &window);
        window.insert_action_group("media", Some(&media.group));
        let folders = Folders::new(app, id, &window);
        window.insert_action_group("folders", Some(&folders.group));
        let usb = Usb::new(app, id, &window);
        window.insert_action_group("usb", Some(&usb.group));
        let ves = Ves::new(app, id, &window);
        window.insert_action_group("ves", Some(&ves.group));
        let tools = Tools::new(app, &window, &media);
        window.insert_action_group("tools", Some(&tools.group));
        media.shown_changed.replace(Some(Box::new({
            let (tools, app) = (Rc::downgrade(&tools), Rc::downgrade(app));
            move || {
                if let (Some(tools), Some(app)) = (tools.upgrade(), app.upgrade())
                    && let Some(view) = app.view(id)
                {
                    tools.follow(&app, &view);
                }
            }
        })));
        more.connect_active_notify({
            let media = Rc::downgrade(&media);
            move |more| {
                if more.is_active()
                    && let Some(media) = media.upgrade()
                {
                    media.refresh();
                }
            }
        });
        let pointing = Rc::new(Pointing::default());
        let hold = Hold::new(
            &screen,
            &window,
            Rc::new(send.clone()),
            id,
            Rc::clone(&pointing),
        );
        let seamless = Seamless::new(
            app,
            view,
            &window,
            Rc::new(send.clone()),
            Rc::clone(&pointing),
        );
        pages.add_child(&seamless.launcher.page);
        let takeover = Takeover::new(&screen, &hold, Rc::new(send.clone()), id);
        hold.on_change({
            let (window, title, toasts) =
                (window.downgrade(), title.downgrade(), toasts.downgrade());
            let app = Rc::downgrade(app);
            let screen = screen.downgrade();
            move |holding| {
                if let Some(screen) = screen.upgrade() {
                    screen.show_cursor(if holding {
                        Cursor::Hidden
                    } else {
                        Cursor::Guest
                    });
                }
                let (Some(window), Some(title), Some(toasts), Some(app)) = (
                    window.upgrade(),
                    title.upgrade(),
                    toasts.upgrade(),
                    app.upgrade(),
                ) else {
                    return;
                };
                let hint = gettext("Press Ctrl+Alt+R to release the pointer");
                if holding {
                    title.set_subtitle(hint);
                    // Full screen shows no title bar.
                    if window.is_fullscreen() {
                        toasts.add_toast(adw::Toast::new(hint));
                    }
                } else if let Some(view) = app.view(id) {
                    title.set_subtitle(&subtitle(&app, &view));
                }
            }
        });
        let sizes = Sizes::new(app, view, &screen);
        let console = Self {
            app: Rc::downgrade(app),
            window,
            title,
            more,
            now_playing,
            agent,
            media,
            folders,
            usb,
            tools,
            ves,
            hold,
            takeover,
            sizes,
            notices,
            seamless,
            seamless_action,
            toasts,
            pages,
            screen,
            id,
            shown: Cell::new(0),
        };
        console.keyboard(send.clone());
        console.pointer(send.clone(), pointing);
        console.follow_settings(&app.settings.borrow());
        console.window.connect_is_active_notify({
            let (send, hold) = (send.clone(), Rc::downgrade(&console.hold));
            let takeover = Rc::downgrade(&console.takeover);
            let (seamless, screen) = (Rc::downgrade(&console.seamless), console.screen.clone());
            move |window| {
                let focused = window.is_active();
                // The launcher is the host's own.
                if !screen.is_mapped() {
                    if let Some(seamless) = seamless.upgrade().filter(|_| !focused) {
                        seamless.dismiss_tray();
                    }
                    return;
                }
                if !focused {
                    send(Request::Release { id });
                    if let Some(takeover) = takeover.upgrade() {
                        takeover.leave();
                    }
                }
                send(Request::Focus { id, focused });
                if let Some(hold) = hold.upgrade() {
                    hold.update();
                }
            }
        });
        let app_weak: Weak<App> = Rc::downgrade(app);
        console.window.connect_close_request({
            let send = send.clone();
            let seamless = Rc::downgrade(&console.seamless);
            move |_| {
                if let Some(seamless) = seamless.upgrade() {
                    seamless.stop();
                }
                send(Request::HostPointer { id, on: false });
                if let Some(app) = app_weak.upgrade() {
                    app.console_closed(id);
                }
                glib::Propagation::Proceed
            }
        });
        send(Request::HostPointer { id, on: true });
        console
    }

    /// Scales the screen as the preferences say, and offers the guest a
    /// size again, which their resolution may change.
    pub fn follow_settings(&self, settings: &Settings) {
        self.screen.set_smooth(settings.smooth_scaling);
        self.screen.queue_resize();
    }

    pub fn window(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    pub fn present(&self) {
        self.window.present();
        if self.screen.is_mapped() {
            self.screen.grab_focus();
        } else {
            self.seamless.launcher.focus();
        }
    }

    /// Follows the machine's state, name and actions; a console whose
    /// machine stopped closes, and says so by returning false.
    pub fn update(&self, view: Option<&MachineView>) -> bool {
        let active = view.filter(|view| view.state.status.active());
        let (Some(view), Some(app)) = (active, self.app.upgrade()) else {
            self.seamless.stop();
            self.window.destroy();
            return false;
        };
        let name = &view.machine.config.name;
        self.window.set_title(Some(name));
        self.title.set_title(name);
        let state = &view.state;
        (self.hold).follow(state.absolute_pointer, state.pointer_held.is_some());
        let can = state.seamless && matches!(state.status, Status::Running | Status::Paused);
        self.seamless_action.set_enabled(can);
        if !can {
            self.set_seamless(false);
        }
        self.seamless.follow(&app.manager, view);
        (self.takeover).follow(app.agent_usage(self.id).is_some(), self.window.is_active());
        self.sizes.follow(view);
        self.notices.follow(&app, view);
        self.now_playing.follow(&app.manager, view);
        // Full screen shows neither the button nor the title bar.
        if self.agent.follow(&app)
            && self.window.is_fullscreen()
            && let Some(usage) = app.agent_usage(self.id)
        {
            let toast = adw::Toast::builder().title(usage).use_markup(false);
            self.toasts.add_toast(toast.build());
        }
        if view.state.status == Status::Paused {
            self.screen.add_css_class("grayscale");
        } else {
            self.screen.remove_css_class("grayscale");
        }
        if !self.hold.holding() {
            self.title.set_subtitle(&subtitle(&app, view));
        }
        let group = actions::machine(&app, view);
        self.window.insert_action_group("machine", Some(&group));
        // As the macOS app's Virtual Machine menu: Simulate, Disks (the fixed
        // disks, the drives, then File Sharing), USB Devices and Power, then
        // View, whose check items indent only it; Snapshots and the Tools
        // stand apart below. A section nested in another shows no separator.
        self.tools.follow(&app, view);
        self.ves.follow(&app, view);
        self.media.follow(&app, view);
        self.folders.follow(&app, view);
        self.usb.follow(&app, view);
        let disks = gio::Menu::new();
        disks.append_section(None, &self.media.fixed);
        disks.append_section(None, &self.media.drives);
        disks.append_section(None, &self.folders.menu);
        let items = gio::Menu::new();
        items.append_section(None, &self.ves.menu);
        items.append_submenu(Some(gettext("_Disks")), &disks);
        items.append_submenu(Some(gettext("_USB Devices")), &self.usb.menu);
        items.append_submenu(Some(gettext("_Power")), &actions::power_menu(view));
        items.append_submenu(Some(gettext("_View")), &view_menu(can));
        let menu = gio::Menu::new();
        menu.append_section(None, &items);
        let last = gio::Menu::new();
        last.append(Some(gettext("S_napshots")), Some("machine.snapshots"));
        last.append_section(None, &self.tools.menu);
        menu.append_section(None, &last);
        self.more.set_menu_model(Some(&menu));
        true
    }

    /// Shows the machine's newest picture, if it changed.
    pub fn refresh(&self, manager: &Manager) {
        if let Some(snapshot) = manager.frame(self.id, self.shown.get()) {
            self.shown.set(snapshot.sequence);
            self.screen.show(&snapshot);
            self.seamless.show(&snapshot);
            self.sizes.follow_heads();
            self.notices.follow_picture();
        }
    }

    /// Shows the guest's windows in windows of their own, and its launcher
    /// here, or the guest whole again.
    pub fn set_seamless(&self, on: bool) {
        if on == self.seamless.on() {
            return;
        }
        self.sizes.pause(on);
        if on {
            self.window.unfullscreen();
            self.shown.set(0);
            self.seamless.start();
        } else {
            self.seamless.stop();
        }
        self.seamless_action.set_state(&on.to_variant());
        self.show_launcher(on);
    }

    fn show_launcher(&self, on: bool) {
        let page: &gtk::Widget = if on {
            self.seamless.launcher.page.upcast_ref()
        } else {
            self.notices.overlay.upcast_ref()
        };
        if self.pages.visible_child().as_ref() == Some(page) {
            return;
        }
        self.pages.set_visible_child(page);
        self.present();
    }

    /// Follows the guest's windows in seamless mode, and shows the guest
    /// whole while it cannot list them.
    pub fn follow_desktop(&self, manager: &Manager) {
        if self.seamless.on() {
            self.show_launcher(self.seamless.follow_desktop(manager));
        }
    }

    fn keyboard(&self, send: impl Fn(Request) + 'static) {
        let keys = {
            let window = self.window.downgrade();
            let screen = self.screen.downgrade();
            let takeover = Rc::downgrade(&self.takeover);
            move || {
                // A dialog over the console and the launcher take the keys
                // themselves.
                let dialog = window
                    .upgrade()
                    .is_some_and(|w| w.visible_dialog().is_some());
                let picture = screen.upgrade().is_some_and(|screen| screen.is_mapped());
                if dialog || !picture {
                    KeysTo::Host
                } else if takeover
                    .upgrade()
                    .is_some_and(|takeover| takeover.driving())
                {
                    KeysTo::Guest
                } else {
                    KeysTo::Nobody
                }
            }
        };
        let keys = Rc::new(keys);
        // In full screen the guest gets the desktop's own shortcuts too,
        // such as Alt+Tab.
        let capture = {
            let (window, keys) = (self.window.downgrade(), Rc::clone(&keys));
            move || {
                let Some(window) = window.upgrade() else {
                    return;
                };
                let Some(surface) = window.surface().and_downcast::<gdk::Toplevel>() else {
                    return;
                };
                let full = window.is_fullscreen() && window.is_active();
                if full && matches!(keys(), KeysTo::Guest) {
                    surface.inhibit_system_shortcuts(None::<gdk::Event>);
                } else {
                    surface.restore_system_shortcuts();
                }
            }
        };
        let captures = || {
            let capture = capture.clone();
            move |_: &adw::ApplicationWindow| capture()
        };
        self.window.connect_fullscreened_notify(captures());
        self.window.connect_is_active_notify(captures());
        self.window.connect_visible_dialog_notify(captures());
        self.takeover.on_change(capture);
        let (hold, takeover) = (Rc::downgrade(&self.hold), Rc::clone(&self.takeover));
        keyboard(&self.window, self.id, Rc::new(send), keys, move || {
            if let Some(hold) = hold.upgrade() {
                if !hold.holding() {
                    takeover.leave();
                }
                hold.release();
            }
        });
    }

    fn pointer(&self, send: impl Fn(Request) + Clone + 'static, pointing: Rc<Pointing>) {
        let id = self.id;
        let point = {
            let (pointing, send, hold) =
                (Rc::clone(&pointing), send.clone(), Rc::clone(&self.hold));
            move |buttons: u8| {
                let (x, y) = pointing.position.get();
                send(Request::Pointer {
                    id,
                    x,
                    y,
                    dx: 0,
                    dy: 0,
                    buttons,
                    relative: hold.holding(),
                });
                if buttons == 0 {
                    hold.update();
                }
            }
        };
        let out = self.app.upgrade().map(|app| {
            let (pointing, send, hold) = (
                Rc::clone(&pointing),
                send.clone(),
                Rc::downgrade(&self.hold),
            );
            DragOut::new(&app, id, &self.screen, move || {
                pointing.buttons.set(0);
                send(Request::Release { id });
                if let Some(hold) = hold.upgrade() {
                    hold.update();
                }
            })
        });
        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion({
            let (screen, pointing, point) =
                (self.screen.clone(), Rc::clone(&pointing), point.clone());
            let (hold, takeover) = (Rc::downgrade(&self.hold), Rc::clone(&self.takeover));
            move |motion, x, y| {
                if !takeover.driving() {
                    return;
                }
                let holding = hold.upgrade().is_some_and(|hold| hold.holding());
                let buttons = pointing.buttons.get();
                if out
                    .as_ref()
                    .is_some_and(|out| out.moved(motion, (x, y), buttons, holding))
                {
                    return;
                }
                // A held pointer's motion goes through the hold, relative.
                if holding {
                    return;
                }
                if let Some(viewport) = screen.viewport() {
                    // GTK also tells of a pointer that rests while the window
                    // changes round it, which would disturb an agent's.
                    let at = viewport.normalized(x, y);
                    if pointing.position.replace(at) != at {
                        point(pointing.buttons.get());
                    }
                }
            }
        });
        motion.connect_enter({
            let takeover = Rc::clone(&self.takeover);
            move |_, _, _| takeover.set_inside(true)
        });
        motion.connect_leave({
            let takeover = Rc::clone(&self.takeover);
            move |_| takeover.set_inside(false)
        });
        self.screen.add_controller(motion);
        let click = gtk::GestureClick::builder().button(0).build();
        click.connect_pressed({
            let (screen, pointing, point) =
                (self.screen.clone(), Rc::clone(&pointing), point.clone());
            let (hold, takeover) = (Rc::downgrade(&self.hold), Rc::clone(&self.takeover));
            move |click, _, x, y| {
                screen.grab_focus();
                if !takeover.driving() {
                    return;
                }
                if let Some(hold) = hold.upgrade() {
                    // The pointer may rest since it took the machine from an
                    // agent, which moved the guest's.
                    if let Some(viewport) = screen.viewport().filter(|_| !hold.holding()) {
                        pointing.position.set(viewport.normalized(x, y));
                    }
                    hold.clicked();
                }
                pointing.buttons.set(pointing.buttons.get() | button(click));
                point(pointing.buttons.get());
            }
        });
        click.connect_released({
            let (screen, pointing, point) =
                (self.screen.clone(), Rc::clone(&pointing), point.clone());
            let takeover = Rc::clone(&self.takeover);
            move |click, _, x, y| {
                pointing
                    .buttons
                    .set(pointing.buttons.get() & !button(click));
                // The click that takes the machine from an agent is not the
                // guest's.
                if !takeover.driving() {
                    if screen.contains(x, y) {
                        takeover.take();
                    }
                    return;
                }
                point(pointing.buttons.get());
            }
        });
        self.screen.add_controller(click);
        let takeover = Rc::clone(&self.takeover);
        self.screen
            .add_controller(wheel(move |vertical, horizontal| {
                if takeover.driving() {
                    point(pointing.buttons.get());
                    send(Request::Wheel {
                        id,
                        vertical,
                        horizontal,
                    });
                }
            }));
    }
}

/// The bit of the button a click is of, as [`Pointing`] has them.
fn button(click: &gtk::GestureClick) -> u8 {
    match click.current_button() {
        gdk::BUTTON_PRIMARY => 1,
        gdk::BUTTON_MIDDLE => 2,
        gdk::BUTTON_SECONDARY => 4,
        _ => 0,
    }
}

/// Calls `turn` with each scroll as the guest's wheel turns: up, then right.
fn wheel(turn: impl Fn(i16, i16) + 'static) -> gtk::EventControllerScroll {
    /// A touchpad's units for one detent. GTK scrolls 2.5 points for each,
    /// and a guest's program about 80 for a detent.
    const UNITS: f64 = 32.0;
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    let rest = Cell::new((0.0, 0.0));
    scroll.connect_scroll(move |scroll, dx, dy| {
        let detent = match scroll.unit() {
            gdk::ScrollUnit::Surface => UNITS,
            _ => 1.0,
        };
        let parts = f64::from(DETENT) / detent;
        let (up, right) = (rest.get().0 - dy * parts, rest.get().1 + dx * parts);
        rest.set((up.fract(), right.fract()));
        let (up, right) = (up as i16, right as i16);
        if (up, right) != (0, 0) {
            turn(up, right);
        }
        glib::Propagation::Stop
    });
    scroll
}

/// Who gets a window's keys.
enum KeysTo {
    Guest,
    Host,
    /// The host's shortcuts neither, while an agent drives the guest.
    Nobody,
}

/// Sends the keys typed in `window` where `keys` says, but for Ctrl+Alt+R,
/// which calls `release`.
fn keyboard(
    window: &impl IsA<gtk::Widget>,
    id: Uuid,
    send: Rc<dyn Fn(Request)>,
    keys: Rc<impl Fn() -> KeysTo + 'static>,
    release: impl Fn() + 'static,
) {
    // Captured before the window's own shortcuts, which the guest's keys
    // must not trigger.
    let controller = gtk::EventControllerKey::builder()
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let chord = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
    controller.connect_key_pressed({
        let (send, keys) = (Rc::clone(&send), Rc::clone(&keys));
        move |_, _, keycode, modifiers| {
            match keys() {
                KeysTo::Host => return glib::Propagation::Proceed,
                KeysTo::Nobody => return glib::Propagation::Stop,
                KeysTo::Guest => {}
            }
            let usage = keys::usage(keycode);
            if usage == Some(keys::R) && modifiers.contains(chord) {
                release();
            } else if let Some(usage) = usage {
                send(Request::Key {
                    id,
                    usage,
                    down: true,
                });
            }
            glib::Propagation::Stop
        }
    });
    controller.connect_key_released(move |_, _, keycode, _| {
        if matches!(keys(), KeysTo::Guest)
            && let Some(usage) = keys::usage(keycode)
        {
            send(Request::Key {
                id,
                usage,
                down: false,
            });
        }
    });
    window.add_controller(controller);
}

/// Sends `request`, which only joins the session's queue, at once.
fn send(app: &App, request: Request) {
    let _ = app.manager.request(request);
}

/// The View submenu: the ways the window shows the machine.
fn view_menu(seamless: bool) -> gio::Menu {
    let view = gio::Menu::new();
    view.append(Some(gettext("_Fullscreen")), Some("console.fullscreen"));
    if seamless {
        view.append(Some(gettext("_Seamless Mode")), Some("console.seamless"));
    }
    view
}

/// What the console's title says under the machine's name, as on macOS:
/// that the Tools need an update, else the agent using the machine.
fn subtitle(app: &App, view: &MachineView) -> String {
    if view.state.status == Status::Running && view.tools_need_update() {
        return gettext("Thufur Tools need to be updated").to_owned();
    }
    app.agent_usage(view.machine.config.id).unwrap_or_default()
}
