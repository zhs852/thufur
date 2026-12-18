//! AArch64 at EL1 with the board's software GIC and PSCI over HVC.
use super::{Machine, Platform, Translated};
use crate::{
    Error, Result,
    bus::Io,
    clock::Clock,
    device::system::gic::{self, Gic},
    exec::{
        Stop, Vcpu,
        arm::{ArmVm, BACKDOOR_HVC, BACKDOOR_X7, Config, Host, Interrupts, psci},
    },
    irq::Line,
};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use thufur_arm64::{self as a64, Arm64, State};
use thufur_translator::{EXIT_REQUESTED, Signals};

impl a64::Interrupts for Gic {
    fn pending(&self, cpu: u32) -> u64 {
        let signal = self.signal(cpu);
        (u64::from(signal.irq) * a64::IRQ) | (u64::from(signal.fiq) * a64::FIQ)
    }

    fn timer(&self, cpu: u32, virtual_timer: bool, level: bool) {
        self.set_private(
            cpu,
            if virtual_timer {
                gic::VIRTUAL_TIMER
            } else {
                gic::PHYSICAL_TIMER
            },
            level,
        );
    }

    fn read(&self, cpu: u32, reg: u16) -> Option<u64> {
        self.read_register(cpu, reg)
    }

    fn write(&self, cpu: u32, reg: u16, value: u64) -> bool {
        self.write_register(cpu, reg, value)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub enum Power {
    Off,
    On,
    Pending { pc: u64, context: u64 },
}

pub struct Arm {
    gic: Arc<Gic>,
    power: Vec<Mutex<Power>>,
    offset: Arc<AtomicU64>,
}

impl ArmVm for Translated<Arm> {
    fn host() -> Host {
        Host {
            translated: true,
            granule_4k: true,
            ..Host::default()
        }
    }

    fn new(config: Config, clock: Arc<Clock>) -> Result<Self> {
        let Interrupts::Emulated(gic) = config.interrupts else {
            return Err(Error::Config(
                "the translator requires the software GIC".into(),
            ));
        };
        if config.el2 || config.address_bits > 48 || config.cpus != gic.cpus() {
            return Err(Error::Config(
                "incompatible translated ARM64 configuration".into(),
            ));
        }
        let power = (0..config.cpus).map(|_| Mutex::new(Power::Off)).collect();
        // The counter that generated code reads can have a different epoch
        // and rate from the VMM clock. Sample once for all CPUs at resume.
        let offset = Arc::new(AtomicU64::new(0));
        let anchor = Arc::clone(&offset);
        let time = Arc::downgrade(&clock);
        clock.watch(move || {
            if let Some(clock) = time.upgrade() {
                anchor.store(Arm64::offset(clock.nanoseconds()), Ordering::Release);
            }
        });
        let vm = Self::build(
            Arm64::new(gic.clone(), config.cycle_mhz),
            Arm { gic, power, offset },
            config.cpus,
            clock,
        )?;
        let signals = Arc::clone(&vm.signals);
        vm.platform.gic.connect(move |cpu| {
            if let Some(lines) = signals[cpu as usize].get() {
                lines.set(a64::PENDING, true);
            }
        })?;
        Ok(vm)
    }

    fn line(&self, intid: u32) -> Result<Box<dyn Line>> {
        Ok(Box::new(self.platform.gic.line(intid)?))
    }

    fn device_wrote(&self, address: u64, bytes: u64) {
        self.translator.device_wrote(address, bytes);
    }
}

pub struct Cpu<'a> {
    vm: &'a Translated<Arm>,
    index: u32,
    cpu: Box<thufur_translator::Vcpu<State>>,
}

impl Platform for Arm {
    type Frontend = Arm64;
    type Cpu<'a> = Cpu<'a>;

    fn attach(
        vm: &Translated<Self>,
        index: u32,
        mut cpu: Box<thufur_translator::Vcpu<State>>,
    ) -> Cpu<'_> {
        cpu.state = State::boot(index, gic::affinity(index), 0, 0);
        Cpu { vm, index, cpu }
    }
}

