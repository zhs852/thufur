use crate::device::{Platform, reply};
use crate::{
    Error, Result,
    bus::Device,
    snapshot::Snapshot,
    tree::{Describe, Dsdt, Section, Snap},
};
use acpi_tables::{
    Aml, AmlSink,
    aml::{
        And, Device as AcpiDevice, EISAName, Equal, Field, FieldAccessType, FieldEntry,
        FieldLockRule, FieldUpdateRule, IO, If, Index, Local, Memory32Fixed, Method, Name, Notify,
        OpRegion, OpRegionSpace, Or, Package, Path, ResourceTemplate, Return, Scope, ShiftLeft,
        ShiftRight, Store, ZERO,
    },
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

pub const SIZE: u64 = 12;

const PRESENT: u32 = 1;
const ONLINE: u32 = 1 << 1;
const CHARGING: u32 = 1 << 2;
const CRITICAL: u32 = 1 << 3;
const STATUS_CHANGED: u32 = 1;
const INFO_CHANGED: u32 = 1 << 1;
const POWER_CHANGED: u32 = 1 << 2;
const CAPACITY_SHIFT: u32 = 10;
const FULL: u32 = 100 << CAPACITY_SHIFT;
const UNKNOWN: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
pub struct Status {
    pub present: bool,
    /// On AC power.
    pub online: bool,
    pub charging: bool,
    pub critical: bool,
    pub percent: u8,
}

impl Status {
    fn flags(self) -> u32 {
        u32::from(self.present)
            | u32::from(self.online) << 1
            | u32::from(self.charging) << 2
            | u32::from(self.critical) << 3
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    status: Status,
    events: u32,
}

pub struct Battery {
    notify: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
}

impl Battery {
    pub fn new(status: Status, notify: Box<dyn Fn() + Send + Sync>) -> Result<Self> {
        check(status)?;
        Ok(Self {
            notify,
            state: Mutex::new(State { status, events: 0 }),
        })
    }

    pub fn set(&self, status: Status) -> Result<()> {
        check(status)?;
        let changes = {
            let mut state = self.state.lock().unwrap();
            let (old, new) = (state.status.flags(), status.flags());
            let mut changes = 0;
            if state.status != status {
                changes |= STATUS_CHANGED;
            }
            if (old ^ new) & PRESENT != 0 {
                changes |= INFO_CHANGED;
            }
            if (old ^ new) & ONLINE != 0 {
                changes |= POWER_CHANGED;
            }
            state.status = status;
            state.events |= changes;
            changes
        };
        if changes != 0 {
            (self.notify)();
        }
        Ok(())
    }
}

fn check(status: Status) -> Result<()> {
    if status.percent > 100 {
        return Err(Error::Config(format!(
            "a battery at {}% is not possible",
            status.percent
        )));
    }
    Ok(())
}

impl Device for Battery {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            0 => state.status.flags(),
            4 => state.status.percent.into(),
            8 => std::mem::take(&mut state.events),
            _ => 0,
        };
        reply(data, value.into());
    }

    fn write(&self, _offset: u64, _data: &[u8]) {}
}

impl Snapshot for Battery {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

pub enum Acpi {
    Memory(u64),
    Ports(u16),
}

impl Aml for Acpi {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let flags = Path::new("BFLG");
        let present = And::new(&ZERO, &flags, &PRESENT);
        let online = And::new(&ZERO, &flags, &ONLINE);
        let charging = And::new(&ZERO, &flags, &CHARGING);
        let critical = And::new(&ZERO, &flags, &CRITICAL);
        let external = And::new(&ZERO, &flags, &(ONLINE | CHARGING));
        let (memory, ports);
        let (space, base, window): (_, u32, &dyn Aml) = match *self {
            Self::Memory(base) => {
                memory = Memory32Fixed::new(false, base as u32, SIZE as u32);
                (OpRegionSpace::SystemMemory, base as u32, &memory)
            }
            Self::Ports(base) => {
                ports = IO::new(base, base, 4, SIZE as u8);
                (OpRegionSpace::SystemIO, base.into(), &ports)
            }
        };
        let (percent, fresh): (Path, Path) = ("BPCT".into(), "BEVT".into());
        let capacity = ShiftLeft::new(&ZERO, &percent, &CAPACITY_SHIFT);
        let (state, status) = (Local(1), Local(0));
        let template = Package::new(vec![&0u8, &0u8, &0u8, &0u8]);
        let indices = [0u8, 1, 2, 3];
        let entries: Vec<Index> = indices
            .iter()
            .map(|index| Index::new(&ZERO, &status, index))
            .collect();

