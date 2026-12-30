pub mod battery;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(not(target_os = "macos"))]
mod vulkan;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
pub use os::prepare_file_limits;
#[cfg(unix)]
pub use unix::{local_time, utc_offset};
#[cfg(windows)]
use windows as os;
#[cfg(windows)]
pub use windows::utc_offset;

/// The host GPU's working set and the largest single shared segment, in MiB.
#[derive(Default)]
struct GraphicsMemory {
    total: u64,
    segment: u64,
}

impl GraphicsMemory {
    fn limit(&self, svga3: bool, occupied: u64) -> u64 {
        self.total
            .saturating_sub(occupied + u64::from(crate::graphics::STAGING))
            .min(u64::from(crate::graphics::ceiling(svga3)))
    }

    fn fit(&self, svga3: bool, mut budget: u64) -> u64 {
        // SVGA3 can still serve other drivers where no segment fits.
        if svga3 && self.segment >= u64::from(crate::graphics::MIN) {
            budget = budget.min(self.segment);
        }
        let step = u64::from(crate::graphics::STEP);
        budget / step * step
    }
}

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
    /// The SVGA II and SVGA3 limits from the same device query.
    pub fn graphics_ceilings(&self) -> [u32; 2] {
        let memory = u64::from(self.memory_mb);
        let staging = u64::from(crate::graphics::STAGING);
        let graphics = os::graphics_memory();
        let available = memory.saturating_sub((memory / 4).max(2048) + staging);
        [false, true]
            .map(|svga3| graphics.fit(svga3, available.min(graphics.limit(svga3, 0))) as u32)
    }

    /// Only automatic budgets shrink. A request can be a saved device's
    /// allocation, which must stay the same on restore.
    pub fn graphics_memory(
        &self,
        guest: u32,
        occupied_memory: u64,
        occupied_graphics: u64,
        requested: Option<u32>,
        svga3: bool,
    ) -> Result<u32, String> {
        let graphics = os::graphics_memory();
        #[cfg(not(target_os = "macos"))]
        if graphics.total == 0 {
            return Err(vulkan::UNAVAILABLE.into());
        }
        self.graphics_memory_within(
            graphics,
            guest,
            occupied_memory,
            occupied_graphics,
            requested,
            svga3,
        )
    }

    fn graphics_memory_within(
        &self,
        graphics: GraphicsMemory,
        guest: u32,
        occupied_memory: u64,
        occupied_graphics: u64,
        requested: Option<u32>,
        svga3: bool,
    ) -> Result<u32, String> {
        let memory = u64::from(self.memory_mb);
        let overhead = u64::from(crate::graphics::STAGING);
        let limit = graphics.limit(svga3, occupied_graphics);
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
                graphics
                    .fit(svga3, automatic.min(available).min(limit))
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

#[cfg(test)]
mod tests {
    use super::{GraphicsMemory, Resources};

    fn start(host: u32, guest: u32, requested: Option<u32>) -> Result<u32, String> {
        let host = Resources {
            memory_mb: host,
            cpus: 8,
        };
        let total = u64::from(host.memory_mb) * 3 / 4;
        let graphics = GraphicsMemory {
            total,
            segment: total,
        };
        host.graphics_memory_within(graphics, guest, 0, 0, requested, true)
    }

    #[test]
    fn graphics_memory_respects_host_and_segment_limits() {
        assert_eq!(start(4096, 2048, None), Ok(512));
        assert_eq!(start(8192, 6144, None), Ok(512));
        // A smaller guest is never given more.
        for guest in [4096, 3072, 2048] {
            assert_eq!(start(8192, guest, None), Ok(1024));
        }
        assert_eq!(start(16384, 4096, None), Ok(2048));
        assert_eq!(start(8192, 4096, Some(2048)), Ok(2048));
        assert!(start(8192, 4096, Some(6144)).is_err());

        let host = Resources {
            memory_mb: 16384,
            cpus: 8,
        };
        let limited = |segment, requested, svga3| {
            let graphics = GraphicsMemory {
                total: 4096,
                segment,
            };
            host.graphics_memory_within(graphics, 4096, 0, 1024, requested, svga3)
        };
        assert_eq!(limited(1200, None, true), Ok(1024));
        assert_eq!(limited(1200, None, false), Ok(2048));
        assert_eq!(limited(1200, Some(2048), true), Ok(2048));
        assert_eq!(limited(256, None, true), Ok(2048));
    }
}
