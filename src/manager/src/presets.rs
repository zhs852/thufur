use serde::Serialize;
use serde_json::{Value, json};
use thufur_config::{
    Capabilities, Config, DISK_SIZE_MIB, Guest, HardwareConfig, PORT_MAPPING_MAX, graphics,
    host::Resources,
};

const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY_MB: u32 = 4096;

pub const GUESTS: [Guest; 4] = [
    Guest::Windows,
    Guest::Linux,
    Guest::BlackBerry10,
    Guest::Other,
];

#[derive(Clone, Serialize)]
pub struct Preset {
    pub config: Option<Config>,
    pub memory_min: u32,
    pub memory_max: u32,
    pub cpu_max: u32,
    pub disk_min_mib: u32,
    pub disk_max_mib: u32,
    pub disk_default_mib: Option<u32>,
    graphics_max: GraphicsMax,
    pub graphics_step: u32,
    pub port_mapping_max: usize,
}

#[derive(Clone, Serialize)]
struct GraphicsMax {
    svga2: u32,
    svga3: u32,
}

impl Preset {
    fn new(guest: Guest, host: &Resources, [svga2, svga3]: [u32; 2]) -> Result<Self, String> {
        let (memory_min, memory_max, cpu_max) = host.limits(guest)?;
        let config = Config::preset(guest).map(|mut config| {
            config.hardware.memory = (host.memory_mb / 2 / 256 * 256)
                .min(DEFAULT_MEMORY_MB)
                .clamp(memory_min, memory_max);
            config.hardware.cpus = (host.cpus / 2).min(DEFAULT_CPUS).clamp(1, cpu_max);
            config
        });
        Ok(Self {
            config,
            memory_min,
            memory_max,
            cpu_max,
            disk_min_mib: *DISK_SIZE_MIB.start(),
            disk_max_mib: *DISK_SIZE_MIB.end(),
            disk_default_mib: (guest != Guest::Other).then_some(20 << 10),
            graphics_max: GraphicsMax {
                svga2,
                svga3: if guest == Guest::Windows {
                    svga3
                } else {
                    svga2
                },
            },
            graphics_step: graphics::STEP,
            port_mapping_max: PORT_MAPPING_MAX,
        })
    }

    pub fn graphics_max(&self, svga3: bool) -> u32 {
        if svga3 {
            self.graphics_max.svga3
        } else {
            self.graphics_max.svga2
        }
    }

    /// Keeps `hardware` within what the guest takes and this host has.
    pub fn fit(&self, hardware: &mut HardwareConfig) {
        hardware.cpus = hardware.cpus.clamp(1, self.cpu_max);
        hardware.memory = hardware.memory.clamp(self.memory_min, self.memory_max);
    }
}

pub(crate) fn answer(guest: Guest) -> Result<Value, String> {
    let host = Resources::read()?;
    let mut answer = json!(Preset::new(guest, &host, host.graphics_ceilings())?);
    answer["capabilities"] = json!(Capabilities::for_guest(guest));
    answer["bridge_interfaces"] = json!(thufur_network::interfaces());
    Ok(answer)
}

#[derive(Clone)]
pub struct Presets {
    presets: Vec<Preset>,
    interfaces: Vec<String>,
}

impl Presets {
    pub fn load() -> Result<Self, String> {
        let host = Resources::read()?;
        let graphics = host.graphics_ceilings();
        let presets = GUESTS
            .into_iter()
            .map(|guest| Preset::new(guest, &host, graphics))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            presets,
            interfaces: thufur_network::interfaces(),
        })
    }

    // Keep the saved choice even if this host cannot list it.
    pub fn interfaces(&self, selected: &Option<String>) -> Vec<Option<String>> {
        let mut choices = vec![None];
        choices.extend(self.interfaces.iter().cloned().map(Some));
        if !choices.contains(selected) {
            choices.push(selected.clone());
        }
        choices
    }

    pub fn get(&self, guest: Guest) -> &Preset {
        &self.presets[GUESTS.iter().position(|&each| each == guest).unwrap()]
    }

    // Other has no preset machine of its own.
    pub fn config(&self, guest: Guest) -> Config {
        let mut config = (self.get(guest).config.clone())
            .or_else(|| self.get(Guest::Windows).config.clone())
            .expect("Windows has a preset machine");
        config.guest.kind = guest;
        config
    }
}
