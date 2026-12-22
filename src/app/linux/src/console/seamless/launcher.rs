//! What the console's window shows in seamless mode, when the guest's
//! taskbar does not show: its running windows, what it can open, and its
//! notification area.
use crate::i18n::gettext;
use adw::prelude::*;
use gtk::{gdk, glib, pango};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use thufur_manager::{
    Manager,
    guest::{TrayClick, Window, WindowKind},
    session::State,
};
use uuid::Uuid;

/// What the user picked.
pub enum Pick {
    Application(u32),
    Window(u64),
    /// A notification-area icon, whose menu shows at the widget.
    Tray(u32, TrayClick, gtk::Widget),
}

pub struct Launcher {
    pub page: gtk::Box,
    search: gtk::SearchEntry,
    pages: gtk::Stack,
    running: Tiles<u64>,
    applications: Tiles<u32>,
    tray: gtk::Box,
    picked: Rc<dyn Fn(Pick)>,
    /// The state's numbers for what shows.
    seen: Cell<Option<[u64; 3]>>,
}

impl Launcher {
    pub fn new(picked: impl Fn(Pick) + 'static) -> Rc<Self> {
        let picked: Rc<dyn Fn(Pick)> = Rc::new(picked);
        let search = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search applications…"))
            .hexpand(true)
            .build();
        let tray = gtk::Box::builder().spacing(2).build();
        let top = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        top.append(&search);
        top.append(&tray);
        let running = Tiles::new(gettext("Running"), {
            let picked = Rc::clone(&picked);
            move |id| picked(Pick::Window(id))
        });
        let applications = Tiles::new(gettext("Applications"), {
            let picked = Rc::clone(&picked);
            move |id| picked(Pick::Application(id))
        });
        let lists = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .margin_start(12)
            .margin_end(12)
            .margin_top(6)
            .margin_bottom(12)
            .build();
        lists.append(&running.section);
        lists.append(&applications.section);
        let pages = gtk::Stack::builder().vexpand(true).build();
        pages.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&lists)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
            Some("list"),
        );
        pages.add_named(
            &gtk::Spinner::builder()
                .spinning(true)
                .width_request(32)
                .height_request(32)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .build(),
            Some("wait"),
        );
        pages.add_named(
            &adw::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title(gettext("No Results Found"))
                .description(gettext("Try a different search."))
                .css_classes(["compact"])
                .build(),
            Some("none"),
        );
        let page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        page.append(&top);
        page.append(&pages);
        let launcher = Rc::new(Self {
            page,
            search,
            pages,
            running,
            applications,
            tray,
            picked,
            seen: Cell::default(),
        });
        let this = Rc::downgrade(&launcher);
        launcher.search.connect_search_changed(move |_| {
            if let Some(this) = this.upgrade() {
                this.filter();
            }
        });
        let this = Rc::downgrade(&launcher);
        launcher.search.connect_activate(move |_| {
            let Some(this) = this.upgrade() else {
                return;
            };
            let first = this.running.first().or(this.applications.first());
            if let Some(first) = first {
                first.emit_clicked();
                this.search.set_text("");
            }
        });
        launcher
    }

    pub fn focus(&self) {
        self.search.grab_focus();
    }

    /// Follows what the guest runs, front-most first.
    pub fn follow_windows(&self, manager: &Manager, id: Uuid, windows: &[Window]) {
        let windows = (windows.iter()).filter(|window| window.kind == WindowKind::Normal);
        self.running.list(
            windows
                .map(|window| (window.id, window.title.clone()))
                .collect(),
        );
        self.show_icons(manager, id);
        self.filter();
    }

    fn show_icons(&self, manager: &Manager, id: Uuid) {
        for icon in manager.window_icons(id) {
            self.running.picture(icon.window, &icon.icon);
        }
    }

    pub fn follow(&self, manager: &Manager, id: Uuid, state: &State) {
        let now = [state.applications, state.window_icons, state.tray];
        let before = self.seen.replace(Some(now));
        let changed = |at: usize| before.is_none_or(|before| before[at] != now[at]);
        if changed(0) {
            let applications = manager.applications(id);
            self.applications.list(
                (applications.iter())
                    .map(|application| (application.id, application.name.clone()))
                    .collect(),
            );
            for application in &applications {
                if let Some(icon) = &application.icon {
                    self.applications.picture(application.id, icon);
                }
            }
            self.filter();
        }
        if changed(1) {
            self.show_icons(manager, id);
        }
        if changed(2) {
            self.show_tray(manager, id);
        }
    }

    fn filter(&self) {
        let search = self.search.text().to_lowercase();
        let running = self.running.filter(&search);
        let applications = self.applications.filter(&search);
        self.pages
            .set_visible_child_name(if running || applications {
                "list"
            } else if search.is_empty() {
                "wait"
            } else {
                "none"
            });
    }

    /// The icons the guest keeps on its taskbar, then those it hides.
    fn show_tray(&self, manager: &Manager, id: Uuid) {
        while let Some(child) = self.tray.first_child() {
            self.tray.remove(&child);
        }
        let mut icons = manager.tray(id);
        icons.sort_by_key(|icon| !icon.promoted);
        for icon in icons {
            let Some(image) = icon.image.as_deref().and_then(texture) else {
                continue;
            };
            let button = gtk::Button::builder()
                .child(&gtk::Image::from_paintable(Some(&image)))
                .tooltip_text(&icon.tip)
                .css_classes(["flat"])
                .build();
            button.update_property(&[gtk::accessible::Property::Label(&icon.tip)]);
            // The guest's programs tell a double click from two clicks, which
            // a button does not.
            let click = gtk::GestureClick::builder()
                .button(0)
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            // The menu hangs from here, since what hangs from the button gives
            // it the menu's clicks too.
            let place = gtk::Box::default();
            place.append(&button);
            click.connect_released({
                let (picked, place) = (Rc::clone(&self.picked), place.downgrade());
                move |click, presses, _, _| {
                    let kind = match (click.current_button(), presses) {
                        (gdk::BUTTON_SECONDARY, _) => TrayClick::Right,
                        (gdk::BUTTON_PRIMARY, 2) => TrayClick::Double,
                        (gdk::BUTTON_PRIMARY, _) => TrayClick::Left,
                        _ => return,
                    };
                    if let Some(place) = place.upgrade() {
                        picked(Pick::Tray(icon.id, kind, place.upcast()));
                    }
                }
            });
            button.add_controller(click);
            self.tray.append(&place);
        }
    }
}

