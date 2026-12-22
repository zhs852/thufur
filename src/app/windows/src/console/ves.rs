//! A BlackBerry 10 machine's keys and sensors, reached through the vendor
//! simulator's controller.
use super::{Console, Message};
use crate::{i18n::tr, icons};
use thufur_manager::{
    MachineView,
    config::{BlackBerryDevice, Guest, Protocol},
    session::Status,
    ves::{Button as Key, Control, Sensor},
};
use windows_reactor::*;

/// The guest port of the simulator's controller, which a port mapping must
/// reach.
const CONTROLLER: u16 = 11811;
const VOLUME: [Key; 3] = [Key::VolumeDown, Key::PlayPause, Key::VolumeUp];
const KEYS: [(Key, &str); 6] = [
    (Key::Back, "\u{E72B}"),
    (Key::End, "\u{E80F}"),
    (Key::Menu, "\u{E700}"),
    (Key::VolumeDown, "\u{E993}"),
    (Key::PlayPause, icons::PLAY),
    (Key::VolumeUp, "\u{E995}"),
];
const MEASURED: [(Sensor, &str, f64); 4] = [
    (Sensor::Light, "lx", 300.0),
    (Sensor::Temperature, "°C", 22.0),
    (Sensor::Pressure, "Pa", 101_325.0),
    (Sensor::Altitude, "m", 0.0),
];
const DETECTED: [Sensor; 3] = [Sensor::Proximity, Sensor::Face, Sensor::Holster];

fn key(key: Key) -> &'static str {
    match key {
        Key::VolumeDown => tr("VolumeDown"),
        Key::VolumeUp => tr("VolumeUp"),
        Key::PlayPause => tr("PlayPause"),
        Key::End => tr("KeyHome"),
        Key::Back => tr("KeyBack"),
        Key::Menu => tr("KeyMenu"),
    }
}

fn label(sensor: Sensor) -> &'static str {
    match sensor {
        Sensor::Light => tr("AmbientLight"),
        Sensor::Temperature => tr("Temperature"),
        Sensor::Pressure => tr("Pressure"),
        Sensor::Altitude => tr("Altitude"),
        Sensor::Proximity => tr("ObjectNearby"),
        Sensor::Face => tr("FaceDetected"),
        Sensor::Holster => tr("InHolster"),
    }
}

pub fn reachable(view: &MachineView) -> bool {
    view.machine.config.guest.kind == Guest::BlackBerry10
        && view.state.ves_ready
        && view.state.status == Status::Running
        && (view.state.ports.iter())
            .any(|port| port.protocol == Protocol::Tcp && port.guest_port == CONTROLLER)
}

/// What the sensors are set to, which starts as the simulator does.
#[derive(Clone)]
pub struct Sensors {
    measured: [f64; 4],
    detected: [bool; 3],
    angles: [f64; 3],
}

impl Default for Sensors {
    fn default() -> Self {
        Self {
            measured: MEASURED.map(|(_, _, start)| start),
            detected: [false; 3],
            angles: [0.0; 3],
        }
    }
}

#[derive(Clone, Copy)]
pub enum Sense {
    Measure(usize, f64),
    Detect(usize, bool),
    Turn(usize, f64),
}

impl Sensors {
    /// Keeps the change, and gives what tells the guest of it.
    pub fn sense(&mut self, sense: Sense) -> Control {
        match sense {
            Sense::Measure(index, value) => {
                self.measured[index] = value;
                self.measure(index)
            }
            Sense::Detect(index, on) => {
                self.detected[index] = on;
                self.detect(index)
            }
            Sense::Turn(index, angle) => {
                self.angles[index] = angle;
                self.turn()
            }
        }
    }

    /// Every value, changed or not, as another controller may have told the
    /// guest others.
    pub fn all(&self) -> Vec<Control> {
        ((0..MEASURED.len()).map(|index| self.measure(index)))
            .chain((0..DETECTED.len()).map(|index| self.detect(index)))
            .chain([self.turn()])
            .collect()
    }

    fn measure(&self, index: usize) -> Control {
        Control::Sensor {
            sensor: MEASURED[index].0,
            value: self.measured[index] as f32,
        }
    }

    fn detect(&self, index: usize) -> Control {
        let sensor = DETECTED[index];
        // The vendor's controller sends zero for an object near.
        let on = self.detected[index] != matches!(sensor, Sensor::Proximity);
        Control::Sensor {
            sensor,
            value: f32::from(u8::from(on)),
        }
    }

    fn turn(&self) -> Control {
        let [pitch, roll, yaw] = self.angles;
        Control::Orientation { pitch, roll, yaw }
    }
}

/// The device's keys over its sensors.
pub fn panel(view: &MachineView, sensors: &Sensors, context: &ViewContext<Console>) -> View {
    let device = (view.machine.config.guest.blackberry_device).unwrap_or_default();
    let primary: &[Key] = if device == BlackBerryDevice::Classic720x720 {
        &[Key::Back, Key::End, Key::Menu]
    } else {
        &[]
    };
    let keys = |keys: &[Key]| {
        let keys = KEYS.iter().filter(|(key, _)| keys.contains(key));
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(2.0)
            .children(
                keys.map(|&(button, glyph)| {
                    icons::button(glyph, key(button))
                        .on_click(context.message(Message::Press(button)))
                        .tooltip(key(button))
                })
                .collect::<Vec<View>>(),
            )
    };
    let mut rows: Vec<View> = vec![keys(primary).into(), keys(&VOLUME).into()];
    for (index, (sensor, unit, _)) in MEASURED.into_iter().enumerate() {
        let lowest = match sensor {
            Sensor::Light | Sensor::Pressure => 0.0,
            _ => -1e6,
        };
        rows.push(
            NumberBox::new()
                .header(format!("{} ({unit})", label(sensor)))
                .minimum(lowest)
                .maximum(1e6)
                .small_change(1.0)
                .value(sensors.measured[index])
                .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
                .on_value_changed(context.callback(move |value: Option<f64>| {
                    value.map_or(Message::Nothing, |value| {
                        Message::Sense(Sense::Measure(index, value))
                    })
                }))
                .into(),
        );
    }
    for (index, sensor) in DETECTED.into_iter().enumerate() {
        rows.push(
            CheckBox::new()
                .content(label(sensor))
                .is_checked(sensors.detected[index])
                .on_is_checked_changed(context.callback(move |on: Option<bool>| {
                    Message::Sense(Sense::Detect(index, on == Some(true)))
                }))
                .into(),
        );
    }
    for (index, name) in [tr("Pitch"), tr("Roll"), tr("Yaw")].into_iter().enumerate() {
        rows.push(
            Slider::new()
                .header(name)
                .minimum(-180.0)
                .maximum(180.0)
                .step_frequency(1.0)
                .value(sensors.angles[index])
                .on_value_changed(
                    context.callback(move |angle| Message::Sense(Sense::Turn(index, angle))),
                )
                .into(),
        );
    }
    rows.push(
        Button::new()
            .content(tr("ResetSensors"))
            .on_click(context.message(Message::ResetSensors))
            .into(),
    );
    let list = StackPanel::new().spacing(8.0).width(280.0).children(rows);
    ScrollViewer::new().content(list).into()
}
