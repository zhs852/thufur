//! Seamless mode: each of the guest's windows in a window of the host's own,
//! while the console shows the guest's launcher.
//!
//! On Wayland no client learns or chooses where its windows are, so the
//! host's windows go where the desktop puts them and the guest's stay where
//! the guest has them: a point in a host's window is that point of the
//! guest's window, wherever either is. What follows from the difference is
//! handled here. A guest window's title bar drags the host's window, not the
//! guest's; a press reaches a window that another covers in the guest once
//! the guest brought it to the front; and the guest's menus are popovers at
//! their place in the window they belong to.
mod launcher;
mod pane;
mod pointer;
mod tray;

use super::{
    KeysTo, Pointing, files,
    hold::Hold,
    keyboard,
    sizes::{self, Monitor},
};
use crate::{app::App, screen};
use adw::prelude::*;
use gtk::{gdk, glib, graphene};
use launcher::{Launcher, Pick, texture};
use pane::Pane;
use pointer::{Press, Waiting};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};
use thufur_manager::{
    MachineView, Manager, Request, WindowControl,
    display::{Frame, Snapshot},
    guest::{PointerShape, Rect, Window, WindowKind},
};
use tray::TrayMenu;
use uuid::Uuid;

/// How long a window the user resizes keeps the size they gave it before it
/// takes the guest's, which may have kept another.
const SETTLE: Duration = Duration::from_millis(400);
/// How often the guest is told of a size that keeps changing.
const PACE: Duration = Duration::from_millis(40);
/// How long the guest has to bring a pressed window to the front, and the
/// desktop to show a new one.
const RAISE: Duration = Duration::from_secs(1);

pub struct Seamless {
    app: Weak<App>,
    id: Uuid,
    send: Rc<dyn Fn(Request)>,
    console: glib::WeakRef<adw::ApplicationWindow>,
    pub launcher: Rc<Launcher>,
    /// Whether the guest's display follows the host's monitor.
    resizes: bool,
    smallest: [u32; 2],
    on: Cell<bool>,
    /// The windows the guest last listed, front-most first, or none before it
    /// did.
    listed: RefCell<Option<Vec<Window>>>,
    heads: RefCell<HashMap<u32, Head>>,
    /// The displays' desktop: its corner and its size.
    desktop: Cell<[i64; 4]>,
    windows: RefCell<HashMap<u64, Rc<Shown>>>,
    pointing: Rc<Pointing>,
    cursor: Cell<PointerShape>,
    press: RefCell<Option<Press>>,
    waiting: RefCell<Option<Waiting>>,
    /// The window the guest was asked to focus, until its list says so.
    asked: Cell<Option<(u64, Instant)>>,
    focused: Cell<Option<u64>>,
    /// The window the desktop is about to show. The next one waits for it,
    /// since the desktop stacks windows in the order they come.
    opening: Cell<Option<u64>>,
    has_focus: Cell<bool>,
    tray: RefCell<Option<TrayMenu>>,
    offered: Cell<Option<[u32; 2]>>,
}

struct Head {
    texture: gdk::Texture,
    sequence: u64,
    origin: [i32; 2],
    size: [u32; 2],
    display: bool,
}

enum Shell {
    Window(gtk::Window, Rc<Hold>),
    Popover(gtk::Popover),
}

/// A guest window on the host.
struct Shown {
    shell: Shell,
    pane: Pane,
    guest: RefCell<Window>,
    /// The points a guest's pixel takes.
    scale: Cell<f64>,
    /// The size the window has for the guest's, or the user gave it.
    size: Cell<(i32, i32)>,
    /// When the user last resized it.
    resized: Cell<Option<Instant>>,
    telling: Cell<bool>,
    /// Whether the held buttons were pressed here.
    pressed: Cell<bool>,
}

impl Shown {
    fn window(&self) -> Option<&gtk::Window> {
        match &self.shell {
            Shell::Window(window, _) => Some(window),
            Shell::Popover(_) => None,
        }
    }

    fn hold(&self) -> Option<&Rc<Hold>> {
        match &self.shell {
            Shell::Window(_, hold) => Some(hold),
            Shell::Popover(_) => None,
        }
    }

