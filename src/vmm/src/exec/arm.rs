//! What an ARM64 board asks of its backend: what the host's hypervisor
//! offers, a VM made to the board's [`Config`], and lines into the GIC's
//! shared peripheral interrupts. [`ArmBackend`](super::ArmBackend) names
//! the backend this host has.
use super::Vm;
use crate::{Result, clock::Clock, device::system::gic::Gic, irq::Line};
use std::sync::Arc;
use thufur_platform::hypervisor::Obstacle;

/// The VMware backdoor's HVC immediate, and x7 for its MRS of MDCCSR_EL0.
pub(crate) const BACKDOOR_HVC: u16 = 0x86;
pub(crate) const BACKDOOR_X7: u64 = 0x86_0000_000e;

/// The execution mode and facilities an ARM64 machine boots with.
#[derive(Clone, Copy, Debug, Default)]
pub struct Host {
    /// Run the A64 translator even on a host with an ARM64 hardware backend.
    pub translated: bool,
    pub fallback: Option<Obstacle>,
    /// An in-kernel GICv3.
    pub kernel_gic: bool,
    /// A 4 KiB stage-2 granule.
    pub granule_4k: bool,
    /// A virtual EL2.
    pub el2: bool,
}

impl Host {
    pub fn probe() -> Self {
        super::ArmBackend::host()
    }

    /// The translator in place of a hardware backend.
    pub fn fallback(reason: Obstacle) -> Self {
        Self {
            fallback: Some(reason),
            ..super::ArmTranslator::host()
        }
    }
}

pub enum Interrupts {
    /// The in-kernel GICv3 at these guest-physical bases.
    Kernel {
        distributor: u64,
        redistributors: u64,
    },
    /// The software GIC, whose registers the machine places on its bus.
    Emulated(Arc<Gic>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Granule {
    K4,
    K16,
}

impl Granule {
    pub fn bytes(self) -> u64 {
        match self {
            Self::K4 => 0x1000,
            Self::K16 => 0x4000,
        }
    }
}

pub struct Config {
    pub cpus: u32,
    pub interrupts: Interrupts,
    pub granule: Granule,
    /// The guest-physical address bits the machine's map needs.
    pub address_bits: u32,
    /// The emulated PMU cycle counter's rate in MHz; zero counts
    /// nanoseconds.
    pub cycle_mhz: u32,
    /// The PMU's private interrupt, for a PMU the hypervisor keeps.
    pub pmu_interrupt: u32,
    /// Whether vCPUs have a virtual EL2 and start there, for the guest's own
    /// hypervisor. It needs the in-kernel GIC.
    pub el2: bool,
    /// Whether CPU_ON from EL1 under a virtual EL2 starts the vCPU at EL1
    /// under its caller's EL2 configuration, which Windows needs, and not at
    /// EL2, where a kernel that keeps its own code there expects it.
    pub el1_start: bool,
}

pub trait ArmVm: Vm + Sized + Send + 'static {
    fn device_wrote(&self, _address: u64, _bytes: u64) {}

    fn host() -> Host;
    fn new(config: Config, clock: Arc<Clock>) -> Result<Self>;
    /// A line driving shared peripheral interrupt `intid`.
    fn line(&self, intid: u32) -> Result<Box<dyn Line>>;
}

#[cfg(all(target_arch = "aarch64", any(windows, target_os = "macos")))]
pub(super) fn mmio(
    syndrome: u64,
    address: u64,
    io: &mut crate::bus::Io,
    read: impl FnOnce(u32) -> Result<u64>,
    write: impl FnOnce(u32, u64) -> Result<()>,
) -> Result<bool> {
    if !io.mmio.decodes(address) {
        return Ok(false);
    }
    if syndrome & 1 << 24 == 0 {
        return Err(crate::Error::Guest(format!(
            "MMIO access at {address:#x} without instruction syndrome"
        )));
    }
    let size = 1 << (syndrome >> 22 & 3);
    let reg = (syndrome >> 16 & 0x1f) as u32;
    let mut bytes = [0u8; 8];
    if syndrome & 1 << 6 != 0 {
        if reg != 31 {
            bytes = read(reg)?.to_le_bytes();
        }
        // An access that runs past its device's window reaches nothing.
        if !io.mmio.write(address, &bytes[..size]) {
            return Ok(false);
        }
    } else {
        if !io.mmio.read(address, &mut bytes[..size]) {
            return Ok(false);
        }
        let mut value = u64::from_le_bytes(bytes);
        if syndrome & 1 << 21 != 0 {
            let shift = 64 - 8 * size as u32;
            value = ((value << shift) as i64 >> shift) as u64;
        }
        if syndrome & 1 << 15 == 0 {
            value &= 0xffff_ffff;
        }
        if reg != 31 {
            write(reg, value)?;
        }
    }
    Ok(true)
}

/// PSCI 1.1, SMCCC and TRNG 1.0 function IDs, with the SMC64 bit cleared.
pub mod psci {
    pub const SMCCC_VERSION: u64 = 0x8000_0000;
    pub const VERSION: u64 = 0x8400_0000;
    pub const CPU_SUSPEND: u64 = 0x8400_0001;
    pub const CPU_OFF: u64 = 0x8400_0002;
    pub const CPU_ON: u64 = 0x8400_0003;
    pub const AFFINITY_INFO: u64 = 0x8400_0004;
    pub const MIGRATE_INFO_TYPE: u64 = 0x8400_0006;
    pub const SYSTEM_OFF: u64 = 0x8400_0008;
    pub const SYSTEM_RESET: u64 = 0x8400_0009;
    pub const FEATURES: u64 = 0x8400_000a;
    pub const SYSTEM_SUSPEND: u64 = 0x8400_000e;
    pub const TRNG_VERSION: u64 = 0x8400_0050;
    pub const TRNG_FEATURES: u64 = 0x8400_0051;
    pub const TRNG_GET_UUID: u64 = 0x8400_0052;
    pub const TRNG_RND: u64 = 0x8400_0053;
    pub const SMC64: u64 = 0x4000_0000;

