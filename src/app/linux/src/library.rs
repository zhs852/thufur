//! The library window: the machines, and the packages that could not be
//! read, in a sidebar, and the chosen one's page beside it; a narrow window
//! shows one at a time.
use crate::{
    actions,
    app::{App, ID},
    details::{Details, package_name},
    editor,
    i18n::gettext,
    model::{self, Key, Operation},
    shortcuts,
};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
};
use thufur_manager::{
    Library as Listing, MachineView, UnavailableMachine, draft::INSTALLERS, session::Status,
};
use uuid::Uuid;

pub struct Library {
    pub(crate) window: adw::ApplicationWindow,
    split: adw::NavigationSplitView,
    sidebar: gtk::Stack,
    list: gtk::ListBox,
    search: gtk::SearchEntry,
    rows: RefCell<Vec<Row>>,
    pub details: Details,
    /// The chosen item, whose page shows and whose actions the window
    /// holds. GTK finds a window's groups from every widget in it, but not
    /// always a page's from its header.
    selected: RefCell<Option<Key>>,
    /// Set while the library changes the list, whose selection then is not
    /// the user's.
    updating: Cell<bool>,
    pub(crate) app: Weak<App>,
}

/// A machine's row being dragged, by its ID: a type of its own, which only
/// the list takes.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "ThufurMovedMachine")]
struct Moved(Uuid);

/// Keeps the chosen machine for the next time the app opens.
fn remember(app: &App, key: &Key) {
    if let Key::Machine(id) = *key
        && app.settings.borrow().selected_machine != Some(id)
    {
        app.keep_settings(|settings| settings.selected_machine = Some(id));
    }
}

struct Row {
    key: Key,
    row: gtk::ListBoxRow,
    icon: gtk::Image,
    name: gtk::Label,
    state: gtk::Label,
    spinner: gtk::Spinner,
    light: gtk::Box,
}