/// A heading over a grid of icons with their names.
struct Tiles<Id> {
    section: gtk::Box,
    grid: gtk::FlowBox,
    picked: Rc<dyn Fn(Id)>,
    tiles: RefCell<Vec<Tile<Id>>>,
}

struct Tile<Id> {
    id: Id,
    button: gtk::Button,
    image: gtk::Image,
    label: gtk::Label,
    child: gtk::FlowBoxChild,
}

impl<Id: Copy + Eq + 'static> Tiles<Id> {
    fn new(title: &str, picked: impl Fn(Id) + 'static) -> Self {
        let section = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .visible(false)
            .build();
        section.append(
            &gtk::Label::builder()
                .label(title)
                .halign(gtk::Align::Start)
                .css_classes(["heading"])
                .build(),
        );
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .valign(gtk::Align::Start)
            .column_spacing(6)
            .row_spacing(6)
            .min_children_per_line(3)
            .max_children_per_line(12)
            .css_classes(["tiles"])
            .build();
        section.append(&grid);
        Self {
            section,
            grid,
            picked: Rc::new(picked),
            tiles: RefCell::default(),
        }
    }

    /// Lists `items`, keeping the tiles of those that stay.
    fn list(&self, items: Vec<(Id, String)>) {
        let mut tiles = self.tiles.borrow_mut();
        let same = (tiles.iter().map(|tile| tile.id)).eq(items.iter().map(|(id, _)| *id));
        if !same {
            let mut before = std::mem::take(&mut *tiles);
            self.grid.remove_all();
            for (id, _) in &items {
                let kept = before.iter().position(|tile| tile.id == *id);
                let tile = kept.map_or_else(|| self.tile(*id), |at| before.swap_remove(at));
                self.grid.append(&tile.child);
                tiles.push(tile);
            }
        }
        for (tile, (_, name)) in tiles.iter().zip(items) {
            if tile.label.label() != name {
                tile.label.set_label(&name);
                tile.button.set_tooltip_text(Some(&name));
            }
        }
    }

    fn tile(&self, id: Id) -> Tile<Id> {
        let image = gtk::Image::builder()
            .icon_name("application-x-executable-symbolic")
            .pixel_size(48)
            .build();
        let label = gtk::Label::builder()
            .ellipsize(pango::EllipsizeMode::End)
            // Every tile is as wide as the next, so the two grids line up.
            .max_width_chars(1)
            .css_classes(["body"])
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .build();
        content.append(&image);
        content.append(&label);
        let button = gtk::Button::builder()
            .child(&content)
            .width_request(128)
            .css_classes(["flat"])
            .build();
        button.connect_clicked({
            let picked = Rc::clone(&self.picked);
            move |_| picked(id)
        });
        // The button takes the focus, not the grid's cell round it.
        let child = gtk::FlowBoxChild::builder()
            .child(&button)
            .focusable(false)
            .build();
        Tile {
            id,
            button,
            image,
            label,
            child,
        }
    }

    /// Shows `icon`, a PNG in Base64, on the tile of `id`, unless it has one.
    fn picture(&self, id: Id, icon: &str) {
        let tiles = self.tiles.borrow();
        if let Some(tile) = tiles.iter().find(|tile| tile.id == id)
            && tile.image.paintable().is_none()
            && let Some(texture) = texture(icon)
        {
            tile.image.set_paintable(Some(&texture));
        }
    }

    /// Shows only what `search` finds, and returns whether that is any.
    fn filter(&self, search: &str) -> bool {
        let mut any = false;
        for tile in self.tiles.borrow().iter() {
            let found = tile.label.label().to_lowercase().contains(search);
            tile.child.set_visible(found);
            any |= found;
        }
        self.section.set_visible(any);
        any
    }

    fn first(&self) -> Option<gtk::Button> {
        (self.tiles.borrow().iter())
            .find(|tile| tile.child.is_visible())
            .map(|tile| tile.button.clone())
    }
}

/// A PNG in Base64, as the manager gives the guest's icons.
pub fn texture(icon: &str) -> Option<gdk::Texture> {
    gdk::Texture::from_bytes(&glib::Bytes::from_owned(glib::base64_decode(icon))).ok()
}