    fn close(&self) {
        match &self.shell {
            Shell::Window(window, _) => window.destroy(),
            Shell::Popover(popover) => {
                popover.popdown();
                popover.unparent();
            }
        }
    }

    /// The point of the guest's display under the pane's point (`x`, `y`).
    fn guest_point(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let [x, y] = self.pane.pixel(x, y)?;
        let inner = inner(&self.guest.borrow());
        Some([x + f64::from(inner.x), y + f64::from(inner.y)])
    }
}

/// The part of a guest window the host shows. Windows outlines a rounded
/// window with a pixel of its own, which the host's outline takes over.
fn inner(window: &Window) -> Rect {
    let rim = rim(window);
    let frame = window.frame;
    Rect {
        x: frame.x + rim as i32,
        y: frame.y + rim as i32,
        width: frame.width - 2 * rim,
        height: frame.height - 2 * rim,
    }
}

fn rim(window: &Window) -> u32 {
    u32::from(window.radius > 0 && window.frame.width > 2 && window.frame.height > 2)
}

fn holds(frame: Rect, [x, y]: [f64; 2]) -> bool {
    let within = |at: f64, start: i32, length: u32| {
        (f64::from(start)..f64::from(start) + f64::from(length)).contains(&at)
    };
    within(x, frame.x, frame.width) && within(y, frame.y, frame.height)
}

/// All of a display of `size`.
fn whole([width, height]: [u32; 2]) -> Rect {
    Rect {
        width,
        height,
        ..Rect::default()
    }
}

/// `frame` moved to lie on a display of `size`, where the pointer reaches
/// all of it.
fn fit(frame: Rect, size: [u32; 2]) -> Rect {
    let within = |start: i32, length: u32, room: u32| start.min(room as i32 - length as i32).max(0);
    Rect {
        x: within(frame.x, frame.width, size[0]),
        y: within(frame.y, frame.height, size[1]),
        ..frame
    }
}

impl Seamless {
    pub fn new(
        app: &Rc<App>,
        view: &MachineView,
        console: &adw::ApplicationWindow,
        send: Rc<dyn Fn(Request)>,
        pointing: Rc<Pointing>,
    ) -> Rc<Self> {
        let config = &view.machine.config;
        Rc::new_cyclic(|this: &Weak<Self>| {
            let this = this.clone();
            Self {
                app: Rc::downgrade(app),
                id: config.id,
                send,
                console: console.downgrade(),
                launcher: Launcher::new(move |pick| {
                    if let Some(this) = this.upgrade() {
                        this.picked(pick);
                    }
                }),
                resizes: sizes::automatic(config),
                smallest: sizes::smallest(config.guest.kind),
                on: Cell::default(),
                listed: RefCell::default(),
                heads: RefCell::default(),
                desktop: Cell::default(),
                windows: RefCell::default(),
                pointing,
                cursor: Cell::default(),
                press: RefCell::default(),
                waiting: RefCell::default(),
                asked: Cell::default(),
                focused: Cell::default(),
                opening: Cell::default(),
                has_focus: Cell::default(),
                tray: RefCell::default(),
                offered: Cell::default(),
            }
        })
    }

    pub fn on(&self) -> bool {
        self.on.get()
    }

    pub fn start(&self) {
        if self.on.replace(true) {
            return;
        }
        (self.send)(Request::Seamless {
            id: self.id,
            on: true,
        });
        if let (Some(app), Some(console)) = (self.app.upgrade(), self.console.upgrade())
            && let Some(monitor) = Monitor::of(&app, &console)
        {
            self.offer(monitor.size, monitor.refresh);
        }
    }

    pub fn stop(&self) {
        if !self.on.replace(false) {
            return;
        }
        self.let_go();
        (self.send)(Request::Seamless {
            id: self.id,
            on: false,
        });
        self.close(|_| true);
        self.listed.take();
        self.heads.take();
        self.tray.take();
        self.asked.take();
        self.focused.take();
        self.opening.take();
        self.offered.take();
        self.has_focus.set(false);
    }

    /// Offers the guest's display a size, in its pixels.
    fn offer(&self, size: [f64; 2], refresh: u32) {
        if !self.resizes {
            return;
        }
        let head = self.display().map_or(0, |(head, _)| head);
        let info = sizes::info(head, size, refresh, self.smallest);
        let size = [info.width, info.height];
        if self.offered.replace(Some(size)) != Some(size) {
            (self.send)(Request::DisplayInfo { id: self.id, info });
        }
    }