impl Library {
    pub fn new(application: &adw::Application, app: Weak<App>) -> Self {
        let list = gtk::ListBox::builder()
            .css_classes(["navigation-sidebar"])
            .build();
        let search = gtk::SearchEntry::builder()
            .placeholder_text(gettext("Search for a virtual machine…"))
            .build();
        let search_bar = gtk::SearchBar::builder().child(&search).build();
        search_bar.connect_entry(&search);
        let searching = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(gettext("Search"))
            .build();
        searching
            .bind_property("active", &search_bar, "search-mode-enabled")
            .bidirectional()
            .build();
        let add = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(gettext("Add Virtual Machine"))
            .menu_model(&{
                let menu = gio::Menu::new();
                menu.append(Some(gettext("_New Virtual Machine…")), Some("app.new"));
                menu.append(Some(gettext("_Open…")), Some("app.open"));
                menu
            })
            .build();
        let primary = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(gettext("Main Menu"))
            .primary(true)
            .menu_model(&{
                let tools = gio::Menu::new();
                tools.append(Some(gettext("_Preferences")), Some("app.preferences"));
                tools.append(Some(gettext("_Logs")), Some("app.logs"));
                let about = gio::Menu::new();
                about.append(
                    Some(gettext("_Keyboard Shortcuts")),
                    Some("win.show-help-overlay"),
                );
                about.append(Some(gettext("_About Thufur")), Some("app.about"));
                // Only sections draw a separator between them.
                let menu = gio::Menu::new();
                menu.append_section(None, &tools);
                menu.append_section(None, &about);
                menu
            })
            .build();
        let header = adw::HeaderBar::new();
        header.pack_start(&add);
        header.pack_end(&primary);
        header.pack_end(&searching);

        let empty = adw::StatusPage::builder()
            .icon_name(ID)
            .title(gettext("No Virtual Machines"))
            .child(
                &gtk::Button::builder()
                    .label(gettext("_New Virtual Machine…"))
                    .use_underline(true)
                    .action_name("app.new")
                    .halign(gtk::Align::Center)
                    .css_classes(["pill", "suggested-action"])
                    .build(),
            )
            .css_classes(["compact"])
            .build();
        let none = adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title(gettext("No Results Found"))
            .description(gettext("Try a different search."))
            .css_classes(["compact"])
            .build();
        let sidebar = gtk::Stack::new();
        sidebar.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        sidebar.add_named(&gtk::Box::default(), Some("blank"));
        sidebar.add_named(&empty, Some("empty"));
        sidebar.add_named(&none, Some("none"));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&search_bar);
        view.set_content(Some(&sidebar));
        let details = Details::new(app.clone());
        let split = adw::NavigationSplitView::builder()
            .sidebar(&adw::NavigationPage::new(&view, "Thufur"))
            .content(&details.page)
            .min_sidebar_width(260.0)
            .max_sidebar_width(340.0)
            .build();
        let window = adw::ApplicationWindow::builder()
            .application(application)
            .title("Thufur")
            .default_width(860)
            .default_height(600)
            .width_request(360)
            .height_request(294)
            .content(&split)
            .build();
        search_bar.set_key_capture_widget(Some(&window));
        window.set_help_overlay(Some(&shortcuts::window()));
        shortcuts::add(&window, "<Control>f", {
            let searching = searching.clone();
            move || searching.set_active(true)
        });
        let narrow = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 600sp").expect("a valid condition"),
        );
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        window.add_breakpoint(narrow);
        let library = Self {
            window,
            split,
            sidebar,
            list,
            search,
            rows: RefCell::default(),
            details,
            selected: RefCell::default(),
            updating: Cell::new(false),
            app,
        };
        library.connect();
        library
    }

    fn connect(&self) {
        let app = self.app.clone();
        self.list.connect_row_activated(move |_, row| {
            let Some(app) = app.upgrade() else {
                return;
            };
            if let Some(key) = app.library.key(row) {
                app.library.select(&key);
            }
        });
        let app = self.app.clone();
        self.list.connect_row_selected(move |_, row| {
            let Some(app) = app.upgrade() else {
                return;
            };
            let library = &app.library;
            if !library.updating.get()
                && let Some(key) = row.and_then(|row| library.key(row))
            {
                library.choose(&app, &key);
            }
        });
        let app = self.app.clone();
        self.search.connect_search_changed(move |_| {
            if let Some(app) = app.upgrade() {
                app.library.filter();
            }
        });
        let app = self.app.clone();
        self.split.connect_collapsed_notify(move |_| {
            if let Some(app) = app.upgrade() {
                app.library.mark();
                app.library.filter();
            }
        });
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let app = self.app.clone();
        drop.connect_drop(move |_, value, _, _| {
            let (Ok(files), Some(app)) = (value.get::<gdk::FileList>(), app.upgrade()) else {
                return false;
            };
            let paths: Vec<PathBuf> = (files.files().iter())
                .filter_map(|file| file.path())
                .collect();
            let mut packages = (paths.iter())
                .filter(|path| path.extension().is_some_and(|e| e == "thufur"))
                .peekable();
            if packages.peek().is_some() {
                packages.for_each(|package| app.open_package(package.clone(), None));
                return true;
            }
            // An image installs a new machine, unless a dialog asks something
            // already.
            let image = paths.iter().find(|path| {
                let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
                INSTALLERS.iter().any(|&image| extension == image)
            });
            if app.library.window.visible_dialog().is_some() {
                return false;
            }
            if let Some(image) = image {
                editor::set_up(&app, image.clone());
            }
            image.is_some()
        });
        self.window.add_controller(drop);
    }

    pub fn present(&self) {
        self.window.present();
    }

    /// Whether the window shows nowhere, so that nothing needs drawing.
    pub fn suspended(&self) -> bool {
        self.window.is_suspended() || !self.window.is_visible()
    }

    /// Shows the library as it is now, keeping each row and the choice.
    pub fn show(&self, listing: &Listing) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        self.updating.set(true);
        let mut keys = Vec::new();
        {
            let mut machines: Vec<&MachineView> = listing.machines.iter().collect();
            let order = app.settings.borrow().machine_order.clone();
            machines.sort_by_key(|view| {
                let id = view.machine.config.id;
                (order.iter().position(|&placed| placed == id)).unwrap_or(usize::MAX)
            });
            let mut rows = self.rows.borrow_mut();
            for view in machines {
                let key = Key::Machine(view.machine.config.id);
                self.row(&mut rows, &key).machine(&app, view);
                keys.push(key);
            }
            for package in &listing.unavailable {
                let key = Key::Package(package.path.clone());
                self.row(&mut rows, &key).package(package);
                keys.push(key);
            }
            rows.retain(|row| {
                let kept = keys.contains(&row.key);
                if !kept {
                    self.list.remove(&row.row);
                }
                kept
            });
            if !rows.iter().map(|row| &row.key).eq(keys.iter()) {
                rows.sort_by_key(|row| keys.iter().position(|key| *key == row.key));
                for row in rows.iter() {
                    self.list.remove(&row.row);
                    self.list.append(&row.row);
                }
            }
        }
        let gone = self
            .selected
            .borrow()
            .as_ref()
            .is_none_or(|key| !keys.contains(key));
        if gone {
            let last = app.settings.borrow().selected_machine.map(Key::Machine);
            let key = last.filter(|key| keys.contains(key));
            self.selected.replace(key.or(keys.first().cloned()));
            if self.split.is_collapsed() {
                self.split.set_show_content(false);
            }
        }
        self.mark();
        self.updating.set(false);
        self.filter();
        self.present_selected(&app, listing);
    }

    /// Shows the page of the item at `key`, now or once it shows.
    pub fn select(&self, key: &Key) {
        self.selected.replace(Some(key.clone()));
        self.split.set_show_content(true);
        if let Some(app) = self.app.upgrade() {
            remember(&app, key);
            self.show(&app.manager.library());
        }
    }

    /// The user chose the item at `key` in the list.
    fn choose(&self, app: &Rc<App>, key: &Key) {
        self.selected.replace(Some(key.clone()));
        remember(app, key);
        self.present_selected(app, &app.manager.library());
    }

    /// Moves the machine `id` to where `target` is, which makes room for it,
    /// and keeps the order.
    fn place(&self, app: &Rc<App>, id: Uuid, target: Uuid) {
        let mut order = self.machines();
        let at = |id| order.iter().position(|&machine| machine == id);
        let (Some(from), Some(to)) = (at(id), at(target)) else {
            return;
        };
        order.remove(from);
        order.insert(to, id);
        app.keep_settings(|settings| settings.machine_order = order);
        self.show(&app.manager.library());
    }

    /// The machines in the order the list shows them.
    fn machines(&self) -> Vec<Uuid> {
        (self.rows.borrow().iter())
            .filter_map(|row| match row.key {
                Key::Machine(id) => Some(id),
                Key::Package(_) => None,
            })
            .collect()
    }

    /// Lets the user drag the machine's row to another's place, or move it
    /// a place up or down from the keyboard.
    fn reorder(&self, row: &gtk::ListBoxRow, id: Uuid) {
        let source = gtk::DragSource::builder()
            .actions(gdk::DragAction::MOVE)
            .content(&gdk::ContentProvider::for_value(&Moved(id).to_value()))
            .build();
        source.connect_drag_begin({
            let row = row.downgrade();
            move |source, _| {
                source.set_icon(
                    row.upgrade()
                        .map(|row| gtk::WidgetPaintable::new(Some(&row)))
                        .as_ref(),
                    0,
                    0,
                );
            }
        });
        row.add_controller(source);
        let target = gtk::DropTarget::new(Moved::static_type(), gdk::DragAction::MOVE);
        let app = self.app.clone();
        target.connect_drop(move |_, value, _, _| {
            let (Some(app), Ok(Moved(moved))) = (app.upgrade(), value.get()) else {
                return false;
            };
            // The rows move once GTK is done with the drop on them.
            glib::idle_add_local_once(move || {
                app.library.place(&app, moved, id);
            });
            true
        });
        row.add_controller(target);
        let keys = gtk::ShortcutController::new();
        for (trigger, up) in [("<Alt>Up", true), ("<Alt>Down", false)] {
            let (app, row) = (self.app.clone(), row.downgrade());
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::CallbackAction::new(move |_, _| {
                    let Some(app) = app.upgrade() else {
                        return glib::Propagation::Proceed;
                    };
                    let machines = app.library.machines();
                    let next = (machines.iter().position(|&machine| machine == id))
                        .and_then(|at| if up { at.checked_sub(1) } else { Some(at + 1) })
                        .and_then(|at| machines.get(at));
                    if let Some(&next) = next {
                        app.library.place(&app, id, next);
                        if let Some(row) = row.upgrade() {
                            row.grab_focus();
                        }
                    }
                    glib::Propagation::Stop
                })),
            ));
        }
        row.add_controller(keys);
    }

    /// Marks the chosen item's row in the list, where the list shows
    /// beside its page: alone, it only leads to one.
    fn mark(&self) {
        let updating = self.updating.replace(true);
        let collapsed = self.split.is_collapsed();
        self.list.set_selection_mode(if collapsed {
            gtk::SelectionMode::None
        } else {
            gtk::SelectionMode::Single
        });
        let selected = self.selected.borrow().clone();
        let rows = self.rows.borrow();
        let row = (rows.iter()).find(|row| Some(&row.key) == selected.as_ref());
        if !collapsed {
            self.list.select_row(row.map(|row| &row.row));
        }
        self.updating.set(updating);
    }

    /// Shows the chosen item's page and gives the window its actions.
    fn present_selected(&self, app: &Rc<App>, listing: &Listing) {
        let selected = self.selected.borrow().clone();
        match selected.and_then(|key| self.details.show(app, listing, &key)) {
            Some((prefix, group)) => self.window.insert_action_group(prefix, Some(&group)),
            None => self.details.show_empty(),
        }
    }

    /// Shows the rows whose names hold what is searched for, or why none
    /// show. An empty library tells so in the sidebar only where the
    /// sidebar shows alone.
    fn filter(&self) {
        let query = self.search.text().to_lowercase();
        let rows = self.rows.borrow();
        let mut shown = 0;
        for row in rows.iter() {
            let matches = query.is_empty() || row.name.label().to_lowercase().contains(&query);
            row.row.set_visible(matches);
            shown += usize::from(matches);
        }
        self.sidebar
            .set_visible_child_name(match (rows.len(), shown) {
                (0, _) if self.split.is_collapsed() => "empty",
                (0, _) => "blank",
                (_, 0) => "none",
                _ => "list",
            });
    }

    fn key(&self, row: &gtk::ListBoxRow) -> Option<Key> {
        (self.rows.borrow().iter())
            .find(|item| item.row == *row)
            .map(|item| item.key.clone())
    }

    /// The row of the item at `key` among `rows`, made if it is new.
    fn row<'a>(&self, rows: &'a mut Vec<Row>, key: &Key) -> &'a Row {
        let at = match rows.iter().position(|row| row.key == *key) {
            Some(at) => at,
            None => {
                let row = Row::new(key.clone());
                self.context_menu(&row.row, key.clone());
                if let Key::Machine(id) = *key {
                    self.reorder(&row.row, id);
                }
                self.list.append(&row.row);
                rows.push(row);
                rows.len() - 1
            }
        };
        &rows[at]
    }

    /// Opens the item's menu where it is clicked with the secondary button
    /// or held, or from the keyboard with Shift+F10 or the Menu key,
    /// choosing the item first as file managers do.
    fn context_menu(&self, row: &gtk::ListBoxRow, key: Key) {
        let app = self.app.clone();
        let open = move |row: &gtk::ListBoxRow, x: f64, y: f64| {
            let Some(app) = app.upgrade() else {
                return;
            };
            let listing = app.manager.library();
            let menu = match &key {
                Key::Machine(id) => {
                    let Some(view) = listing.machines.iter().find(|v| v.machine.config.id == *id)
                    else {
                        return;
                    };
                    actions::machine_menu(view, false)
                }
                Key::Package(_) => actions::package_menu(),
            };
            app.library.choose(&app, &key);
            app.library.mark();
            let popover = gtk::PopoverMenu::from_model(Some(&menu));
            popover.set_parent(row);
            popover.set_has_arrow(false);
            popover.set_halign(gtk::Align::Start);
            popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            // The chosen item's action runs after the menu closes, and needs
            // the menu still in the window to find its group.
            popover.connect_closed(|popover| {
                let popover = popover.clone();
                glib::idle_add_local_once(move || popover.unparent());
            });
            popover.popup();
        };
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        click.connect_pressed({
            let (row, open) = (row.clone(), open.clone());
            move |_, _, x, y| open(&row, x, y)
        });
        row.add_controller(click);
        let hold = gtk::GestureLongPress::builder().touch_only(true).build();
        hold.connect_pressed({
            let (row, open) = (row.clone(), open.clone());
            move |_, x, y| open(&row, x, y)
        });
        row.add_controller(hold);
        let keys = gtk::ShortcutController::new();
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Shift>F10|Menu"),
            Some(gtk::CallbackAction::new({
                let row = row.clone();
                move |_, _| {
                    open(&row, 12.0, f64::from(row.height()) / 2.0);
                    glib::Propagation::Stop
                }
            })),
        ));
        row.add_controller(keys);
    }
}