        // _BIF, and _BIX at revision 0 with the cycle count, accuracy, sampling
        // and averaging intervals unknown. Capacities are mWh of the virtual
        // capacity.
        let granularity = 1u32 << CAPACITY_SHIFT;
        let head: [&dyn Aml; 7] = [&0u8, &FULL, &FULL, &1u8, &UNKNOWN, &0u8, &0u8];
        let tail: [&dyn Aml; 6] = [
            &granularity,
            &granularity,
            &"Thufur Battery",
            &"0",
            &"UNKN",
            &"Thufur",
        ];
        let info = Package::new(head.iter().chain(&tail).copied().collect());
        let extended = Package::new(
            [&0u8 as &dyn Aml]
                .iter()
                .chain(&head)
                .chain(&[&UNKNOWN as &dyn Aml; 6])
                .chain(&tail)
                .copied()
                .collect(),
        );

        let events = Local(0);
        let (battery, adapter): (Path, Path) = ("BAT0".into(), "AC0_".into());
        let kinds = [STATUS_CHANGED, INFO_CHANGED, POWER_CHANGED];
        let masks: Vec<And> = kinds
            .iter()
            .map(|kind| And::new(&ZERO, &events, kind))
            .collect();
        let notices = [
            Notify::new(&battery, &0x80u8),
            Notify::new(&battery, &0x81u8),
            Notify::new(&adapter, &0x80u8),
        ];
        let changed: Vec<If> = masks
            .iter()
            .zip(&notices)
            .map(|(mask, notice)| If::new(mask, vec![notice]))
            .collect();
        let mut notifier: Vec<&dyn Aml> = vec![];
        let fetch = Store::new(&events, &fresh);
        notifier.push(&fetch);
        notifier.extend(changed.iter().map(|change| change as &dyn Aml));

        for statement in [
            &OpRegion::new("BREG".into(), space, &base, &(SIZE as u32)) as &dyn Aml,
            &Field::new(
                "BREG".into(),
                FieldAccessType::DWord,
                FieldLockRule::NoLock,
                FieldUpdateRule::Preserve,
                vec![
                    FieldEntry::Named(*b"BFLG", 32),
                    FieldEntry::Named(*b"BPCT", 32),
                    FieldEntry::Named(*b"BEVT", 32),
                ],
            ),
            &AcpiDevice::new(
                "AC0_".into(),
                vec![
                    &Name::new("_HID".into(), &"ACPI0003"),
                    &Method::new(
                        "_PSR".into(),
                        0,
                        false,
                        vec![&Return::new(&ShiftRight::new(&ZERO, &online, &1u8))],
                    ),
                ],
            ),
            &AcpiDevice::new(
                "BAT0".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0C0A")),
                    &Name::new("_CRS".into(), &ResourceTemplate::new(vec![window])),
                    &Method::new(
                        "_STA".into(),
                        0,
                        false,
                        vec![
                            &If::new(&present, vec![&Return::new(&0x1fu8)]),
                            &Return::new(&0x0fu8),
                        ],
                    ),
                    &Method::new("_BIF".into(), 0, false, vec![&Return::new(&info)]),
                    &Method::new("_BIX".into(), 0, false, vec![&Return::new(&extended)]),
                    &Method::new(
                        "_BST".into(),
                        0,
                        true,
                        vec![
                            &Store::new(&state, &0u8),
                            &If::new(&charging, vec![&Store::new(&state, &2u8)]),
                            &If::new(
                                &Equal::new(&external, &ZERO),
                                vec![&Store::new(&state, &1u8)],
                            ),
                            &If::new(&critical, vec![&Or::new(&state, &state, &4u8)]),
                            &Store::new(&status, &template),
                            &Store::new(&entries[0], &state),
                            &Store::new(&entries[1], &UNKNOWN),
                            &Store::new(&entries[2], &capacity),
                            &Store::new(&entries[3], &UNKNOWN),
                            &Return::new(&status),
                        ],
                    ),
                    // Every capacity change notifies, so any trip point is met.
                    &Method::new("_BTP".into(), 1, false, vec![]),
                    &Method::new("BNOT".into(), 0, true, notifier),
                ],
            ),
        ] {
            statement.to_aml_bytes(sink);
        }
    }
}

impl Describe for Acpi {
    fn dsdt(&self, aml: &mut Vec<u8>, _: &Dsdt) {
        Scope::new("\\_SB_".into(), vec![self]).to_aml_bytes(aml);
    }
}

impl Platform for Battery {
    const NAME: &'static str = "battery";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }
}