impl Cpu<'_> {
    fn power(&self) -> &Mutex<Power> {
        &self.vm.platform.power[self.index as usize]
    }

    fn start(&mut self, signals: &Signals) -> bool {
        loop {
            let seen = signals.pending();
            if signals.stopping() {
                return false;
            }
            let power = *self.power().lock().unwrap();
            match power {
                Power::Off => signals.sleep(seen),
                Power::On => break,
                Power::Pending { pc, context } => {
                    self.cpu.state =
                        State::boot(self.index, gic::affinity(self.index), pc, context);
                    *self.power().lock().unwrap() = Power::On;
                    break;
                }
            }
        }
        self.vm.translator.frontend.resume(
            &mut self.cpu.state,
            signals,
            self.vm.platform.offset.load(Ordering::Acquire),
        );
        signals.set(a64::PENDING, true);
        true
    }

    fn wait(&self) {
        if !self.vm.platform.gic.signal(self.index).any() {
            self.cpu.signals().sleep(0);
        }
    }

    fn target(&self, affinity: u64, entry: Option<(u64, u64)>) -> u64 {
        let Some(index) = gic::cpu(affinity).filter(|&cpu| gic::affinity(cpu) == affinity) else {
            return psci::INVALID_PARAMETERS;
        };
        let Some(power) = self.vm.platform.power.get(index as usize) else {
            return psci::INVALID_PARAMETERS;
        };
        let mut power = power.lock().unwrap();
        match (*power, entry) {
            (Power::On, None) => 0,
            (Power::Off, None) => 1,
            (Power::Pending { .. }, None) => 2,
            (Power::On, Some(_)) => psci::ALREADY_ON,
            (Power::Pending { .. }, Some(_)) => psci::ON_PENDING,
            (Power::Off, Some((pc, context))) => {
                *power = Power::Pending { pc, context };
                if let Some(signals) = self.vm.signals[index as usize].get() {
                    signals.kick();
                }
                psci::SUCCESS
            }
        }
    }

    fn psci(&mut self, signals: &Signals) {
        let x = &self.cpu.state.x;
        let function = x[0] & 0xffff_ffff;
        let wide = function & psci::SMC64 != 0;
        let arg = |n: usize| if wide { x[n] } else { x[n] & 0xffff_ffff };
        self.cpu.state.x[0] = match function & !psci::SMC64 {
            psci::SMCCC_VERSION | psci::VERSION if !wide => psci::VERSION_1_1,
            psci::FEATURES if !wide => psci::features(arg(1), false),
            psci::TRNG_VERSION..=psci::TRNG_RND => {
                let (status, words) = psci::trng(function, x[1]);
                if let Some(words) = words {
                    self.cpu.state.x[1..4].copy_from_slice(&words);
                }
                status
            }
            psci::MIGRATE_INFO_TYPE if !wide => psci::NO_TRUSTED_OS,
            psci::SYSTEM_OFF if !wide => return self.vm.request_stop(Stop::PowerOff),
            psci::SYSTEM_RESET if !wide => return self.vm.request_stop(Stop::Reset),
            psci::CPU_SUSPEND => {
                self.wait();
                psci::SUCCESS
            }
            psci::CPU_OFF if !wide => {
                self.vm
                    .translator
                    .frontend
                    .power_off(&mut self.cpu.state, signals);
                self.cpu.flush();
                *self.power().lock().unwrap() = Power::Off;
                self.start(signals);
                return;
            }
            psci::CPU_ON if arg(2) & 3 == 0 => self.target(arg(1), Some((arg(2), arg(3)))),
            psci::AFFINITY_INFO if arg(2) == 0 => self.target(arg(1), None),
            psci::CPU_ON | psci::AFFINITY_INFO => psci::INVALID_PARAMETERS,
            _ => psci::NOT_SUPPORTED,
        };
    }
}

impl Vcpu for Cpu<'_> {
    type State = (Power, State);
    const SAVES_NANOSECONDS: bool = true;

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        let vm = self.vm;
        let signals = Arc::clone(self.cpu.signals());
        signals.resume();
        if vm.stopper.requested() || !self.start(&signals) {
            return Ok(vm.stopped());
        }
        let mut machine = Machine(io);
        loop {
            let reason = vm
                .translator
                .run(&mut self.cpu, &mut machine)
                .map_err(|error| Error::Guest(error.to_string()))?;
            match reason {
                EXIT_REQUESTED => return Ok(vm.stopped()),
                a64::WFI => self.wait(),
                a64::HVC if self.cpu.state.immediate == 0 => self.psci(&signals),
                a64::MDCCSR => {
                    let state = &mut self.cpu.state;
                    let handled = state.x[7] == BACKDOOR_X7
                        && machine
                            .0
                            .backdoor
                            .as_ref()
                            .is_some_and(|call| call((&mut state.x[..8]).try_into().unwrap()));
                    state.complete_mdccsr(handled);
                }
                a64::HVC
                    if self.cpu.state.immediate == BACKDOOR_HVC
                        && let Some(backdoor) = &machine.0.backdoor
                        && backdoor((&mut self.cpu.state.x[..8]).try_into().unwrap()) => {}
                a64::SMC | a64::HVC => self.cpu.state.x[0] = psci::NOT_SUPPORTED,
                _ => {
                    return Err(Error::Guest(format!(
                        "A64 stop {reason} at {:#x}",
                        self.cpu.state.pc
                    )));
                }
            }
        }
    }

    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        *self.power().lock().unwrap() = Power::Pending { pc, context };
        Ok(())
    }

    fn save(&mut self) -> Result<Self::State> {
        Ok((*self.power().lock().unwrap(), self.cpu.state.clone()))
    }

    fn restore(&mut self, (power, state): &Self::State) -> Result<()> {
        if state.cpu() != self.index {
            return Err(Error::State("wrong translated ARM64 vCPU".into()));
        }
        self.cpu.state.clone_from(state);
        self.cpu.flush();
        *self.power().lock().unwrap() = *power;
        Ok(())
    }
}