impl Row {
    fn new(key: Key) -> Self {
        let icon = gtk::Image::builder().build();
        let name = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let state = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["caption", "dim-label"])
            .build();
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        text.append(&name);
        text.append(&state);
        let spinner = gtk::Spinner::builder()
            .valign(gtk::Align::Center)
            .spinning(true)
            .build();
        let content = gtk::Box::builder()
            .spacing(12)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        let light = gtk::Box::builder()
            .valign(gtk::Align::Center)
            .margin_end(6)
            .css_classes(["status-light"])
            .build();
        content.append(&icon);
        content.append(&text);
        content.append(&spinner);
        content.append(&light);
        Self {
            key,
            row: gtk::ListBoxRow::builder().child(&content).build(),
            icon,
            name,
            state,
            spinner,
            light,
        }
    }

    /// Shows the machine's operating system, with its activity while it has
    /// one, else a light for a state other than stopped, as the macOS app
    /// does.
    fn machine(&self, app: &App, view: &MachineView) {
        let config = &view.machine.config;
        let status = view.state.status;
        self.icon
            .set_icon_name(Some(model::guest_icon(config.guest.kind)));
        self.name.set_label(&config.name);
        let activity = (app.operation(config.id).and_then(Operation::activity)).or(match status {
            Status::Starting | Status::Saving | Status::Stopping => Some(model::status(status)),
            _ => None,
        });
        self.state.set_label(model::guest(config.guest.kind));
        self.spinner.set_visible(activity.is_some());
        self.spinner.set_tooltip_text(activity);
        // The state comes first; a failure, which the page shows anyway,
        // lights the row only when nothing else does.
        let light = match status {
            Status::Paused | Status::Saved => Some(("paused", model::status(status).to_owned())),
            Status::Running => Some(match app.agent_usage(config.id) {
                Some(usage) => ("agent", usage),
                None => ("running", model::status(status).to_owned()),
            }),
            _ => app
                .failure(view)
                .map(|_| ("failed", gettext("Failed").to_owned())),
        }
        .filter(|_| activity.is_none());
        self.light.set_css_classes(&["status-light"]);
        if let Some((class, label)) = &light {
            self.light.add_css_class(class);
            self.light.set_tooltip_text(Some(label));
        }
        self.light.set_visible(light.is_some());
        let state = (activity.map(str::to_owned))
            .or(light.map(|(_, label)| label))
            .unwrap_or_else(|| model::status(status).to_owned());
        self.row
            .update_property(&[gtk::accessible::Property::Description(&state)]);
    }

    fn package(&self, package: &UnavailableMachine) {
        self.icon.set_icon_name(Some("action-unavailable-symbolic"));
        self.name.set_label(&package_name(package));
        self.state.set_label(gettext("Unavailable"));
        self.spinner.set_visible(false);
        self.light.set_visible(false);
        self.row
            .reset_property(gtk::AccessibleProperty::Description);
    }
}