    pub const TRNG: [u64; 4] = [TRNG_VERSION, TRNG_FEATURES, TRNG_GET_UUID, TRNG_RND];
    /// Version 1.1 of both PSCI and SMCCC.
    pub const VERSION_1_1: u64 = 0x1_0001;
    pub const TRNG_VERSION_1_0: u64 = 0x1_0000;
    /// The TRNG back end's UUID, 5e3a6c1d-8f27-4b90-a4c2-7d1e93b6f058, as
    /// TRNG_GET_UUID returns it in w0 through w3.
    pub const TRNG_UUID: [u64; 4] = [0x5e3a_6c1d, 0x4b90_8f27, 0x1e7d_c2a4, 0x58f0_b693];
    /// No Trusted OS that would need migrating.
    pub const NO_TRUSTED_OS: u64 = 2;
    pub const SUCCESS: u64 = 0;
    pub const NOT_SUPPORTED: u64 = -1i64 as u64;
    pub const INVALID_PARAMETERS: u64 = -2i64 as u64;
    pub const NO_ENTROPY: u64 = -3i64 as u64;
    pub const DENIED: u64 = -3i64 as u64;
    pub const ALREADY_ON: u64 = -4i64 as u64;
    pub const ON_PENDING: u64 = -5i64 as u64;

    /// PSCI_FEATURES: the 64-bit calls exist only for those taking an address.
    pub fn features(query: u64, system_suspend: bool) -> u64 {
        match query & !SMC64 {
            CPU_SUSPEND | CPU_ON | AFFINITY_INFO => SUCCESS,
            SYSTEM_SUSPEND if system_suspend => SUCCESS,
            SMCCC_VERSION | VERSION | CPU_OFF | MIGRATE_INFO_TYPE | SYSTEM_OFF | SYSTEM_RESET
            | FEATURES
                if query & SMC64 == 0 =>
            {
                SUCCESS
            }
            _ => NOT_SUPPORTED,
        }
    }

    /// The optional return registers are x1..x3. A random result has its
    /// least significant bits in x3 for both calling conventions.
    pub fn trng(function: u64, argument: u64) -> (u64, Option<[u64; 3]>) {
        match function {
            TRNG_VERSION => (TRNG_VERSION_1_0, None),
            TRNG_FEATURES => {
                let query = argument & 0xffff_ffff;
                let known = TRNG.contains(&query) || query == TRNG_RND | SMC64;
                (if known { SUCCESS } else { NOT_SUPPORTED }, None)
            }
            TRNG_GET_UUID => (TRNG_UUID[0], Some(TRNG_UUID[1..].try_into().unwrap())),
            id if id & !SMC64 == TRNG_RND => {
                let (width, bits) = if id & SMC64 != 0 {
                    (64, argument)
                } else {
                    (32, argument & 0xffff_ffff)
                };
                if bits == 0 || bits > 3 * width {
                    return (INVALID_PARAMETERS, Some([0; 3]));
                }
                let mut random = [0u8; 24];
                if getrandom::fill(&mut random).is_err() {
                    return (NO_ENTROPY, Some([0; 3]));
                }
                let words = std::array::from_fn(|i| {
                    let word = u64::from_ne_bytes(random.as_chunks::<8>().0[i]);
                    let count = bits.saturating_sub((2 - i as u64) * width).min(width);
                    word.checked_shr(64 - count as u32).unwrap_or(0)
                });
                (SUCCESS, Some(words))
            }
            _ => (NOT_SUPPORTED, None),
        }
    }
}
