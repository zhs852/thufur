//! The sizes the console offers the guest's displays. While the machine
//! adjusts its resolution, that is the window's size, shared by the displays
//! as they share it now, and a size the guest did not take is offered again.
//! Otherwise it is the monitor's, once, which leaves the resolution chosen
//! in the guest alone.
use super::send;
use crate::{app::App, screen::Screen};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::{Rc, Weak},
    time::Duration,
};
use thufur_manager::{
    MachineView, Request,
    config::{Config, Guest},
    display::Info,
};
use uuid::Uuid;

/// How long the window's size settles before the guest is offered it.
const SETTLE: Duration = Duration::from_millis(250);
/// How long the guest has to take a size, and how often it is offered again.
const TAKE: Duration = Duration::from_secs(2);
const ATTEMPTS: u32 = 3;
/// The refresh offered where the monitor gives none, in millihertz.
const REFRESH: u32 = 60_000;
const LARGEST: f64 = 8192.0;

pub struct Sizes {
    app: Weak<App>,
    id: Uuid,
    screen: Screen,
    automatic: bool,
    /// The smallest size worth offering: Windows keeps a smaller one, even
    /// one a window had only in passing.
    smallest: [u32; 2],
    /// Whether seamless mode decides the sizes instead.
    paused: Cell<bool>,
    /// Whether something in the guest takes the sizes offered.
    taken: Cell<bool>,
    /// The displays the guest had when they were last offered sizes.
    heads: RefCell<Vec<u32>>,
    offered: RefCell<BTreeMap<u32, Info>>,
    settling: RefCell<Option<glib::SourceId>>,
    repeating: RefCell<Option<glib::SourceId>>,
}

/// What a surface's monitor offers a guest: its size in the guest's pixels,
/// its refresh, and how many pixels a point of the surface takes.
pub struct Monitor {
    pub size: [f64; 2],
    pub refresh: u32,
    pub scale: f64,
}

impl Monitor {
    /// The monitor `widget` is on, in its own pixels, or in points unless
    /// the preferences ask for the physical resolution.
    pub fn of(app: &App, widget: &impl IsA<gtk::Widget>) -> Option<Self> {
        let surface = widget.native()?.surface()?;
        let physical = app.settings.borrow().use_physical_resolution;
        let scale = if physical { surface.scale() } else { 1.0 };
        let monitor = surface.display().monitor_at_surface(&surface)?;
        let area = monitor.geometry();
        let refresh = monitor.refresh_rate();
        Some(Self {
            size: [area.width(), area.height()].map(|points| f64::from(points) * scale),
            refresh: u32::try_from(refresh)
                .ok()
                .filter(|&refresh| refresh > 0)
                .unwrap_or(REFRESH),
            scale,
        })
    }
}

/// Whether the guest's displays follow the window's size.
pub fn automatic(config: &Config) -> bool {
    config.graphics.resizes() && config.guest.kind != Guest::BlackBerry10
}

/// The smallest size worth offering `guest`.
pub fn smallest(guest: Guest) -> [u32; 2] {
    if guest == Guest::Windows {
        [800, 600]
    } else {
        [1, 1]
    }
}

pub fn info(head: u32, size: [f64; 2], refresh: u32, smallest: [u32; 2]) -> Info {
    let bounded = |pixels: f64, least: u32| pixels.round().clamp(f64::from(least), LARGEST) as u32;
    Info {
        head,
        width: bounded(size[0], smallest[0]),
        height: bounded(size[1], smallest[1]),
        refresh,
    }
}

impl Sizes {
    pub fn new(app: &Rc<App>, view: &MachineView, screen: &Screen) -> Rc<Self> {
        let config = &view.machine.config;
        let sizes = Rc::new(Self {
            app: Rc::downgrade(app),
            id: config.id,
            screen: screen.clone(),
            automatic: automatic(config),
            smallest: smallest(config.guest.kind),
            paused: Cell::default(),
            taken: Cell::default(),
            heads: RefCell::default(),
            offered: RefCell::default(),
            settling: RefCell::default(),
            repeating: RefCell::default(),
        });
        let this = Rc::downgrade(&sizes);
        screen.on_resize(move |_, _| {
            if let Some(this) = this.upgrade() {
                this.settle();
            }
        });
        sizes
    }

