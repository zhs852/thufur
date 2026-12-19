//! The minimal x86 board: guest RAM, a flat image loaded
//! at [`LOAD`] and three ports, for the frontend's system regressions and
//! for trying code on it. The boot vCPU starts in real mode at the image's
//! first byte and the others wait for a startup IPI. A byte written to [`CONSOLE`] reaches
//! the board's log, a write to [`POWER`] powers off, and a byte written to
//! [`DOORBELL`] interrupts the boot vCPU with that vector.
use super::runtime::{Control, Disks, Parts, Runtime};
use crate::{
    Error, Result,
    bus::{Bus, Device},
    clock::Clock,
    control::Board,
    exec::{
        Access, Stop, Vm, X86Backend,
        x86::{self, Interrupts, Message, X86Vm},
    },
    memory::{self, Bytes, GuestAddress, Memory},
    tree::Tree,
};
use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use thufur_x86::apic::FIXED;

/// Where the image starts, below the 1 MiB a startup IPI's vector reaches.
pub const LOAD: u64 = 0x8000;
pub const CONSOLE: u64 = 0xe9;
pub const DOORBELL: u64 = 0xea;
pub const POWER: u64 = 0xf4;
/// The TSC's frequency.
const HZ: u64 = 1_000_000_000;

pub struct Config {
    pub cpus: u32,
    pub memory: u64,
    pub image: PathBuf,
    /// Where the console's bytes go.
    pub log: Box<dyn Write + Send>,
    /// Where a debugger connects, as `tcp:ADDRESS` or `unix:PATH`; the boot
    /// vCPU then waits for it.
    pub gdb: Option<String>,
}

struct Console(Mutex<Box<dyn Write + Send>>);

impl Device for Console {
    fn read(&self, _: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn write(&self, _: u64, data: &[u8]) {
        let mut log = self.0.lock().unwrap();
        let _ = log.write_all(data);
        let _ = log.flush();
    }
}

/// The ports that reach the VM itself.
struct Ports {
    vm: Arc<X86Backend>,
    stop: bool,
}

impl Device for Ports {
    fn read(&self, _: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn write(&self, _: u64, data: &[u8]) {
        if self.stop {
            self.vm.power(Stop::PowerOff);
        } else {
            interrupt(&self.vm, data[0]);
        }
    }
}

/// Interrupts the boot vCPU with `vector`.
fn interrupt(vm: &X86Backend, vector: u8) {
    vm.message(Message {
        destination: 0,
        logical: false,
        mode: FIXED,
        vector,
        level: false,
    });
}

struct NoDisks;

impl Disks for NoDisks {
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn snapshot(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("the machine has no disk"))
    }
}

pub struct Machine {
    runtime: Runtime<X86Backend>,
}

impl Machine {
    pub fn new(config: Config) -> Result<Self> {
        let image = fs::read(&config.image)
            .map_err(|e| Error::Config(format!("{}: {e}", config.image.display())))?;
        if LOAD + image.len() as u64 > config.memory {
            return Err(Error::Config("the image exceeds guest memory".into()));
        }
        let ram = memory::new(&[(0, config.memory as usize)])?;
        ram.write_slice(&image, GuestAddress(LOAD))
            .map_err(|e| Error::Config(format!("loading the image: {e}")))?;
        let clock = Arc::new(Clock::paused_at(0));
        let processor = x86::Config {
            cpus: config.cpus,
            brand: String::new(),
            hz: HZ,
            model: x86::Model::default(),
            debugger: config.gdb.map(|address| x86::Debugger {
                address,
                waits: true,
            }),
        };
        let vm = X86Backend::new(processor, None, Arc::clone(&clock))?;
        vm.map(&ram, Access::ReadWrite)?;
        let (mmio, pio) = (Arc::<Bus>::default(), Arc::<Bus>::default());
        pio.insert(CONSOLE, 1, Arc::new(Console(Mutex::new(config.log))))?;
        let ports = |stop| {
            Arc::new(Ports {
                vm: Arc::clone(&vm),
                stop,
            })
        };
        pio.insert(DOORBELL, 1, ports(false))?;
        pio.insert(POWER, 1, ports(true))?;
        Ok(Self {
            runtime: Runtime::new(Parts {
                vm,
                clock,
                mmio,
                pio,
                cpus: config.cpus,
                ram,
                tree: Tree::default(),
                entry: Some((LOAD, 0)),
                paced: Vec::new(),
                backdoor: None,
                disks: Box::new(NoDisks),
            }),
        })
    }

    pub fn ram(&self) -> &Memory {
        self.runtime.ram()
    }

    /// Interrupts the boot vCPU with `vector`, as the [`DOORBELL`] does.
    pub fn interrupt(&self, vector: u8) {
        interrupt(self.runtime.vm(), vector);
    }
}

impl Board for Machine {
    fn control(&self) -> Control {
        self.runtime.control()
    }

    fn load(&self, image: super::saved::Image) -> Result<()> {
        self.runtime.restore(image)
    }

    fn run(&self) -> Result<Stop> {
        self.runtime.run()
    }
}
