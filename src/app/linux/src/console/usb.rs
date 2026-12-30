//! Devices held by another machine stay disabled; a detached host device still
//! held by this machine stays listed so it can be removed.
use crate::{app::App, i18n::gettext};
use adw::prelude::*;
use gtk::{gio, glib};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use thufur_manager::{MachineView, Request, UsbAccessory, session::Status};
use uuid::Uuid;

pub struct Usb {
    app: Weak<App>,
    id: Uuid,
    window: glib::WeakRef<adw::ApplicationWindow>,
    pub menu: gio::Menu,
    pub group: gio::SimpleActionGroup,
    shown: RefCell<Option<Vec<Item>>>,
}

#[derive(PartialEq)]
struct Item {
    device: u64,
    name: String,
    mine: bool,
    enabled: bool,
}

impl Usb {
    pub fn new(app: &Rc<App>, id: Uuid, window: &adw::ApplicationWindow) -> Rc<Self> {
        Rc::new(Self {
            app: Rc::downgrade(app),
            id,
            window: window.downgrade(),
            menu: gio::Menu::new(),
            group: gio::SimpleActionGroup::new(),
            shown: RefCell::default(),
        })
    }

    pub fn follow(self: &Rc<Self>, app: &App, view: &MachineView) {
        let changeable = matches!(view.state.status, Status::Running | Status::Paused)
            && !view.state.ves_ready
            && !app.unavailable(view);
        let machines = app.manager.views();
        let holder = |device: u64| {
            machines.iter().find_map(|other| {
                let held = other.state.usb.iter().any(|held| held.id == device);
                held.then_some(other.machine.config.id)
            })
        };
        let mut items: Vec<(u64, String, Option<UsbAccessory>)> = (app.usb.list.borrow().iter())
            .map(|device| (device.id, device.name.clone(), Some(device.clone())))
            .collect();
        for held in &view.state.usb {
            if !items.iter().any(|(id, _, _)| *id == held.id) {
                items.push((held.id, held.name.clone(), None));
            }
        }
        let shown: Vec<_> = (items.iter())
            .map(|(device, name, _)| {
                let holder = holder(*device);
                let mine = holder == Some(self.id);
                Item {
                    device: *device,
                    name: name.clone(),
                    mine,
                    enabled: changeable && (mine || holder.is_none()),
                }
            })
            .collect();
        if self.shown.borrow().as_ref() == Some(&shown) {
            return;
        }
        self.menu.remove_all();
        for name in self.group.list_actions() {
            self.group.remove_action(&name);
        }
        if items.is_empty() {
            self.menu.append(Some(gettext("No USB Devices")), None);
        }
        for ((_, _, accessory), item) in items.into_iter().zip(&shown) {
            let device = item.device;
            let action_name = format!("device-{device}");
            let action =
                gio::SimpleAction::new_stateful(&action_name, None, &item.mine.to_variant());
            action.set_enabled(item.enabled);
            let this = Rc::downgrade(self);
            action.connect_change_state(move |_, state| {
                if let (Some(this), Some(on)) = (this.upgrade(), state.and_then(bool::from_variant))
                {
                    this.change(device, accessory.clone().filter(|_| on));
                }
            });
            self.group.add_action(&action);
            self.menu
                .append(Some(&item.name), Some(&format!("usb.{action_name}")));
        }
        self.shown.replace(Some(shown));
    }

    fn change(&self, device: u64, accessory: Option<UsbAccessory>) {
        let (Some(app), Some(window)) = (self.app.upgrade(), self.window.upgrade()) else {
            return;
        };
        let id = self.id;
        let request = match accessory {
            Some(accessory) => Request::UsbAttach {
                id,
                device,
                name: accessory.name,
                accessory: accessory.accessory,
            },
            None => Request::UsbDetach { id, device },
        };
        glib::spawn_future_local(async move {
            let result = app.ask(request).await;
            app.state_changed();
            if let Err(error) = result {
                app.library.alert_over(&window, &error);
            }
        });
    }
}
