//! What the console says over the machine's picture: what the machine is
//! doing, that it has no display, or that the guest sends no picture or
//! turned a display off, once that has lasted.
use crate::{app::App, i18n::gettext, screen::Screen};
use adw::prelude::*;
use gtk::{gdk, glib};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    time::Duration,
};
use thufur_manager::{MachineView, session::Status};

/// How long the guest's own darkness lasts before the console says so,
/// longer than the gaps of a change of mode or of firmware starting.
const GRACE: Duration = Duration::from_secs(1);

#[derive(Default, Eq, PartialEq)]
enum Signal {
    #[default]
    On,
    None,
    /// The displays the guest turned off.
    Off(Vec<u32>),
}

/// The signal with what starts its grace again: a reset takes the display
/// away for the firmware rather than for the guest, and a machine the guest
/// put to sleep is dark at once.
#[derive(Default, Eq, PartialEq)]
struct Dark {
    signal: Signal,
    resets: u64,
    asleep: bool,
}

pub struct Notices {
    pub overlay: gtk::Overlay,
    screen: Screen,
    main: Notice,
    heads: RefCell<BTreeMap<u32, Notice>>,
    /// Set while a notice other than the signal's shows.
    told: Cell<bool>,
    dark: RefCell<Dark>,
    lasted: Cell<bool>,
    clock: RefCell<Option<glib::SourceId>>,
    /// Why no picture comes, if the display itself failed.
    error: RefCell<Option<String>>,
    state: Cell<(u64, bool)>,
}

impl Notices {
    pub fn new(screen: &Screen) -> Rc<Self> {
        let overlay = gtk::Overlay::builder().child(screen).build();
        let main = Notice::new();
        overlay.add_overlay(&main.shade);
        let notices = Rc::new(Self {
            overlay,
            screen: screen.clone(),
            main,
            heads: RefCell::default(),
            told: Cell::default(),
            dark: RefCell::default(),
            lasted: Cell::default(),
            clock: RefCell::default(),
            error: RefCell::default(),
            state: Cell::default(),
        });
        let this = Rc::downgrade(&notices);
        (notices.overlay).connect_get_child_position(move |_, child| {
            let this = this.upgrade()?;
            let heads = this.heads.borrow();
            let (head, _) = heads.iter().find(|(_, notice)| *child == notice.shade)?;
            let place = this.screen.place(*head)?;
            Some(gdk::Rectangle::new(
                place.x().round() as i32,
                place.y().round() as i32,
                place.width().round() as i32,
                place.height().round() as i32,
            ))
        });
        notices
    }

    pub fn follow(self: &Rc<Self>, app: &App, view: &MachineView) {
        let state = &view.state;
        let activity = (app.operation(view.machine.config.id))
            .and_then(|operation| operation.activity())
            .or(match state.status {
                Status::Starting | Status::Saving => Some(crate::model::status(state.status)),
                _ => None,
            });
        let told = if let Some(activity) = activity {
            self.main.show(None, activity, None);
            true
        } else if !view.machine.config.graphics.enabled {
            let address = state.address().map(String::as_str);
            (self.main).show(Some(Symbol::Display), gettext("No Display"), address);
            true
        } else {
            false
        };
        self.told.set(told);
        self.error.replace(state.display_error.clone());
        self.state.set((state.resets, state.asleep));
        self.follow_picture();
    }

    /// Follows what the screen shows now.
    pub fn follow_picture(self: &Rc<Self>) {
        let heads = self.screen.heads();
        let off: Vec<u32> = (heads.iter())
            .filter(|(.., off)| *off)
            .map(|&(head, ..)| head)
            .collect();
        let (resets, asleep) = self.state.get();
        let signal = if self.told.get() {
            Signal::On
        } else if asleep || heads.is_empty() {
            Signal::None
        } else if off.is_empty() {
            Signal::On
        } else {
            Signal::Off(off)
        };
        let dark = Dark {
            signal,
            resets,
            asleep,
        };
        if *self.dark.borrow() != dark {
            if let Some(clock) = self.clock.take() {
                clock.remove();
            }
            let lasted = dark.signal == Signal::On || dark.asleep;
            self.lasted.set(lasted);
            self.dark.replace(dark);
            if !lasted {
                let this = Rc::downgrade(self);
                self.clock
                    .replace(Some(glib::timeout_add_local_once(GRACE, move || {
                        if let Some(this) = this.upgrade() {
                            this.clock.take();
                            this.lasted.set(true);
                            this.show();
                        }
                    })));
            }
        }
        self.show();
    }

    fn show(&self) {
        let dark = self.dark.borrow();
        let signal = if self.lasted.get() {
            &dark.signal
        } else {
            &Signal::On
        };
        if *signal == Signal::None {
            let error = self.error.borrow();
            (self.main).show(Some(Symbol::Signal), gettext("No Signal"), error.as_deref());
        } else if !self.told.get() {
            self.main.shade.set_visible(false);
        }
        let off: &[u32] = match signal {
            Signal::Off(heads) => heads,
            _ => &[],
        };
        let mut heads = self.heads.borrow_mut();
        heads.retain(|head, notice| {
            let kept = off.contains(head);
            if !kept {
                self.overlay.remove_overlay(&notice.shade);
            }
            kept
        });
        for &head in off {
            heads.entry(head).or_insert_with(|| {
                let notice = Notice::new();
                notice.show(Some(Symbol::Signal), gettext("Display Off"), None);
                self.overlay.add_overlay(&notice.shade);
                notice
            });
        }
        drop(heads);
        if !off.is_empty() {
            self.overlay.queue_allocate();
        }
    }
}

#[derive(Clone, Copy)]
enum Symbol {
    Display,
    /// Stands for the picture, which it covers.
    Signal,
}

/// A notice in the middle of what it is about, which takes no input: a key
/// or a click may be what wakes the guest.
struct Notice {
    shade: adw::Bin,
    icon: gtk::Image,
    spinner: gtk::Spinner,
    title: gtk::Label,
    detail: gtk::Label,
}

impl Notice {
    fn new() -> Self {
        let icon = gtk::Image::builder()
            .icon_name("video-display-symbolic")
            .pixel_size(32)
            .build();
        let spinner = gtk::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .build();
        let title = gtk::Label::builder().css_classes(["heading"]).build();
        let detail = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["osd", "notice"])
            .build();
        card.append(&icon);
        card.append(&spinner);
        card.append(&title);
        card.append(&detail);
        let shade = adw::Bin::builder()
            .child(&card)
            .can_target(false)
            .visible(false)
            .build();
        Self {
            shade,
            icon,
            spinner,
            title,
            detail,
        }
    }

    /// Shows `title` with a symbol, or a spinner without one, and `detail`
    /// under it.
    fn show(&self, symbol: Option<Symbol>, title: &str, detail: Option<&str>) {
        self.icon.set_visible(symbol.is_some());
        self.spinner.set_visible(symbol.is_none());
        self.title.set_label(title);
        self.detail.set_visible(detail.is_some());
        self.detail.set_label(detail.unwrap_or_default());
        if matches!(symbol, Some(Symbol::Signal)) {
            self.shade.add_css_class("dark-screen");
        } else {
            self.shade.remove_css_class("dark-screen");
        }
        self.shade.set_visible(true);
    }
}