    /// The guest's first display and its size.
    fn display(&self) -> Option<(u32, [u32; 2])> {
        let heads = self.heads.borrow();
        let displays = heads.iter().filter(|(_, head)| head.display);
        displays
            .min_by_key(|(number, _)| **number)
            .map(|(&number, head)| (number, head.size))
    }

    fn control(&self, window: u64, control: WindowControl) {
        (self.send)(Request::Window {
            id: self.id,
            window,
            control,
        });
    }

    /// Moves the guest's window to `frame`, kept on a display of `size`.
    fn move_to(&self, window: u64, frame: Rect, size: [u32; 2]) {
        let Rect {
            x,
            y,
            width,
            height,
        } = fit(frame, size);
        self.control(
            window,
            WindowControl::Frame {
                x,
                y,
                width,
                height,
            },
        );
    }

    /// Follows the machine's pointer hold, and its icons and applications.
    pub fn follow(&self, manager: &Manager, view: &MachineView) {
        if !self.on() {
            return;
        }
        self.launcher.follow(manager, self.id, &view.state);
        let held = view.state.pointer_held.map(|hold| {
            let middle = |start: i32, length: u32| f64::from(start) + f64::from(length) / 2.0;
            let frame = hold.frame;
            let at = [middle(frame.x, frame.width), middle(frame.y, frame.height)];
            (hold.head, at)
        });
        for shown in self.all() {
            if let Some(hold) = shown.hold() {
                let holds = held.is_some_and(|(head, at)| {
                    let guest = shown.guest.borrow();
                    guest.head == head && holds(guest.frame, at)
                });
                hold.follow(true, holds);
            }
        }
        self.show_icons(manager);
    }

    /// The windows' icons, where the desktop shows a window's own.
    fn show_icons(&self, manager: &Manager) {
        for icon in manager.window_icons(self.id) {
            let shown = self.windows.borrow().get(&icon.window).cloned();
            let surface = shown.and_then(|shown| shown.window()?.surface());
            if let (Some(surface), Some(texture)) =
                (surface.and_downcast::<gdk::Toplevel>(), texture(&icon.icon))
            {
                surface.set_icon_list(&[texture]);
            }
        }
    }

    pub fn show(self: &Rc<Self>, snapshot: &Snapshot) {
        if !self.on() {
            return;
        }
        {
            let mut heads = self.heads.borrow_mut();
            let frames = || {
                let displays = snapshot.frames.iter().map(|frame| (frame, true));
                displays.chain(snapshot.windows.iter().map(|frame| (frame, false)))
            };
            let shows = |frame: &Frame| !frame.off() && frame.surface().is_some();
            heads.retain(|number, _| {
                frames().any(|(frame, _)| frame.head() == *number && shows(frame))
            });
            for (frame, display) in frames().filter(|(frame, _)| shows(frame)) {
                let same = (heads.get(&frame.head()))
                    .is_some_and(|head| head.sequence == frame.sequence());
                if !same {
                    heads.insert(
                        frame.head(),
                        Head {
                            texture: screen::texture(frame),
                            sequence: frame.sequence(),
                            origin: frame.origin(),
                            size: [frame.width(), frame.height()],
                            display,
                        },
                    );
                }
            }
        }
        self.desktop.set([
            snapshot.x,
            snapshot.y,
            snapshot.width as i64,
            snapshot.height as i64,
        ]);
        self.place();
    }

    /// Follows the guest's windows and pointer, and returns whether the
    /// guest lists its windows; at a secure desktop it does not, and the
    /// console shows it whole.
    pub fn follow_desktop(self: &Rc<Self>, manager: &Manager) -> bool {
        let Some(desktop) = manager.desktop(self.id).filter(|_| self.on()) else {
            return true;
        };
        if self.cursor.replace(desktop.pointer) != desktop.pointer {
            for shown in self.all() {
                shown
                    .pane
                    .set_cursor_from_name(Some(cursor(desktop.pointer)));
            }
        }
        let Some(windows) = desktop.windows else {
            return self.listed.borrow().is_none();
        };
        if self.listed.borrow().as_ref() == Some(&windows) {
            return true;
        }
        self.launcher.follow_windows(manager, self.id, &windows);
        self.listed.replace(Some(windows));
        self.follow_tray();
        self.carry();
        self.place();
        self.reach();
        self.follow_focus();
        true
    }

