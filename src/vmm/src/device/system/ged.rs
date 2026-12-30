use crate::device::{Platform, reply};
use crate::{
    Result,
    bus::Device,
    irq::Line,
    snapshot::Snapshot,
    tree::{Describe, Dsdt, Section, Snap},
};
use acpi_tables::{
    Aml,
    aml::{
        And, Device as AcpiDevice, EISAName, Field, FieldAccessType, FieldEntry, FieldLockRule,
        FieldUpdateRule, If, Interrupt, Local, Method, MethodCall, Name, Notify, OpRegion,
        OpRegionSpace, Path, ResourceTemplate, Scope, Store, ZERO,
    },
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const SIZE: u64 = 4;
const POWER_BUTTON: u32 = 1 << 1;
pub const BATTERY: u32 = 1 << 2;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    pending: u32,
}

pub struct Ged {
    line: Box<dyn Line>,
    state: Mutex<State>,
}

impl Ged {
    pub fn new(line: Box<dyn Line>) -> Self {
        Self {
            line,
            state: Mutex::default(),
        }
    }

    pub fn power_button(&self) {
        self.raise(POWER_BUTTON);
    }

    pub fn raise(&self, events: u32) {
        self.state.lock().unwrap().pending |= events;
        self.line.set(true);
        self.line.set(false);
    }
}

impl Device for Ged {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = if offset == 0 {
            std::mem::take(&mut state.pending)
        } else {
            0
        };
        reply(data, value.into());
    }

    fn write(&self, _offset: u64, _data: &[u8]) {}
}

impl Snapshot for Ged {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

pub struct Description {
    pub base: u64,
    pub line: u32,
    pub battery: bool,
}

impl Describe for Description {
    fn dsdt(&self, aml: &mut Vec<u8>, dsdt: &Dsdt) {
        let interrupt = Interrupt::new(true, true, false, false, (dsdt.gsi)(self.line));
        let power_button: Path = "\\_SB_.PWRB".into();
        let notify_power = Notify::new(&power_button, &0x80u8);
        let notify_battery = MethodCall::new("\\_SB_.BAT0.BNOT".into(), vec![]);
        let (power_event, battery_event) = (
            And::new(&ZERO, &Local(0), &POWER_BUTTON),
            And::new(&ZERO, &Local(0), &BATTERY),
        );
        let pressed = If::new(&power_event, vec![&notify_power]);
        let changed = If::new(&battery_event, vec![&notify_battery]);
        let esel: Path = "ESEL".into();
        let selector = Store::new(&Local(0), &esel);
        let mut events: Vec<&dyn Aml> = vec![&selector, &pressed];
        if self.battery {
            events.push(&changed);
        }
        // Temporaries live to the end of the statement, which serializes them.
        Scope::new(
            "\\_SB_".into(),
            vec![
                &AcpiDevice::new(
                    "GED_".into(),
                    vec![
                        &Name::new("_HID".into(), &"ACPI0013"),
                        &Name::new("_UID".into(), &0u8),
                        &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&interrupt])),
                        &OpRegion::new(
                            "EREG".into(),
                            OpRegionSpace::SystemMemory,
                            &(self.base as u32),
                            &(SIZE as u32),
                        ),
                        &Field::new(
                            "EREG".into(),
                            FieldAccessType::DWord,
                            FieldLockRule::NoLock,
                            FieldUpdateRule::WriteAsZeroes,
                            vec![FieldEntry::Named(*b"ESEL", 32)],
                        ),
                        &Method::new("_EVT".into(), 1, true, events),
                    ],
                ),
                &AcpiDevice::new(
                    "PWRB".into(),
                    vec![
                        &Name::new("_HID".into(), &EISAName::new("PNP0C0C")),
                        &Name::new("_UID".into(), &0u8),
                    ],
                ),
            ],
        )
        .to_aml_bytes(aml);
    }
}

impl Platform for Ged {
    const NAME: &'static str = "ged";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
