//! What the host offers a machine: memory, processors, graphics memory,
//! its processor's identity and its battery. The host's own answers come
//! from a module per OS; on a host without one, each fact reads as unknown.
pub mod battery;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(target_os = "linux")]
mod vulkan;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "linux")]
pub use linux::prepare_file_limits;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(target_os = "macos")]
pub use macos::{prepare_file_limits, read_sysctl};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use unknown as os;

pub struct Resources {
    pub memory_mb: u32,
    pub cpus: u32,
}
impl Resources {
    pub fn read() -> Result<Self, String> {
        let bytes = os::memory()?;
        if bytes == 0 {
            return Err("Unable to read the host's memory capacity.".into());
        }
        let cpus = std::thread::available_parallelism().map_err(|e| e.to_string())?;
        Ok(Self {
            memory_mb: (bytes / (1024 * 1024)).min(u64::from(u32::MAX)) as u32,
            cpus: cpus.get().min(u32::MAX as usize) as u32,
        })
    }
    /// Largest graphics memory one VM may request on this host.
    pub fn graphics_ceiling(&self, svga3: bool) -> u32 {
        let memory = u64::from(self.memory_mb);
        let staging = u64::from(crate::graphics::STAGING);
        let shareable = os::graphics_memory() / (1024 * 1024);
        let available = memory
            .saturating_sub((memory / 4).max(2048) + staging)
            .min(shareable.saturating_sub(staging));
        (available.min(u64::from(crate::graphics::ceiling(svga3)))
            / u64::from(crate::graphics::STEP)
            * u64::from(crate::graphics::STEP)) as u32
    }

    /// The graphics memory a VM starts with. A request stands, and automatic
    /// gives way to the guest and the other VMs down to the least the device
    /// takes: how much the host can spare depends on what else it runs, which
    /// no plan made here knows, so only what the host's GPU cannot hold is refused.
    pub fn graphics_memory(
        &self,
        guest: u32,
        occupied_memory: u64,
        occupied_graphics: u64,
        requested: Option<u32>,
        svga3: bool,
    ) -> Result<u32, String> {
        let bytes = os::graphics_memory();
        #[cfg(target_os = "linux")]
        if bytes == 0 {
            return Err(vulkan::UNAVAILABLE.into());
        }
        self.graphics_memory_within(
            bytes / (1024 * 1024),
            guest,
            occupied_memory,
            occupied_graphics,
            requested,
            svga3,
        )
    }

    fn graphics_memory_within(
        &self,
        shareable: u64,
        guest: u32,
        occupied_memory: u64,
        occupied_graphics: u64,
        requested: Option<u32>,
        svga3: bool,
    ) -> Result<u32, String> {
        let memory = u64::from(self.memory_mb);
        let overhead = u64::from(crate::graphics::STAGING);
        let step = u64::from(crate::graphics::STEP);
        let limit = shareable
            .saturating_sub(occupied_graphics + overhead)
            .min(u64::from(crate::graphics::ceiling(svga3)));
        let selected = requested.map_or_else(
            || {
                let available = memory.saturating_sub(
                    (memory / 4).max(2048)
                        + u64::from(guest)
                        + occupied_memory
                        + occupied_graphics
                        + overhead,
                );
                let automatic = u64::from(crate::graphics::automatic(svga3, self.memory_mb));
                (automatic.min(available).min(limit) / step * step)
                    .max(u64::from(crate::graphics::MIN))
            },
            u64::from,
        );
        if selected > limit {
            return Err(
                "Insufficient host memory for this virtual machine's graphics resources.".into(),
            );
        }
        Ok(selected as u32)
    }
}

/// Nominal host frequency in MHz only, with no sampling, privilege or clock
/// changes; zero when unknown.
pub fn cpu_mhz() -> u32 {
    os::cpu_mhz()
}

/// The name a processor reports when the host's brand is unreadable.
pub const VIRTUAL_PROCESSOR: &str = "Thufur Virtual CPU";

/// The host processor's brand string, or [`VIRTUAL_PROCESSOR`] when it is
/// unreadable or does not fit CPUID's 47 characters.
pub fn brand() -> String {
    os::brand()
        .as_deref()
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 47
                && name.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        })
        .map_or_else(|| VIRTUAL_PROCESSOR.into(), str::to_owned)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::{local_time, utc_offset};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use unknown::utc_offset;

/// A host without a module of its own: every fact reads as unknown.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unknown {
    use super::battery::State;

    pub fn memory() -> Result<u64, String> {
        Err("Unable to read the host's memory capacity.".into())
    }

    pub fn graphics_memory() -> u64 {
        0
    }

    pub fn cpu_mhz() -> u32 {
        0
    }

    pub fn brand() -> Option<String> {
        None
    }

    pub fn utc_offset() -> i64 {
        0
    }

    pub fn battery() -> Result<Option<State>, String> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::Resources;

    fn start(host: u32, guest: u32, requested: Option<u32>) -> Result<u32, String> {
        let host = Resources {
            memory_mb: host,
            cpus: 8,
        };
        let shareable = u64::from(host.memory_mb) * 3 / 4;
        host.graphics_memory_within(shareable, guest, 0, 0, requested, true)
    }

    #[test]
    fn a_small_host_still_starts_its_machines() {
        assert_eq!(start(4096, 2048, None), Ok(512));
        assert_eq!(start(8192, 6144, None), Ok(512));
        // A smaller guest is never given more.
        for guest in [4096, 3072, 2048] {
            assert_eq!(start(8192, guest, None), Ok(1024));
        }
        assert_eq!(start(16384, 4096, None), Ok(2048));
        assert_eq!(start(8192, 4096, Some(2048)), Ok(2048));
        assert!(start(8192, 4096, Some(6144)).is_err());
    }
}
