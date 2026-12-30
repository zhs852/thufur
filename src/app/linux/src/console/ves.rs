use super::sensors::Sensors;
use crate::{app::App, i18n::gettext};
use gtk::{gio, glib, prelude::*};
use std::rc::{Rc, Weak};
use thufur_manager::{
    MachineView, Request,
    config::{BlackBerryDevice, Guest, Protocol},
    session::Status,
    ves::{Button, Control},
};
use uuid::Uuid;

/// The guest port of the simulator's controller, which a port mapping
/// must reach.
const CONTROLLER: u16 = 11811;
const VOLUME: [Button; 3] = [Button::VolumeDown, Button::PlayPause, Button::VolumeUp];

pub struct Ves {
    pub menu: gio::Menu,
    pub group: gio::SimpleActionGroup,
    sensors: Rc<Sensors>,
}

impl Ves {
    pub fn new(app: &Rc<App>, id: Uuid, window: &adw::ApplicationWindow) -> Self {
        let press = gio::SimpleAction::new("press", Some(glib::VariantTy::STRING));
        let sensors = Rc::new(Sensors::new(app, id, window));
        let app: Weak<App> = Rc::downgrade(app);
        press.connect_activate(move |_, name| {
            let (Some(app), Some(button)) =
                (app.upgrade(), name.and_then(|n| n.str()).and_then(button))
            else {
                return;
            };
            let control = Control::Button { button };
            if let Err(error) = app.manager.request(Request::Ves { id, control }) {
                app.library.alert(&error);
            }
        });
        let present = gio::SimpleAction::new("sensors", None);
        present.connect_activate({
            let sensors = Rc::downgrade(&sensors);
            move |_, _| {
                sensors
                    .upgrade()
                    .iter()
                    .for_each(|sensors| sensors.present())
            }
        });
        let group = gio::SimpleActionGroup::new();
        group.add_action(&press);
        group.add_action(&present);
        Self {
            menu: gio::Menu::new(),
            group,
            sensors,
        }
    }

    pub fn follow(&self, app: &App, view: &MachineView) {
        self.menu.remove_all();
        let (config, state) = (&view.machine.config, &view.state);
        let reachable = state.ves_ready
            && state.status == Status::Running
            && (state.ports.iter())
                .any(|port| port.protocol == Protocol::Tcp && port.guest_port == CONTROLLER)
            && !app.unavailable(view);
        if config.guest.kind != Guest::BlackBerry10 || !reachable {
            self.sensors.hide();
            return;
        }
        let device = config.guest.blackberry_device.unwrap_or_default();
        let primary: &[Button] = if device == BlackBerryDevice::Classic720x720 {
            &[Button::Back, Button::End, Button::Menu]
        } else {
            &[Button::VolumeDown, Button::VolumeUp]
        };
        let secondary = VOLUME.iter().filter(|button| !primary.contains(button));
        let buttons = gio::Menu::new();
        buttons.append_section(None, &items(primary.iter()));
        buttons.append_section(None, &items(secondary));
        let sensors = gio::Menu::new();
        sensors.append(Some(gettext("_Sensors…")), Some("ves.sensors"));
        buttons.append_section(None, &sensors);
        self.menu
            .append_submenu(Some(gettext("_Simulate")), &buttons);
    }
}

fn items<'a>(buttons: impl Iterator<Item = &'a Button>) -> gio::Menu {
    let menu = gio::Menu::new();
    for &button in buttons {
        let item = gio::MenuItem::new(Some(label(button)), None);
        item.set_action_and_target_value(Some("ves.press"), Some(&name(button).to_variant()));
        menu.append_item(&item);
    }
    menu
}

fn label(button: Button) -> &'static str {
    match button {
        Button::VolumeDown => gettext("Volume Down"),
        Button::VolumeUp => gettext("Volume Up"),
        Button::PlayPause => gettext("Play/Pause"),
        Button::End => gettext("Home"),
        Button::Back => gettext("Back"),
        Button::Menu => gettext("Menu"),
    }
}

const NAMES: [(Button, &str); 6] = [
    (Button::VolumeDown, "volume-down"),
    (Button::VolumeUp, "volume-up"),
    (Button::PlayPause, "play-pause"),
    (Button::End, "end"),
    (Button::Back, "back"),
    (Button::Menu, "menu"),
];

fn name(button: Button) -> &'static str {
    NAMES
        .iter()
        .find(|(b, _)| *b == button)
        .map_or("", |(_, name)| name)
}

fn button(name: &str) -> Option<Button> {
    NAMES
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(button, _)| *button)
}