    fn guest(&self, id: u64) -> Option<Window> {
        let listed = self.listed.borrow();
        listed
            .iter()
            .flatten()
            .find(|window| window.id == id)
            .cloned()
    }

    fn all(&self) -> Vec<Rc<Shown>> {
        self.windows.borrow().values().cloned().collect()
    }

    /// Shows the guest's windows as it lists them now, those it has a
    /// picture of.
    fn place(self: &Rc<Self>) {
        let Some(listed) = self.listed.borrow().clone() else {
            return;
        };
        let popup = self.tray.borrow().as_ref().and_then(|menu| menu.window);
        let gone = |shown: &Shown| {
            let guest = shown.guest.borrow();
            let transient = transient(&guest, popup);
            !(listed.iter())
                .any(|window| window.id == guest.id && (!window.minimized || !transient))
        };
        // A menu gone under the press that picks from it stays until the
        // release: GTK would miss that, and then lose the next press.
        let held = |shown: &Shown| shown.pressed.get() && shown.window().is_none();
        self.close(|shown| gone(shown) && !held(shown));
        // The front-most comes last, over the others, and the windows before
        // the menus that belong to them.
        let (menus, windows): (Vec<_>, Vec<_>) = (listed.iter().rev())
            .filter(|window| window.kind != WindowKind::Overlay)
            .partition(|window| transient(window, popup));
        for window in windows.into_iter().chain(menus) {
            self.place_one(window, transient(window, popup));
        }
    }

    fn place_one(self: &Rc<Self>, guest: &Window, transient: bool) {
        let shown = self.windows.borrow().get(&guest.id).cloned();
        if guest.minimized {
            if let Some(shown) = shown {
                let before = shown.guest.replace(guest.clone());
                if let Some(window) = shown.window().filter(|_| !before.minimized) {
                    window.minimize();
                }
            }
            return;
        }
        let Some((texture, part)) = self.picture(guest) else {
            return;
        };
        let new = shown.is_none();
        if new && !transient && self.opening.get().is_some() {
            return;
        }
        let Some(shown) = shown.or_else(|| self.open(guest, transient)) else {
            return;
        };
        let smooth = (self.app.upgrade()).is_some_and(|app| app.settings.borrow().smooth_scaling);
        let scale = self.scale(&shown);
        shown.scale.set(scale);
        shown.pane.show(&texture, part, scale, smooth);
        let before = shown.guest.replace(guest.clone());
        let points = [part.width(), part.height()]
            .map(|pixels| ((f64::from(pixels) * scale + 0.001).floor() as i32).max(1));
        round(&shown.pane, guest.radius, scale);
        match &shown.shell {
            Shell::Popover(popover) => {
                round(popover, guest.radius, scale);
                shown.pane.set_size_request(points[0], points[1]);
                self.point_to(popover, guest, scale);
                if new {
                    popover.popup();
                }
            }
            Shell::Window(window, _) => {
                round(window, guest.radius, scale);
                window.set_title(Some(&guest.title));
                window.set_resizable(guest.resizable || guest.maximized);
                let owner = guest.owner.and_then(|owner| self.root(owner));
                window.set_transient_for(owner.as_ref().and_then(|owner| owner.window()));
                if new || before.maximized != guest.maximized {
                    window.set_maximized(guest.maximized);
                }
                if new || self.fills(&before) != self.fills(guest) {
                    window.set_fullscreened(self.fills(guest));
                }
                self.size(&shown, window, (points[0], points[1]));
                if new {
                    self.opening.set(Some(guest.id));
                    window.present();
                    let id = guest.id;
                    if let Some(surface) = window.surface() {
                        let this = Rc::downgrade(self);
                        surface.connect_enter_monitor(move |_, _| {
                            if let Some(this) = this.upgrade() {
                                this.opened(id);
                            }
                        });
                    }
                    let this = Rc::downgrade(self);
                    glib::timeout_add_local_once(RAISE, move || {
                        if let Some(this) = this.upgrade() {
                            this.opened(id);
                            // The desktop may have kept the focus elsewhere.
                            if let Some(active) = this.active() {
                                this.focus(active);
                            }
                        }
                    });
                }
            }
        }
    }

