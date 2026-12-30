use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
pub struct State {
    flags: u32,
    percent: u32,
}

const PRESENT: u32 = 1;
const ONLINE: u32 = 2;
const CHARGING: u32 = 4;
const CRITICAL: u32 = 8;

impl State {
    pub fn ac() -> Self {
        Self {
            flags: ONLINE,
            ..Self::default()
        }
    }

    pub fn protocol(self) -> thufur_vmm_protocol::Battery {
        thufur_vmm_protocol::Battery {
            present: self.flags & PRESENT != 0,
            online: self.flags & ONLINE != 0,
            charging: self.flags & CHARGING != 0,
            critical: self.flags & CRITICAL != 0,
            percent: self.percent.min(100) as u8,
        }
    }

    pub fn battery(percent: u32, online: bool, charging: bool, critical: bool) -> Self {
        Self {
            flags: PRESENT
                | if online { ONLINE } else { 0 }
                | if charging { CHARGING } else { 0 }
                | if critical { CRITICAL } else { 0 },
            percent,
        }
    }
}

pub fn read() -> Result<Option<State>, String> {
    super::os::battery()
}
