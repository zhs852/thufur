//! PL031 has no interrupt line here, so the alarm only latches its raw status.
use crate::device::{Platform, primecell_id, reply, value};
use crate::{
    Result,
    bus::Device,
    snapshot::Snapshot,
    tree::{Describe, DeviceTree, Section, Snap},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub const SIZE: u64 = 0x1000;

const DATA: u64 = 0x00;
const MATCH: u64 = 0x04;
const LOAD: u64 = 0x08;
const CONTROL: u64 = 0x0c;
const MASK: u64 = 0x10;
const RAW_STATUS: u64 = 0x14;
const MASKED_STATUS: u64 = 0x18;
const CLEAR: u64 = 0x1c;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    /// Guest seconds minus host seconds.
    offset: i64,
    loaded: u32,
    matched: u32,
    mask: bool,
    alarm: bool,
}

pub struct Pl031 {
    /// Seconds east of UTC that the guest's clock keeps, such as local time
    /// for Windows.
    zone: i64,
    state: Mutex<State>,
}

impl Pl031 {
    pub fn new(zone: i64) -> Self {
        Self {
            zone,
            state: Mutex::default(),
        }
    }

    fn host(&self) -> i64 {
        let unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64);
        unix + self.zone
    }

    fn now(&self, state: &mut State) -> u32 {
        let now = (self.host() + state.offset) as u32;
        state.alarm |= state.matched != 0 && now >= state.matched;
        now
    }
}

impl Device for Pl031 {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut state = self.state.lock().unwrap();
        let value = match offset {
            DATA => self.now(&mut state).into(),
            MATCH => state.matched.into(),
            LOAD => state.loaded.into(),
            CONTROL => 1,
            MASK => state.mask.into(),
            RAW_STATUS => {
                self.now(&mut state);
                state.alarm.into()
            }
            MASKED_STATUS => {
                self.now(&mut state);
                (state.alarm && state.mask).into()
            }
            offset => primecell_id(offset, [0x31, 0x10, 0x04, 0x00]).unwrap_or(0),
        };
        reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = value(data) as u32;
        let mut state = self.state.lock().unwrap();
        match offset {
            MATCH => {
                state.matched = value;
                state.alarm = false;
            }
            LOAD => {
                state.loaded = value;
                state.offset = i64::from(value) - self.host();
            }
            MASK => state.mask = value & 1 != 0,
            CLEAR => state.alarm = false,
            _ => {}
        }
    }
}

impl Snapshot for Pl031 {
    type State = State;

    fn save(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

pub struct Description(pub u64);

impl Describe for Description {
    fn device_tree(
        &self,
        fdt: &mut vm_fdt::FdtWriter,
        tree: &DeviceTree,
    ) -> std::result::Result<(), vm_fdt::Error> {
        let clocks = ["apb_pclk"];
        crate::device::primecell_node(
            fdt,
            ("pl031", "arm,pl031"),
            (self.0, SIZE),
            &clocks,
            tree.clock,
            None,
        )
    }
}

impl Platform for Pl031 {
    const NAME: &'static str = "pl031";

    fn windows(self: &Arc<Self>) -> Vec<(u64, u64, Arc<dyn Device>)> {
        vec![(0, SIZE, Arc::clone(self) as _)]
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        Arc::new(Snap(Arc::clone(self)))
    }

    fn description(&self, base: u64) -> Option<Arc<dyn Describe>> {
        Some(Arc::new(Description(base)))
    }
}
