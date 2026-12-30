use serde::{Deserialize, Serialize};

pub const MIN: u32 = 512;
pub const STEP: u32 = 512;
/// What the device keeps on the host beside the guest's budget, in MiB: its
/// library's working set, which `thufur` checks this against.
pub const STAGING: u32 = 768;
const AUTOMATIC_SHARE: u32 = 8;
const AUTOMATIC_CEILING: u32 = 2048;

/// Largest budget the device reports: SVGA3 in KiB, SVGA II in bytes, both
/// through 32-bit registers.
pub fn ceiling(svga3: bool) -> u32 {
    if svga3 {
        u32::MAX / 1024 / STEP * STEP
    } else {
        (1 << 12) - STEP
    }
}

/// Automatic is a share of the host and not of the guest: the native driver's
/// segment is host memory held whole whatever the guest uses of it, and what
/// a desktop uses follows its display and programs, not its memory. Guests
/// see the budget as dedicated and games read it to choose quality, so one
/// that wants more than the ceiling sets it.
pub fn automatic(svga3: bool, host_memory: u32) -> u32 {
    if svga3 {
        (host_memory / AUTOMATIC_SHARE / STEP * STEP).clamp(MIN, AUTOMATIC_CEILING)
    } else {
        2048
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    /// The graphics memory in MiB; automatic when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<u32>,
    pub auto_resize: bool,
    /// The display adapter's PCI identity, selecting SVGA3 on eligible PCs.
    pub identity: Identity,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    /// VMware's on PCs. On ARM64 the native Windows driver can switch
    /// the identity for the next start.
    #[default]
    Automatic,
    Thufur,
}

impl Identity {
    pub fn protocol(self) -> thufur_vmm_protocol::Identity {
        match self {
            Self::Thufur => thufur_vmm_protocol::Identity::Thufur,
            Self::Automatic => thufur_vmm_protocol::Identity::Vmware,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            memory: None,
            auto_resize: false,
            identity: Identity::Automatic,
        }
    }
}

impl Config {
    pub fn resizes(&self) -> bool {
        self.enabled && self.auto_resize
    }

    pub fn validate(&self, svga3: bool) -> Result<(), String> {
        if self.memory.is_some_and(|memory| {
            !(MIN..=ceiling(svga3)).contains(&memory) || !memory.is_multiple_of(STEP)
        }) {
            return Err(format!(
                "Graphics memory must be a multiple of {STEP} MB up to {} MB.",
                ceiling(svga3)
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Allocation {
    pub memory: u32,
}

impl Allocation {
    pub fn validate(&self, svga3: bool) -> Result<(), String> {
        Config {
            memory: Some(self.memory),
            ..Config::default()
        }
        .validate(svga3)
        .map_err(|_| "Invalid saved graphics allocation.".into())
    }
    /// What launch charges the host: the budget, which the native driver's
    /// segment holds when it has one and the device's pool otherwise, and the
    /// device's own working set beside it.
    pub fn reservation(&self) -> u32 {
        self.memory + STAGING
    }
}
