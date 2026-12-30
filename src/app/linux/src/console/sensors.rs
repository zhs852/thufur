use crate::{
    app::App,
    i18n::{gettext, pgettext},
};
use adw::prelude::*;
use gtk::glib;
use std::rc::{Rc, Weak};
use thufur_manager::{
    Request,
    ves::{Control, Sensor},
};
use uuid::Uuid;

const MEASURED: [Sensor; 4] = [
    Sensor::Light,
    Sensor::Temperature,
    Sensor::Pressure,
    Sensor::Altitude,
];
const DETECTED: [Sensor; 3] = [Sensor::Proximity, Sensor::Face, Sensor::Holster];

pub struct Sensors {
    window: adw::Window,
}

impl Sensors {
    pub fn new(app: &Rc<App>, id: Uuid, parent: &adw::ApplicationWindow) -> Self {
        let send: Rc<dyn Fn(Control)> = {
            let (app, parent) = (Rc::downgrade(app), parent.downgrade());
            Rc::new(move |control| send(&app, &parent, id, control))
        };
        let measured: Vec<_> = (MEASURED.iter())
            .map(|&sensor| (sensor, measured(sensor, &send)))
            .collect();
        let detected: Vec<_> = (DETECTED.iter())
            .map(|&sensor| (sensor, detected(sensor, &send)))
            .collect();
        let sensor = adw::PreferencesGroup::new();
        measured.iter().for_each(|(_, row)| sensor.add(row));
        detected.iter().for_each(|(_, row)| sensor.add(row));
        let angles = [(); 3].map(|()| gtk::Adjustment::new(0.0, -180.0, 180.0, 1.0, 15.0, 0.0));
        let orientation = adw::PreferencesGroup::builder()
            .title(gettext("Orientation"))
            .build();
        for (title, angle) in [gettext("Pitch"), gettext("Roll"), gettext("Yaw")]
            .into_iter()
            .zip(&angles)
        {
            orientation.add(&angle_row(title, angle));
            let (send, angles) = (Rc::clone(&send), angles.clone());
            angle.connect_value_changed(move |_| send(orient(&angles)));
        }
        let page = adw::PreferencesPage::new();
        page.add(&sensor);
        page.add(&orientation);
        let reset = gtk::Button::with_mnemonic(pgettext("sensors", "_Reset"));
        reset.connect_clicked(move |_| {
            // Every value is sent again, changed or not, as the guest may
            // have been told others by another controller.
            for (sensor, row) in &measured {
                row.set_value(start(*sensor));
                send(value(*sensor, row.value()));
            }
            for (sensor, row) in &detected {
                row.set_active(start(*sensor) == on(*sensor));
                send(value(*sensor, start(*sensor)));
            }
            angles.iter().for_each(|angle| angle.set_value(0.0));
            send(orient(&angles));
        });
        let header = adw::HeaderBar::new();
        header.pack_start(&reset);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&page));
        let window = adw::Window::builder()
            .title(gettext("Sensors"))
            .transient_for(parent)
            .destroy_with_parent(true)
            .hide_on_close(true)
            .default_width(380)
            .default_height(640)
            .content(&view)
            .build();
        Self { window }
    }

    pub fn present(&self) {
        self.window.present();
        // Typing goes nowhere until the user picks a value to change.
        GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }
}

fn send(
    app: &Weak<App>,
    parent: &glib::WeakRef<adw::ApplicationWindow>,
    id: Uuid,
    control: Control,
) {
    let Some(app) = app.upgrade() else {
        return;
    };
    if let Err(error) = app.manager.request(Request::Ves { id, control }) {
        match parent.upgrade() {
            Some(parent) => app.library.alert_over(&parent, &error),
            None => app.library.alert(&error),
        }
    }
}

fn measured(sensor: Sensor, send: &Rc<dyn Fn(Control)>) -> adw::SpinRow {
    let lowest = match sensor {
        Sensor::Light | Sensor::Pressure => 0.0,
        _ => -1e6,
    };
    let adjustment = gtk::Adjustment::new(start(sensor), lowest, 1e6, 1.0, 10.0, 0.0);
    let row = adw::SpinRow::builder()
        .title(label(sensor))
        .adjustment(&adjustment)
        .build();
    let unit = match sensor {
        Sensor::Light => "lx",
        Sensor::Temperature => "°C",
        Sensor::Pressure => "Pa",
        _ => "m",
    };
    row.add_suffix(
        &gtk::Label::builder()
            .label(unit)
            .css_classes(["dim-label"])
            .build(),
    );
    let send = Rc::clone(send);
    row.connect_value_notify(move |row| send(value(sensor, row.value())));
    row
}

fn detected(sensor: Sensor, send: &Rc<dyn Fn(Control)>) -> adw::SwitchRow {
    let row = adw::SwitchRow::builder()
        .title(label(sensor))
        .active(start(sensor) == on(sensor))
        .build();
    let send = Rc::clone(send);
    row.connect_active_notify(move |row| {
        let value = if row.is_active() {
            on(sensor)
        } else {
            1.0 - on(sensor)
        };
        send(self::value(sensor, value));
    });
    row
}

fn angle_row(title: &str, angle: &gtk::Adjustment) -> adw::ActionRow {
    let scale = gtk::Scale::builder()
        .adjustment(angle)
        .digits(0)
        .draw_value(true)
        .value_pos(gtk::PositionType::Right)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    scale.set_format_value_func(|_, angle| format!("{angle:.0}°"));
    scale.add_mark(0.0, gtk::PositionType::Bottom, None);
    let row = adw::ActionRow::builder().title(title).build();
    row.add_suffix(&scale);
    row
}

fn value(sensor: Sensor, value: f64) -> Control {
    Control::Sensor {
        sensor,
        value: value as f32,
    }
}

fn orient([pitch, roll, yaw]: &[gtk::Adjustment; 3]) -> Control {
    Control::Orientation {
        pitch: pitch.value(),
        roll: roll.value(),
        yaw: yaw.value(),
    }
}

fn start(sensor: Sensor) -> f64 {
    match sensor {
        Sensor::Light => 300.0,
        Sensor::Temperature => 22.0,
        Sensor::Pressure => 101_325.0,
        Sensor::Proximity => 1.0,
        Sensor::Altitude | Sensor::Holster | Sensor::Face => 0.0,
    }
}

/// The value that turns a detection on: the vendor controller sends zero
/// for an object near and one for none.
fn on(sensor: Sensor) -> f64 {
    if matches!(sensor, Sensor::Proximity) {
        0.0
    } else {
        1.0
    }
}

fn label(sensor: Sensor) -> &'static str {
    match sensor {
        Sensor::Light => gettext("Ambient Light"),
        Sensor::Temperature => gettext("Temperature"),
        Sensor::Pressure => gettext("Pressure"),
        Sensor::Altitude => gettext("Altitude"),
        Sensor::Proximity => gettext("Object Nearby"),
        Sensor::Face => gettext("Face Detected"),
        Sensor::Holster => gettext("In Holster"),
    }
}