    /// The desktop shows the window `id`, so the next one may open.
    fn opened(self: &Rc<Self>, id: u64) {
        if self.opening.get() != Some(id) {
            return;
        }
        self.opening.set(None);
        self.place();
    }

    /// Gives a window the guest's size, unless the desktop decides it or the
    /// user is resizing it.
    fn size(&self, shown: &Shown, window: &gtk::Window, size: (i32, i32)) {
        let theirs = window.is_maximized()
            || window.is_fullscreen()
            || shown.guest.borrow().maximized
            || (shown.resized.get()).is_some_and(|resized| resized.elapsed() < SETTLE);
        if !theirs && shown.size.replace(size) != size {
            window.set_default_size(size.0, size.1);
        }
    }

    /// Whether the window fills its display with no edges of its own, as a
    /// program in full screen does.
    fn fills(&self, guest: &Window) -> bool {
        let heads = self.heads.borrow();
        !guest.maximized
            && guest.radius == 0
            && (heads.get(&guest.head)).is_some_and(|head| guest.frame == whole(head.size))
    }

    /// A window's picture, and the part of it that shows: its own, or else
    /// what its display shows there.
    fn picture(&self, guest: &Window) -> Option<(gdk::Texture, graphene::Rect)> {
        let heads = self.heads.borrow();
        let rim = rim(guest) as f32;
        if let Some(surface) = guest.surface {
            let own = heads.get(&surface)?;
            let [width, height] = own.size.map(|side| side as f32);
            let part = graphene::Rect::new(rim, rim, width - 2.0 * rim, height - 2.0 * rim);
            return Some((own.texture.clone(), part));
        }
        let head = heads.get(&guest.head)?;
        // Such as a pet's: its crop would be the guest's whole desktop.
        if self.fills(guest) {
            return None;
        }
        let part = inner(guest);
        let part = graphene::Rect::new(
            part.x as f32,
            part.y as f32,
            part.width as f32,
            part.height as f32,
        );
        Some((head.texture.clone(), part))
    }

    /// The points a guest's pixel takes in `shown`: one of the monitor's, but
    /// fewer where the guest's display does not fit the monitor.
    fn scale(&self, shown: &Shown) -> f64 {
        let app = self.app.upgrade();
        let monitor = app.and_then(|app| {
            let own = Monitor::of(&app, &shown.pane);
            own.or_else(|| Monitor::of(&app, &self.console.upgrade()?))
        });
        let (Some(monitor), Some((_, [width, height]))) = (monitor, self.display()) else {
            return 1.0;
        };
        let fits = |points: f64, pixels: u32| (points / f64::from(pixels.max(1))).min(1.0);
        fits(monitor.size[0], width).min(fits(monitor.size[1], height)) / monitor.scale
    }

    fn open(self: &Rc<Self>, guest: &Window, transient: bool) -> Option<Rc<Shown>> {
        let pane = Pane::new();
        pane.set_cursor_from_name(Some(cursor(self.cursor.get())));
        let shell = if transient {
            let popover = gtk::Popover::builder()
                .child(&pane)
                .autohide(false)
                .has_arrow(false)
                .halign(gtk::Align::Start)
                .position(gtk::PositionType::Bottom)
                .css_classes(["guest"])
                .build();
            popover.set_parent(&self.anchor(guest)?.0);
            Shell::Popover(popover)
        } else {
            let window = gtk::Window::builder()
                .application(&self.app.upgrade()?.application)
                .child(&pane)
                .css_classes(["guest"])
                .build();
            // A title bar of its own, even one that never shows, has GTK give
            // the window its shadow and its edges.
            window.set_titlebar(Some(&gtk::Box::builder().visible(false).build()));
            let hold = Hold::new(
                &pane,
                &window,
                Rc::clone(&self.send),
                self.id,
                Rc::clone(&self.pointing),
            );
            hold.on_change({
                let (this, pane) = (Rc::downgrade(self), pane.downgrade());
                move |holding| {
                    if let (Some(this), Some(pane)) = (this.upgrade(), pane.upgrade()) {
                        let shape = if holding {
                            "none"
                        } else {
                            cursor(this.cursor.get())
                        };
                        pane.set_cursor_from_name(Some(shape));
                    }
                }
            });
            Shell::Window(window, hold)
        };
        let shown = Rc::new(Shown {
            shell,
            pane,
            guest: RefCell::new(guest.clone()),
            scale: Cell::new(1.0),
            size: Cell::default(),
            resized: Cell::default(),
            telling: Cell::default(),
            pressed: Cell::default(),
        });
        self.windows
            .borrow_mut()
            .insert(guest.id, Rc::clone(&shown));
        self.pointer(&shown);
        if let Shell::Window(window, hold) = &shown.shell {
            self.window(&shown, window, hold);
        }
        Some(shown)
    }

