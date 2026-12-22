//! The library's content page, for the chosen item: for a machine, its name
//! and state in the header with its menu, a banner for its failure, its copy
//! or what slows it, its screen, which starts, restores, resumes or opens it,
//! and what it is made of; for a package that could not be read, why, and a
//! way to try again; for an empty library, a way to make a machine.
use crate::{
    actions,
    app::{App, ID},
    i18n::{gettext, gettext_f},
    model::{self, Key},
};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};
use thufur_manager::{
    Library as Listing, MachineView, UnavailableMachine,
    config::{Medium, Protocol, bundle},
    display::Preview,
    session::Status,
};

/// How often the still follows the screen. The console shows it live; a
/// copy of the whole screen each frame would cost the host for nothing.
const STILL: Duration = Duration::from_secs(60);
/// How soon to look again when a started machine has no picture yet.
const FIRST_STILL: Duration = Duration::from_secs(2);
/// The placeholder's size, a common screen's.
const SCREEN: (i32, i32) = (1280, 800);

pub struct Details {
    pub page: adw::NavigationPage,
    stack: gtk::Stack,
    /// The machine's name over its state.
    title: adw::WindowTitle,
    banner: adw::Banner,
    /// What the banner's button does: dismiss a failure or stop a copy.
    banner_action: Rc<Cell<Option<&'static str>>>,
    /// Opens the console of a machine that has one, as its screen does
    /// while it runs.
    open: gtk::Button,
    more: gtk::MenuButton,
    /// What the menu was made for, so that an update leaves an open menu be.
    menu: RefCell<Option<(Key, Option<Status>, bool)>>,
    /// The machine's screen as it last looked, or a placeholder.
    screen: gtk::AspectFrame,
    shown: gtk::Stack,
    still: gtk::Picture,
    /// The placeholder's guest icon, or its button.
    mark: gtk::Stack,
    icon: gtk::Image,
    /// What the screen does when clicked; a button shows it unless it
    /// opens the console.
    primary: RefCell<Option<&'static str>>,
    start: gtk::Button,
    /// Fades the still under its button.
    scrim: gtk::Box,
    play: gtk::Button,
    groups: gtk::Box,
    package: adw::StatusPage,
    key: RefCell<Option<Key>>,
    status: Cell<Option<Status>>,
    timer: RefCell<Option<glib::SourceId>>,
    capturing: Cell<bool>,
    app: Weak<App>,
}

struct Pixels(Arc<Preview>);

impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        &self.0.pixels
    }
}

