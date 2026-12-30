use crate::{app::App, i18n::gettext};
use adw::prelude::*;
use gtk::{gio, glib};
use serde::Deserialize;
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
};
use thufur_manager::{MachineView, Request, session::Status};
use uuid::Uuid;

#[derive(Deserialize, PartialEq)]
struct Peripherals {
    disks: Vec<Disk>,
    images: Vec<PathBuf>,
    floppies: Vec<PathBuf>,
}

#[derive(Deserialize, PartialEq)]
struct Disk {
    device: String,
    image: Option<PathBuf>,
    removable: bool,
}

pub struct Media {
    app: Weak<App>,
    id: Uuid,
    window: glib::WeakRef<adw::ApplicationWindow>,
    pub fixed: gio::Menu,
    pub drives: gio::Menu,
    pub group: gio::SimpleActionGroup,
    shown: RefCell<Option<Peripherals>>,
    enabled: Cell<bool>,
    asking: Cell<bool>,
    pub shown_changed: RefCell<Option<Box<dyn Fn()>>>,
}

impl Media {
    pub fn new(app: &Rc<App>, id: Uuid, window: &adw::ApplicationWindow) -> Rc<Self> {
        Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            window: window.downgrade(),
            fixed: gio::Menu::new(),
            drives: gio::Menu::new(),
            group: gio::SimpleActionGroup::new(),
            shown: RefCell::default(),
            enabled: Cell::new(false),
            asking: Cell::new(false),
            shown_changed: RefCell::default(),
        })
    }

    pub fn follow(self: &Rc<Self>, app: &App, view: &MachineView) {
        let enabled = matches!(view.state.status, Status::Running | Status::Paused)
            && !view.state.ves_ready
            && !app.unavailable(view);
        self.enabled.set(enabled);
        for name in self.group.list_actions() {
            if let Some(action) = self.group.lookup_action(&name) {
                action
                    .downcast::<gio::SimpleAction>()
                    .expect("media actions are simple")
                    .set_enabled(enabled && self.allows(&name));
            }
        }
        if enabled && self.shown.borrow().is_none() {
            self.refresh();
        }
    }

    /// Asks the session again what its drives hold, since the guest may
    /// have ejected a disc.
    pub fn refresh(self: &Rc<Self>) {
        if !self.enabled.get() || self.asking.replace(true) {
            return;
        }
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let answer = app.ask(Request::Peripherals { id: this.id }).await;
            this.asking.set(false);
            if let Ok(peripherals) = answer.and_then(parse) {
                this.show(peripherals);
            }
        });
    }

    pub fn change(self: &Rc<Self>, device: String, image: Option<PathBuf>) {
        let Some(app) = self.app.upgrade() else {
            return;
        };
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let request = Request::ChangeMedia {
                id: this.id,
                device,
                image,
            };
            match app.ask(request).await.and_then(parse) {
                Ok(peripherals) => this.show(peripherals),
                Err(error) => {
                    this.shown.replace(None);
                    this.refresh();
                    app.library.alert(&error);
                }
            }
        });
    }

    fn insert(self: &Rc<Self>, device: String, floppy: bool) {
        let chooser = if floppy {
            crate::dialogs::image_chooser(
                gettext("Insert Floppy Image"),
                gettext("Floppy Images"),
                &["img", "ima", "flp", "vfd"],
            )
        } else {
            crate::dialogs::image_chooser(
                gettext("Insert Disc Image"),
                gettext("Disc Images"),
                &["iso"],
            )
        };
        chooser.set_accept_label(Some(gettext("_Insert")));
        let window = self.window.upgrade();
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let chosen = chooser.open_future(window.as_ref()).await;
            if let Some(path) = chosen.ok().and_then(|file| file.path()) {
                this.change(device, Some(path));
            }
        });
    }

    fn allows(&self, name: &str) -> bool {
        let Some(index) = name.strip_prefix("eject-") else {
            return true;
        };
        let shown = self.shown.borrow();
        let removable = shown
            .iter()
            .flat_map(|p| p.disks.iter().filter(|d| d.removable));
        removable
            .enumerate()
            .any(|(i, disk)| i.to_string() == index && disk.image.is_some())
    }

    fn show(self: &Rc<Self>, peripherals: Peripherals) {
        if self.shown.borrow().as_ref() == Some(&peripherals) {
            return;
        }
        self.fixed.remove_all();
        self.drives.remove_all();
        for disk in peripherals.disks.iter().filter(|disk| !disk.removable) {
            let name = disk.image.as_ref().and_then(|image| image.file_name());
            let name = name.map_or_else(|| disk.device.clone(), |n| n.to_string_lossy().into());
            // Without an action the item shows disabled.
            self.fixed.append(Some(&name), None);
        }
        for name in self.group.list_actions() {
            self.group.remove_action(&name);
        }
        let removable = peripherals.disks.iter().filter(|disk| disk.removable);
        for (index, disk) in removable.enumerate() {
            let floppy = disk.device == "floppy";
            let images = if floppy {
                &peripherals.floppies
            } else {
                &peripherals.images
            };
            let held = (disk.image.as_ref()).map_or_else(String::new, |p| p.display().to_string());
            let drive = gio::SimpleAction::new_stateful(
                &format!("drive-{index}"),
                Some(glib::VariantTy::STRING),
                &held.to_variant(),
            );
            let this = Rc::downgrade(self);
            let device = disk.device.clone();
            drive.connect_activate(move |action, target| {
                let (Some(this), Some(image)) = (this.upgrade(), target.and_then(|t| t.str()))
                else {
                    return;
                };
                if action
                    .state()
                    .and_then(|s| s.str().map(str::to_owned))
                    .as_deref()
                    != Some(image)
                {
                    this.change(device.clone(), Some(image.into()));
                }
            });
            let eject = gio::SimpleAction::new(&format!("eject-{index}"), None);
            let (this, device) = (Rc::downgrade(self), disk.device.clone());
            eject.connect_activate(move |_, _| {
                if let Some(this) = this.upgrade() {
                    this.change(device.clone(), None);
                }
            });
            let insert = gio::SimpleAction::new(&format!("insert-{index}"), None);
            let (this, device) = (Rc::downgrade(self), disk.device.clone());
            insert.connect_activate(move |_, _| {
                if let Some(this) = this.upgrade() {
                    this.insert(device.clone(), floppy);
                }
            });
            let held = disk.image.is_some();
            for action in [&drive, &eject, &insert] {
                action.set_enabled(self.enabled.get() && (action != &eject || held));
                self.group.add_action(action);
            }
            let choices = gio::Menu::new();
            for image in images {
                let name = image.file_name().unwrap_or(image.as_os_str());
                let item = gio::MenuItem::new(Some(&name.to_string_lossy()), None);
                item.set_action_and_target_value(
                    Some(&format!("media.drive-{index}")),
                    Some(&image.display().to_string().to_variant()),
                );
                choices.append_item(&item);
            }
            let commands = gio::Menu::new();
            let insert_label = if floppy {
                gettext("_Insert Floppy Image…")
            } else {
                gettext("_Insert Disc Image…")
            };
            commands.append(Some(insert_label), Some(&format!("media.insert-{index}")));
            commands.append(
                Some(gettext("_Eject")),
                Some(&format!("media.eject-{index}")),
            );
            let drive_menu = gio::Menu::new();
            drive_menu.append_section(None, &choices);
            drive_menu.append_section(None, &commands);
            let label = if floppy {
                gettext("_Floppy Drive")
            } else {
                gettext("_Optical Drive")
            };
            self.drives.append_submenu(Some(label), &drive_menu);
        }
        self.shown.replace(Some(peripherals));
        if let Some(changed) = self.shown_changed.borrow().as_ref() {
            changed();
        }
    }

    pub fn drive(&self) -> Option<String> {
        let shown = self.shown.borrow();
        let disks = shown.iter().flat_map(|p| p.disks.iter());
        disks
            .filter(|disk| disk.removable && disk.device != "floppy")
            .map(|disk| disk.device.clone())
            .next()
    }
}

fn parse(answer: serde_json::Value) -> Result<Peripherals, String> {
    serde_json::from_value(answer).map_err(|e| e.to_string())
}