    /// Closes the windows that `gone` picks, and the menus on them, which
    /// come back on another window if the guest still has them.
    fn close(&self, gone: impl Fn(&Shown) -> bool) {
        let mut windows = self.windows.borrow_mut();
        let picked: Vec<_> = (windows.extract_if(|_, shown| gone(shown)))
            .map(|(_, shown)| shown)
            .collect();
        let on_picked = |shown: &Shown| match &shown.shell {
            Shell::Popover(popover) => {
                (picked.iter()).any(|owner| popover.is_ancestor(&owner.pane))
            }
            Shell::Window(..) => false,
        };
        let menus: Vec<_> = (windows.extract_if(|_, shown| on_picked(shown)))
            .map(|(_, shown)| shown)
            .collect();
        drop(windows);
        let mut closed = [picked, menus].concat();
        // A window must not take its menus with it.
        closed.sort_by_key(|shown| shown.window().is_some());
        for shown in closed {
            if self.opening.get() == Some(shown.guest.borrow().id) {
                self.opening.set(None);
            }
            // A window that closes under a press never sees the release.
            if shown.pressed.get() && self.pointing.buttons.replace(0) != 0 {
                self.press.take();
                if self.waiting.take().is_none() {
                    self.send_pointer(&shown, 0);
                }
            }
            shown.close();
        }
    }

    /// The window `id` is, or that it belongs to, on the host.
    fn root(&self, mut id: u64) -> Option<Rc<Shown>> {
        // A guest that has owners go round in a ring is left at that.
        for _ in 0..8 {
            let shown = self.windows.borrow().get(&id).cloned();
            if let Some(shown) = shown.filter(|shown| shown.window().is_some()) {
                return Some(shown);
            }
            id = self.guest(id)?.owner?;
        }
        None
    }

    /// Where a menu goes: the widget it shows on, and the point of the
    /// guest's display at that widget's corner.
    fn anchor(&self, guest: &Window) -> Option<(gtk::Widget, [i32; 2])> {
        if let Some(menu) = self.tray.borrow().as_ref()
            && menu.window == Some(guest.id)
        {
            return Some((menu.place.clone(), menu.at));
        }
        // A menu often has no owner, and then it is the focused window's.
        let owner = guest.owner.and_then(|owner| self.root(owner));
        let pressed = || self.root(self.press.borrow().as_ref()?.window);
        let focused = || self.root(self.focused.get()?);
        let front = || {
            let listed = self.listed.borrow().clone();
            listed.into_iter().flatten().find_map(|window| {
                let shown = self.windows.borrow().get(&window.id).cloned();
                shown.filter(|shown| shown.window().is_some())
            })
        };
        let owner = owner.or_else(pressed).or_else(focused).or_else(front)?;
        let corner = inner(&owner.guest.borrow());
        Some((owner.pane.clone().upcast(), [corner.x, corner.y]))
    }

    fn point_to(&self, popover: &gtk::Popover, guest: &Window, scale: f64) {
        let Some((widget, corner)) = self.anchor(guest) else {
            return;
        };
        let frame = inner(guest);
        let away = [frame.x - corner[0], frame.y - corner[1]].map(f64::from);
        let [x, y] = (widget.downcast_ref::<Pane>())
            .and_then(|pane| pane.point(away[0], away[1]))
            .unwrap_or(away.map(|pixels| pixels * scale))
            .map(|points| points.round() as i32);
        // The popover hangs from a point, which must be on its window; the
        // offset takes it on from there.
        let on = |at: i32, side: i32| at.clamp(0, (side - 1).max(0));
        let point = [on(x, widget.width()), on(y - 1, widget.height())];
        let [left, top] = point;
        popover.set_pointing_to(Some(&gdk::Rectangle::new(left, top, 1, 1)));
        popover.set_offset(x - left, y - 1 - top);
    }