impl Details {
    pub fn new(app: Weak<App>) -> Self {
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(gettext("More"))
            .build();
        let open = gtk::Button::builder()
            .label(gettext("_Open"))
            .use_underline(true)
            .action_name("machine.open")
            .build();
        open.add_css_class("suggested-action");
        let title = adw::WindowTitle::new("", "");
        let header = adw::HeaderBar::builder().title_widget(&title).build();
        header.pack_start(&open);
        header.pack_end(&more);

        let banner = adw::Banner::new("");
        let banner_action: Rc<Cell<Option<&'static str>>> = Rc::default();
        banner.connect_button_clicked({
            let action = Rc::clone(&banner_action);
            move |banner| {
                if let Some(name) = action.get() {
                    let _ = banner.activate_action(&format!("machine.{name}"), None);
                }
            }
        });
        let still = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .build();
        let icon = gtk::Image::builder()
            .pixel_size(64)
            .css_classes(["dim-label"])
            .build();
        let start = play_button();
        let mark = gtk::Stack::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        mark.add_named(&icon, Some("icon"));
        mark.add_named(&start, Some("play"));
        let shown = gtk::Stack::new();
        shown.add_named(&mark, Some("placeholder"));
        shown.add_named(&still, Some("still"));
        let play = play_button();
        let overlay = gtk::Overlay::builder()
            .child(&shown)
            .css_classes(["card", "screen"])
            .overflow(gtk::Overflow::Hidden)
            .build();
        let scrim = gtk::Box::builder()
            .css_classes(["scrim"])
            .can_target(false)
            .build();
        overlay.add_overlay(&scrim);
        overlay.add_overlay(&play);
        let screen = gtk::AspectFrame::builder()
            .ratio(ratio(SCREEN))
            .obey_child(false)
            .child(&overlay)
            .build();
        let click = gtk::GestureClick::new();
        let owner = app.clone();
        click.connect_released(move |gesture, _, _, _| {
            let action = owner
                .upgrade()
                .and_then(|app| *app.library.details.primary.borrow());
            if let (Some(widget), Some(action)) = (gesture.widget(), action) {
                let _ = widget.activate_action(action, None);
            }
        });
        overlay.add_controller(click);
        let groups = gtk::Box::new(gtk::Orientation::Vertical, 24);
        let column = gtk::Box::new(gtk::Orientation::Vertical, 24);
        column.append(&screen);
        column.append(&groups);
        let machine = gtk::Box::new(gtk::Orientation::Vertical, 0);
        machine.append(&banner);
        machine.append(&scrolled(&column));

        let package = adw::StatusPage::builder()
            .icon_name("action-unavailable-symbolic")
            .child(
                &gtk::Button::builder()
                    .label(gettext("Try Again"))
                    .action_name("package.reload")
                    .halign(gtk::Align::Center)
                    .css_classes(["pill"])
                    .build(),
            )
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name(ID)
            .title(gettext("No Virtual Machines"))
            .description(gettext(
                "Create a virtual machine, or drop one into this window to open it.",
            ))
            .child(
                &gtk::Button::builder()
                    .label(gettext("_New Virtual Machine…"))
                    .use_underline(true)
                    .action_name("app.new")
                    .halign(gtk::Align::Center)
                    .css_classes(["pill", "suggested-action"])
                    .build(),
            )
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&machine, Some("machine"));
        stack.add_named(&package, Some("package"));
        stack.add_named(&empty, Some("empty"));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&stack));
        let page = adw::NavigationPage::builder()
            .child(&view)
            .title("Thufur")
            .tag("details")
            .build();
        let details = Self {
            page,
            stack,
            title,
            banner,
            banner_action,
            open,
            more,
            menu: RefCell::default(),
            screen,
            shown,
            still,
            mark,
            icon,
            primary: RefCell::default(),
            start,
            scrim,
            play,
            groups,
            package,
            key: RefCell::default(),
            status: Cell::new(None),
            timer: RefCell::default(),
            capturing: Cell::new(false),
            app,
        };
        details.follow();
        details
    }

    /// Takes stills while the page shows, and none once it is gone.
    fn follow(&self) {
        let app = self.app.clone();
        self.page.connect_map(move |_| {
            let Some(app) = app.upgrade() else {
                return;
            };
            let details = &app.library.details;
            details.capture(&app);
            let weak = Rc::downgrade(&app);
            let timer = glib::timeout_add_local(STILL, move || {
                if let Some(app) = weak.upgrade() {
                    app.library.details.capture(&app);
                }
                glib::ControlFlow::Continue
            });
            if let Some(old) = details.timer.replace(Some(timer)) {
                old.remove();
            }
        });
        let app = self.app.clone();
        self.page.connect_unmap(move |_| {
            if let Some(app) = app.upgrade()
                && let Some(timer) = app.library.details.timer.take()
            {
                timer.remove();
            }
        });
    }

    pub fn key(&self) -> Option<Key> {
        self.key.borrow().clone()
    }

    pub fn show_empty(&self) {
        self.key.replace(None);
        self.status.set(None);
        self.page.set_title("Thufur");
        self.title.set_title("");
        self.title.set_subtitle("");
        self.stack.set_visible_child_name("empty");
        self.open.set_visible(false);
        self.more.set_visible(false);
    }

    /// Shows item `key` as `listing` has it, and returns the actions its
    /// page names, which the window takes; nothing once it is gone.
    pub fn show(
        &self,
        app: &Rc<App>,
        listing: &Listing,
        key: &Key,
    ) -> Option<(&'static str, gio::SimpleActionGroup)> {
        let same = self.key.borrow().as_ref() == Some(key);
        if !same {
            self.key.replace(Some(key.clone()));
            self.status.set(None);
            self.show_placeholder();
        }
        self.more.set_visible(true);
        match key {
            Key::Machine(id) => {
                let view = (listing.machines.iter()).find(|v| v.machine.config.id == *id)?;
                Some(("machine", self.machine(app, view)))
            }
            Key::Package(path) => {
                let package = (listing.unavailable.iter()).find(|p| p.path == *path)?;
                Some(("package", self.unavailable(app, package)))
            }
        }
    }

    fn machine(&self, app: &Rc<App>, view: &MachineView) -> gio::SimpleActionGroup {
        let config = &view.machine.config;
        let status = view.state.status;
        let state = app.state_label(view);
        self.page.set_title(&config.name);
        self.title.set_title(&config.name);
        self.title.set_subtitle(&state);
        self.stack.set_visible_child_name("machine");
        let (label, action) = match status {
            Status::Stopped => (gettext("Start"), "machine.start"),
            Status::Saved => (gettext("Restore"), "machine.restore"),
            Status::Paused => (gettext("Resume"), "machine.resume"),
            _ => (gettext("Open"), "machine.open"),
        };
        self.primary.replace(Some(action));
        let button = (action != "machine.open").then_some(action);
        for play in [&self.start, &self.play] {
            play.set_action_name(button);
            play.set_tooltip_text(Some(label));
        }
        self.screen.set_tooltip_text(Some(label));
        self.open.set_visible(status.active());
        self.icon
            .set_icon_name(Some(model::guest_icon(config.guest.kind)));
        let shape = (Key::Machine(config.id), Some(status), view.linked);
        if self.menu.borrow().as_ref() != Some(&shape) {
            self.more
                .set_menu_model(Some(&actions::machine_menu(view, true)));
            self.menu.replace(Some(shape));
        }
        self.banner(app, view);
        let changed = self.status.replace(Some(status)) != Some(status);
        if status == Status::Saved {
            if changed {
                self.saved_still(view);
            }
        } else if !status.active() {
            self.show_placeholder();
        } else if changed {
            self.capture(app);
        }
        self.arrange();
        if matches!(status, Status::Paused | Status::Saving | Status::Saved) {
            self.shown.add_css_class("grayscale");
        } else {
            self.shown.remove_css_class("grayscale");
        }
        self.groups(view);
        actions::machine(app, view)
    }

    fn unavailable(&self, app: &Rc<App>, package: &UnavailableMachine) -> gio::SimpleActionGroup {
        let name = package_name(package);
        self.page.set_title(&name);
        self.title.set_title("");
        self.title.set_subtitle("");
        self.open.set_visible(false);
        self.package.set_title(&name);
        self.package
            .set_description(Some(&glib::markup_escape_text(&package.error)));
        self.stack.set_visible_child_name("package");
        let shape = (Key::Package(package.path.clone()), None, false);
        if self.menu.borrow().as_ref() != Some(&shape) {
            self.more.set_menu_model(Some(&actions::package_menu()));
            self.menu.replace(Some(shape));
        }
        actions::package(app, package)
    }

    /// Copies the running machine's screen into the still, away from the
    /// main thread, unless the window shows nowhere.
    fn capture(&self, app: &Rc<App>) {
        let Some(Key::Machine(id)) = self.key() else {
            return;
        };
        if !self.status.get().is_some_and(Status::active)
            || app.library.suspended()
            || self.capturing.replace(true)
        {
            return;
        }
        let manager = Arc::clone(&app.manager);
        let app = Rc::downgrade(app);
        glib::spawn_future_local(async move {
            let preview = gio::spawn_blocking(move || manager.preview(id))
                .await
                .ok()
                .flatten();
            let Some(app) = app.upgrade() else {
                return;
            };
            let details = &app.library.details;
            details.capturing.set(false);
            if details.key() != Some(Key::Machine(id))
                || !details.status.get().is_some_and(Status::active)
            {
                return;
            }
            match preview.filter(|p| p.width > 0 && p.height > 0) {
                Some(preview) => details.set_still(preview),
                None if details.page.is_mapped() => {
                    let app = Rc::downgrade(&app);
                    glib::timeout_add_local_once(FIRST_STILL, move || {
                        if let Some(app) = app.upgrade() {
                            app.library.details.capture(&app);
                        }
                    });
                }
                None => {}
            }
        });
    }

    /// The picture saved with the machine's state, which a machine without a
    /// display lacks.
    fn saved_still(&self, view: &MachineView) {
        let path = view.machine.path.join(bundle::SAVED_PREVIEW);
        match gdk::Texture::from_filename(path) {
            Ok(texture) => self.show_still(&texture),
            Err(_) => self.show_placeholder(),
        }
    }

    fn set_still(&self, preview: Arc<Preview>) {
        let (width, height, stride) = (preview.width, preview.height, preview.stride);
        let texture = gdk::MemoryTexture::new(
            width as i32,
            height as i32,
            gdk::MemoryFormat::B8g8r8x8,
            &glib::Bytes::from_owned(Pixels(preview)),
            stride as usize,
        );
        self.show_still(&texture);
    }

    fn show_still(&self, texture: &impl IsA<gdk::Texture>) {
        let texture = texture.as_ref();
        self.screen
            .set_ratio(ratio((texture.width(), texture.height())));
        self.still.set_paintable(Some(texture));
        self.shown.set_visible_child_name("still");
        self.arrange();
    }

    fn show_placeholder(&self) {
        self.screen.set_ratio(ratio(SCREEN));
        // The stack is as tall as its tallest page, and only a picture asks
        // for the height its width calls for.
        let (width, height) = SCREEN;
        self.still
            .set_paintable(Some(&gdk::Paintable::new_empty(width, height)));
        self.shown.set_visible_child_name("placeholder");
        self.arrange();
    }

    /// Puts the button where it covers nothing: in the placeholder for the
    /// icon, or over the still.
    fn arrange(&self) {
        let button = self.start.action_name().is_some();
        let still = self.shown.visible_child_name().as_deref() == Some("still");
        self.mark
            .set_visible_child_name(if button { "play" } else { "icon" });
        self.play.set_visible(button && still);
        self.scrim.set_visible(button && still);
    }

    /// A copy's progress, which a button stops, a failure, which a button
    /// dismisses when it is the app's own, or why the machine runs slowly.
    fn banner(&self, app: &App, view: &MachineView) {
        let id = view.machine.config.id;
        let copying = app.operation(id).filter(|operation| operation.transfers());
        let (title, button, action) = if let Some(copying) = copying {
            let progress = app.manager.library().transfers.remove(&id);
            let percent = progress
                .filter(|progress| progress.total > 0)
                .map(|progress| format!(" {}%", progress.done * 100 / progress.total));
            let title = format!(
                "{}{}",
                copying.activity().unwrap_or_default(),
                percent.unwrap_or_default()
            );
            let button = app.can_cancel(id).then(|| gettext("_Cancel"));
            (Some(title), button, "cancel")
        } else if let Some(failure) = app.failure(view) {
            let own = app.dismissible(id);
            (Some(failure), own.then(|| gettext("_Close")), "dismiss")
        } else {
            let obstacle = view.obstacle.map(|o| model::obstacle(o).to_owned());
            (obstacle, None, "dismiss")
        };
        self.banner
            .set_title(&glib::markup_escape_text(title.as_deref().unwrap_or("")));
        self.banner.set_button_label(button);
        self.banner_action.set(button.map(|_| action));
        self.banner.set_revealed(title.is_some());
    }

    fn groups(&self, view: &MachineView) {
        while let Some(child) = self.groups.first_child() {
            self.groups.remove(&child);
        }
        let config = &view.machine.config;
        let state = &view.state;
        let thufur = state.tools.as_ref();
        let vmware = state.vmware_tools.as_ref();
        if thufur.is_some() || vmware.is_some() {
            let tools = thufur
                .map(|tools| format!("Thufur Tools {}", tools.version))
                .or(vmware.and_then(|tools| tools.description.clone()));
            self.group(
                gettext("Session"),
                &[
                    (
                        gettext("Operating System"),
                        thufur
                            .map(|tools| tools.system.clone())
                            .or(vmware.and_then(|tools| tools.system.clone())),
                    ),
                    (
                        gettext("Host Name"),
                        (thufur.and_then(|tools| tools.host_name.clone()))
                            .or(vmware.and_then(|tools| tools.host_name.clone())),
                    ),
                    (gettext("IP Address"), state.address().cloned()),
                    (gettext("Tools"), tools),
                ],
            );
        }
        let hardware = &config.hardware;
        let memory = u64::from(hardware.memory) << 20;
        self.group(
            gettext("Hardware"),
            &[
                (
                    gettext("Operating System"),
                    Some(model::guest(config.guest.kind).into()),
                ),
                (
                    gettext("CPU"),
                    Some(gettext_f(
                        "{count} ({architecture})",
                        &[
                            ("count", &hardware.cpus.to_string()),
                            ("architecture", model::architecture(hardware.architecture)),
                        ],
                    )),
                ),
                (
                    gettext("Memory"),
                    Some(glib::format_size_full(memory, glib::FormatSizeFlags::IEC_UNITS).into()),
                ),
                (
                    gettext("Network"),
                    (config.network.enabled).then(|| model::network(config.network.mode).into()),
                ),
            ],
        );
        let mut storage = Vec::new();
        if view.linked {
            let folder = view
                .machine
                .path
                .parent()
                .map(|folder| glib::filename_display_name(folder).to_string());
            storage.push((gettext("Location"), folder));
        }
        for medium in config.storage.media() {
            let title = match medium {
                Medium::Disk(_) => gettext("Disk"),
                Medium::Optical(_) => gettext("CD/DVD"),
                Medium::Floppy(_) => gettext("Floppy Disk"),
            };
            storage.push((title, Some(medium.name().to_owned())));
        }
        if !storage.is_empty() {
            self.group(gettext("Storage"), &storage);
        }
        if !state.usb.is_empty() {
            let devices: Vec<_> = (state.usb.iter())
                .map(|device| (device.name.as_str(), Some(String::new())))
                .collect();
            self.group(gettext("USB Devices"), &devices);
        }
        if !state.ports.is_empty() {
            let ports: Vec<_> = (state.ports.iter())
                .map(|port| {
                    let protocol = match port.protocol {
                        Protocol::Tcp => "TCP",
                        Protocol::Udp => "UDP",
                    };
                    (
                        format!("{protocol} 127.0.0.1:{}", port.host_port),
                        gettext_f(
                            "Virtual Machine {port}",
                            &[("port", &port.guest_port.to_string())],
                        ),
                    )
                })
                .collect();
            let ports: Vec<_> = (ports.iter())
                .map(|(title, value)| (title.as_str(), Some(value.clone())))
                .collect();
            self.group(gettext("Ports"), &ports);
        }
    }

    /// A group of rows, each a title and its value; a row without a value
    /// is left out.
    fn group(&self, title: &str, rows: &[(&str, Option<String>)]) {
        let group = adw::PreferencesGroup::builder().title(title).build();
        for (title, value) in rows {
            let Some(value) = value else {
                continue;
            };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(title))
                .build();
            if !value.is_empty() {
                row.add_suffix(
                    &gtk::Label::builder()
                        .label(value)
                        .css_classes(["dim-label"])
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .selectable(true)
                        .build(),
                );
            }
            group.add(&row);
        }
        self.groups.append(&group);
    }
}

fn play_button() -> gtk::Button {
    gtk::Button::builder()
        .icon_name("media-playback-start-symbolic")
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .css_classes(["osd", "circular", "play"])
        .build()
}

fn ratio((width, height): (i32, i32)) -> f32 {
    width as f32 / height as f32
}

/// A page's content in the width GNOME's boxed lists take, scrolling.
fn scrolled(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    let clamp = adw::Clamp::builder()
        .child(child)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(12)
        .margin_end(12)
        .build();
    // Scrolled by its natural height, as a picture that may shrink has
    // none it needs.
    let viewport = gtk::Viewport::builder()
        .child(&clamp)
        .vscroll_policy(gtk::ScrollablePolicy::Natural)
        .build();
    gtk::ScrolledWindow::builder()
        .child(&viewport)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build()
}

/// A package's name, without its extension.
pub fn package_name(package: &UnavailableMachine) -> String {
    package.path.file_stem().map_or_else(
        || package.path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}