    pub fn follow(&self, view: &MachineView) {
        let state = &view.state;
        let thufur = state.native_display_active
            && state.tools.as_ref().is_some_and(|tools| tools.resolution);
        let vmware = (state.vmware_tools.as_ref()).is_some_and(|tools| tools.resolution);
        self.taken.set(thufur || vmware);
    }

    /// Offers sizes to displays the guest turned on since.
    pub fn follow_heads(self: &Rc<Self>) {
        let heads: Vec<u32> = (self.screen.heads().iter())
            .map(|&(head, ..)| head)
            .collect();
        if *self.heads.borrow() != heads {
            self.settle();
        }
    }

    /// Leaves the guest's sizes to seamless mode, or offers them anew after
    /// it.
    pub fn pause(self: &Rc<Self>, paused: bool) {
        if self.paused.replace(paused) != paused {
            self.offered.borrow_mut().clear();
            self.settle();
        }
    }

    fn settle(self: &Rc<Self>) {
        let this = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(this) = this.upgrade() {
                this.settling.take();
                this.offer();
            }
        });
        if let Some(source) = self.settling.replace(Some(source)) {
            source.remove();
        }
    }

    fn offer(self: &Rc<Self>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let Some(monitor) = Monitor::of(&app, &self.screen).filter(|_| !self.paused.get()) else {
            return;
        };
        let window = [self.screen.width(), self.screen.height()]
            .map(|points| f64::from(points) * monitor.scale);
        let desktop = self.screen.desktop().map(|pixels| pixels as f64);
        let mut heads = self.screen.heads();
        *self.heads.borrow_mut() = heads.iter().map(|&(head, ..)| head).collect();
        if heads.is_empty() {
            heads.push((0, [0; 2], false));
        }
        let mut changed = false;
        for (head, size, _) in heads {
            let offered = self.offered.borrow().get(&head).copied();
            if !self.automatic && offered.is_some() {
                continue;
            }
            let share = |axis: usize| match desktop[axis] {
                0.0 => window[axis],
                pixels => window[axis] * f64::from(size[axis]) / pixels,
            };
            let size = if self.automatic {
                [share(0), share(1)]
            } else {
                monitor.size
            };
            let next = info(head, size, monitor.refresh, self.smallest);
            if offered.is_none_or(|offered| !same(offered, next)) {
                self.offered.borrow_mut().insert(head, next);
                self.send(&app, next);
                changed = true;
            }
        }
        if changed && self.automatic && self.taken.get() {
            self.repeat(1);
        }
    }

    /// Offers again, `attempt` times so far, the sizes the guest has not
    /// taken. A monitor's mode is new to the guest only if it differs, so
    /// each differs in a refresh no one can see.
    fn repeat(self: &Rc<Self>, attempt: u32) {
        let this = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(TAKE, move || {
            let Some(this) = this.upgrade() else {
                return;
            };
            this.repeating.take();
            let Some(app) = this.app.upgrade().filter(|_| !this.paused.get()) else {
                return;
            };
            let missed: Vec<Info> = (this.screen.heads().iter())
                .filter_map(|(head, size, _)| {
                    let offered = *this.offered.borrow().get(head)?;
                    (*size != [offered.width, offered.height]).then_some(offered)
                })
                .collect();
            for info in &missed {
                let refresh = info.refresh + attempt;
                this.send(&app, Info { refresh, ..*info });
            }
            if !missed.is_empty() && attempt < ATTEMPTS {
                this.repeat(attempt + 1);
            }
        });
        if let Some(source) = self.repeating.replace(Some(source)) {
            source.remove();
        }
    }

    fn send(&self, app: &App, info: Info) {
        send(app, Request::DisplayInfo { id: self.id, info });
    }
}

fn same(a: Info, b: Info) -> bool {
    [a.width, a.height, a.refresh] == [b.width, b.height, b.refresh]
}