    fn window(self: &Rc<Self>, shown: &Rc<Shown>, window: &gtk::Window, hold: &Rc<Hold>) {
        let id = shown.guest.borrow().id;
        window.connect_close_request({
            let this = Rc::downgrade(self);
            move |_| {
                if let Some(this) = this.upgrade() {
                    this.control(id, WindowControl::Close);
                }
                glib::Propagation::Stop
            }
        });
        window.connect_is_active_notify({
            let (this, hold) = (Rc::downgrade(self), Rc::downgrade(hold));
            move |window| {
                let Some(this) = this.upgrade() else {
                    return;
                };
                if window.is_active() {
                    this.focus(id);
                } else {
                    // Another of the guest's windows may take the focus next.
                    let this = Rc::downgrade(&this);
                    glib::idle_add_local_once(move || {
                        if let Some(this) = this.upgrade() {
                            this.blur();
                        }
                    });
                }
                if let Some(hold) = hold.upgrade() {
                    hold.update();
                }
            }
        });
        let release = Rc::downgrade(hold);
        keyboard(
            window,
            self.id,
            Rc::clone(&self.send),
            Rc::new(|| KeysTo::Guest),
            move || {
                if let Some(hold) = release.upgrade() {
                    hold.release();
                }
            },
        );
        shown.pane.on_resize({
            let (this, shown) = (Rc::downgrade(self), Rc::downgrade(shown));
            move |width, height| {
                if let (Some(this), Some(shown)) = (this.upgrade(), shown.upgrade()) {
                    this.resized(&shown, (width, height));
                }
            }
        });
        if let Some(app) = self.app.upgrade() {
            let (this, shown) = (Rc::downgrade(self), Rc::downgrade(shown));
            files::accept(&app, self.id, &window.child().unwrap(), move |x, y| {
                let (this, shown) = (this.upgrade()?, shown.upgrade()?);
                let at = shown.guest_point(x, y)?;
                let (id, head) = {
                    let guest = shown.guest.borrow();
                    (guest.id, guest.head)
                };
                if !this.reaches(id, at) {
                    this.raise(id, at);
                    return None;
                }
                Some((head, at[0] as u32, at[1] as u32))
            });
        }
    }

    /// The user went to the window `id`.
    fn focus(&self, id: u64) {
        if !self.has_focus.replace(true) {
            (self.send)(Request::Focus {
                id: self.id,
                focused: true,
            });
        }
        if self.opening.get().is_some() {
            return;
        }
        let asked = self.asked.get().map(|(asked, _)| asked);
        if asked.or(self.focused.get()) != Some(id) {
            self.asked.set(Some((id, Instant::now() + RAISE)));
            self.control(id, WindowControl::Activate);
        }
    }

    fn present(&self, id: u64) {
        let shown = self.windows.borrow().get(&id).cloned();
        if let Some(window) = shown.as_ref().and_then(|shown| shown.window())
            && !window.is_active()
        {
            window.present();
        }
    }

    fn blur(&self) {
        if self.has_focus.get() && self.active().is_none() {
            self.has_focus.set(false);
            self.let_go();
            (self.send)(Request::Focus {
                id: self.id,
                focused: false,
            });
        }
    }

    fn active(&self) -> Option<u64> {
        let windows = self.windows.borrow();
        let mut windows = windows.iter();
        windows
            .find(|(_, shown)| shown.window().is_some_and(|window| window.is_active()))
            .map(|(&id, _)| id)
    }

    /// Releases what the guest's keyboard and buttons hold.
    fn let_go(&self) {
        self.pointing.buttons.set(0);
        self.press.take();
        self.waiting.take();
        (self.send)(Request::Release { id: self.id });
    }

    /// Follows the focus from one of the guest's windows to another, as when
    /// a program brings one forward, while the user is in the guest.
    fn follow_focus(&self) {
        let focused = (self.listed.borrow().iter().flatten())
            .find(|window| window.focused && window.kind == WindowKind::Normal)
            .map(|window| window.id);
        if let Some((asked, until)) = self.asked.get() {
            if focused != Some(asked) && Instant::now() < until {
                return;
            }
            self.asked.set(None);
        }
        if self.focused.replace(focused) == focused || !self.has_focus.get() {
            return;
        }
        if let Some(focused) = focused {
            self.present(focused);
        }
    }

    /// GTK laid the window's picture out at `size`: the guest's, or one the
    /// user or the desktop gave it, which the guest's window then takes.
    fn resized(self: &Rc<Self>, shown: &Rc<Shown>, size: (i32, i32)) {
        let Some(window) = shown.window() else {
            return;
        };
        if shown.size.replace(size) == size {
            return;
        }
        if shown.guest.borrow().maximized && window.is_maximized() {
            // What the desktop leaves a maximized window is what the guest's
            // may fill.
            if let Some(monitor) =
                (self.app.upgrade()).and_then(|app| Monitor::of(&app, &shown.pane))
            {
                let pixels = [size.0, size.1].map(|points| f64::from(points) * monitor.scale);
                self.offer(pixels, monitor.refresh);
            }
            return;
        }
        if window.is_fullscreen() {
            return;
        }
        shown.resized.set(Some(Instant::now()));
        if shown.telling.replace(true) {
            return;
        }
        let (this, shown) = (Rc::downgrade(self), Rc::downgrade(shown));
        glib::timeout_add_local_once(PACE, move || {
            let (Some(this), Some(shown)) = (this.upgrade(), shown.upgrade()) else {
                return;
            };
            shown.telling.set(false);
            this.tell_size(&shown);
            let this = Rc::downgrade(&this);
            glib::timeout_add_local_once(SETTLE + PACE, move || {
                if let Some(this) = this.upgrade() {
                    this.place();
                }
            });
        });
    }

    fn tell_size(&self, shown: &Shown) {
        let (id, frame, rim) = {
            let guest = shown.guest.borrow();
            (guest.id, guest.frame, rim(&guest))
        };
        let (width, height) = shown.size.get();
        let pixels =
            |points: i32| (f64::from(points) / shown.scale.get()).round().max(1.0) as u32 + 2 * rim;
        let frame = Rect {
            width: pixels(width),
            height: pixels(height),
            ..frame
        };
        let room = self.display().map_or([u32::MAX >> 1; 2], |(_, size)| size);
        self.move_to(id, frame, room);
    }

    fn picked(&self, pick: Pick) {
        self.dismiss_tray();
        match pick {
            Pick::Application(application) => (self.send)(Request::Launch {
                id: self.id,
                application,
            }),
            Pick::Window(window) => {
                self.control(window, WindowControl::Activate);
                self.present(window);
            }
            Pick::Tray(icon, click, place) => self.click_tray(icon, click, place),
        }
    }
}

/// Whether the guest's window shows as a popover: a menu, or the window a
/// notification-area icon opened for one.
fn transient(window: &Window, tray: Option<u64>) -> bool {
    matches!(
        window.kind,
        WindowKind::Menu | WindowKind::Popup | WindowKind::Tooltip
    ) || tray == Some(window.id)
}

/// Rounds a widget as the guest rounds its window.
fn round(widget: &impl IsA<gtk::Widget>, radius: u16, scale: f64) {
    let points = f64::from(radius) * scale;
    for (class, rounded) in [("round", points >= 6.0), ("rounded", points > 0.0)] {
        if rounded {
            widget.add_css_class(class);
        } else {
            widget.remove_css_class(class);
        }
    }
}

fn cursor(shape: PointerShape) -> &'static str {
    match shape {
        PointerShape::Arrow => "default",
        PointerShape::Text => "text",
        PointerShape::Hand => "pointer",
        PointerShape::Cross => "crosshair",
        PointerShape::Wait => "wait",
        PointerShape::NotAllowed => "not-allowed",
        PointerShape::Move => "move",
        PointerShape::ResizeVertical => "ns-resize",
        PointerShape::ResizeHorizontal => "ew-resize",
        PointerShape::ResizeDown => "nwse-resize",
        PointerShape::ResizeUp => "nesw-resize",
        PointerShape::Hidden => "none",
    }
}
