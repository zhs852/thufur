//! The translator as an execution backend. Both boards share memory mappings,
//! the machine buses and how the runtime stops the vCPU threads.
pub mod arm;

use super::{
    Access, Log, Sleep, Stop, Stopper, Vcpu, Vm,
    gdb::{self, Debugger},
    x86::{Board, Config, Interrupts, Message, X86Vm},
};
use crate::{Error, Result, bus::Io, clock::Clock, irq::Line, memory::Memory, snapshot};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{self, AtomicBool},
};
use thufur_translator::{
    Devices, EXIT_BREAK, EXIT_REQUESTED, Frontend, MEMORY, Signals, Translator,
    codegen::counter_frequency,
};
use thufur_x86::{
    Extended, HALT, HALTED, INTR, PORTS, RUNNING, SHUTDOWN_STOP, State, WAITING, X86,
    apic::{self, Inbox},
    resume, set_tsc,
};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryRegion};

/// The code cache's size: 64-bit Windows runs more code than 64 MiB
/// holds, and every region the cache takes back is translated again.
const CACHE: usize = 1 << 30;
const PAGE: u64 = 1 << 12;

/// The boot vCPU's INTR, which the board's interrupt controller may drive
/// before the vCPU exists.
#[derive(Default)]
struct Intr {
    signals: OnceLock<Arc<Signals>>,
    level: AtomicBool,
}

impl Intr {
    fn attach(&self, signals: &Arc<Signals>) {
        let _ = self.signals.set(Arc::clone(signals));
        signals.set(INTR, self.level.load(atomic::Ordering::SeqCst));
    }
}

struct IntrLine(Arc<Intr>);

impl Line for IntrLine {
    fn set(&self, level: bool) {
        self.0.level.store(level, atomic::Ordering::SeqCst);
        if let Some(signals) = self.0.signals.get() {
            signals.set(INTR, level);
        }
    }
}

pub trait Platform: Sized + Send + Sync + 'static {
    type Frontend: Frontend + Send;
    type Cpu<'a>: Vcpu;
    fn attach(
        vm: &Translated<Self>,
        index: u32,
        cpu: Box<thufur_translator::Vcpu<<Self::Frontend as Frontend>::State>>,
    ) -> Self::Cpu<'_>;
}

pub struct Translated<P: Platform = Pc> {
    pub(super) translator: Translator<P::Frontend>,
    memory: Mutex<Vec<Memory>>,
    signals: Arc<[OnceLock<Arc<Signals>>]>,
    stopper: Stopper,
    /// What a device asked the vCPUs to stop for.
    stop: Mutex<Option<Stop>>,
    clock: Arc<Clock>,
    platform: P,
}

pub struct Pc {
    hz: u64,
    debugger: Option<Arc<Debugger>>,
    intr: Arc<Intr>,
    board: Option<Arc<dyn Board>>,
}

impl<P: Platform> Translated<P> {
    fn build(frontend: P::Frontend, platform: P, cpus: u32, clock: Arc<Clock>) -> Result<Self> {
        let translator =
            Translator::new(frontend, CACHE).map_err(|error| Error::Config(error.to_string()))?;
        let signals: Arc<[_]> = (0..cpus).map(|_| OnceLock::<Arc<Signals>>::new()).collect();
        let kicked = Arc::clone(&signals);
        Ok(Self {
            translator,
            memory: Mutex::default(),
            signals,
            stopper: Stopper::new(move || {
                for signals in kicked.iter().filter_map(OnceLock::get) {
                    signals.stop();
                }
            }),
            stop: Mutex::default(),
            clock,
            platform,
        })
    }

    fn request_stop(&self, stop: Stop) {
        *self.stop.lock().unwrap() = Some(stop);
        self.stopper.request();
    }

    fn stopped(&self) -> Stop {
        self.stop.lock().unwrap().unwrap_or(Stop::Requested)
    }
}

impl gdb::Target for Translated {
    /// Asks every vCPU to stop at its next block, for a debugger.
    fn interrupt(&self) {
        for signals in self.signals.iter().filter_map(OnceLock::get) {
            signals.stop();
        }
    }

    fn resume(&self, step: bool) {
        self.translator
            .debug(step || !self.translator.breakpoints().is_empty());
    }

    fn detach(&self) {
        for address in self.translator.breakpoints() {
            self.translator.breakpoint(address, false);
        }
    }
}

impl X86Vm for Translated {
    fn new(config: Config, board: Option<Arc<dyn Board>>, clock: Arc<Clock>) -> Result<Arc<Self>> {
        let reach = || board.clone();
        let frontend = X86 {
            acknowledge: reach().map(|board| Box::new(move || board.acknowledge()) as _),
            backdoor: reach().map(|board| {
                Box::new(move |registers: &mut _, hz| {
                    board.backdoor(registers, Some((hz, thufur_x86::apic::BUS_HZ)))
                }) as _
            }),
            eoi: reach().map(|board| Box::new(move |vector| board.eoi(vector)) as _),
            ferr: reach().map(|board| Box::new(move || board.ferr()) as _),
            model: config.model,
            brand: config.brand,
            cpus: (0..config.cpus).map(|_| Inbox::default()).collect(),
            exact_x87: false,
        };
        let debugger = config
            .debugger
            .as_ref()
            .map(|debugger| Arc::new(Debugger::new(config.cpus, debugger.waits)));
        let platform = Pc {
            hz: config.hz,
            debugger: debugger.clone(),
            intr: Arc::default(),
            board,
        };
        let mut vm = Self::build(frontend, platform, config.cpus, clock)?;
        if let Some(debugger) = &debugger {
            debugger.watch(&mut vm.stopper);
        }
        let vm = Arc::new(vm);
        if let (Some(config), Some(debugger)) = (config.debugger, debugger) {
            gdb::serve(&config.address, debugger, Arc::clone(&vm))?;
        }
        Ok(vm)
    }

    fn map_part(
        &self,
        memory: &Memory,
        source: u64,
        len: u64,
        at: u64,
        writable: bool,
    ) -> Result<()> {
        // A mapping needs contiguous host bytes, even when two guest
        // regions abut. Keep each backing once across BAR and ROM remaps.
        let (region, offset) = memory
            .to_region_addr(GuestAddress(source))
            .filter(|(region, offset)| len <= region.len() - offset.0)
            .ok_or_else(|| Error::Config(format!("no memory at {source:#x}")))?;
        let mut kept = self.memory.lock().unwrap();
        if !kept.iter().any(|memory| {
            memory
                .iter()
                .any(|kept| kept.as_ptr() == region.as_ptr() && kept.len() == region.len())
        }) {
            kept.push(memory.clone());
        }
        let host = region.as_ptr().wrapping_add(offset.0 as usize);
        // SAFETY: The range lies in one region retained until the VM goes.
        unsafe { self.translator.map(at, host, len, writable) }
            .map_err(|error| Error::Config(error.to_string()))
    }

    fn unmap_part(&self, at: u64) -> Result<()> {
        self.translator
            .unmap(at)
            .map_err(|error| Error::Config(error.to_string()))
    }

    fn set_a20(&self, enabled: bool) {
        for cpu in &self.translator.frontend.cpus {
            cpu.set_a20(enabled);
        }
        self.translator.flush();
    }

    fn device_wrote(&self, address: u64, bytes: u64) {
        self.translator.device_wrote(address, bytes);
    }

    fn power(&self, stop: Stop) {
        self.request_stop(stop);
    }
}

impl Interrupts for Translated {
    fn message(&self, message: Message) {
        apic::deliver(&self.translator.frontend.cpus, message);
    }

    fn intr(&self) -> Box<dyn Line> {
        Box::new(IntrLine(Arc::clone(&self.platform.intr)))
    }
}

impl<P: Platform> Vm for Translated<P> {
    const HYPERVISOR: Option<&'static str> = None;
    type Vcpu<'a> = P::Cpu<'a>;
    type State = ();

    fn map(&self, memory: &Memory, access: Access) -> Result<()> {
        let writable = access == Access::ReadWrite;
        for region in memory.iter() {
            // SAFETY: The host range belongs to `memory`, which `self.memory`
            // keeps alive until the VM goes.
            unsafe {
                self.translator.map(
                    region.start_addr().0,
                    region.as_ptr(),
                    region.len(),
                    writable,
                )
            }
            .map_err(|error| Error::Config(error.to_string()))?;
        }
        self.memory.lock().unwrap().push(memory.clone());
        Ok(())
    }

    unsafe fn map_host(&self, host: *mut u8, bytes: u64, at: u64) -> Result<()> {
        // SAFETY: The caller keeps the bytes until `unmap_host`.
        unsafe { self.translator.map(at, host, bytes, true) }
            .map_err(|error| Error::Config(error.to_string()))
    }

    fn unmap_host(&self, at: u64) -> Result<()> {
        self.translator
            .unmap(at)
            .map_err(|error| Error::Config(error.to_string()))
    }

    fn map_logged(&self, memory: &Memory, log: Arc<Log>) -> Result<()> {
        if memory.num_regions() != 1 || log.page() != PAGE {
            return Err(Error::Config(
                "logged memory must be one region with 4 KiB pages".into(),
            ));
        }
        let region = memory.iter().next().expect("one region");
        let record = Box::new(move |offset, len| {
            let on = log.on.lock().unwrap();
            if *on {
                log.mark(offset, len);
            }
        });
        // SAFETY: The VM keeps the backing memory alive for every vCPU.
        unsafe {
            self.translator.map_with_log(
                region.start_addr().0,
                region.as_ptr(),
                region.len(),
                true,
                Some(record),
            )
        }
        .map_err(|error| Error::Config(error.to_string()))?;
        self.memory.lock().unwrap().push(memory.clone());
        Ok(())
    }

    fn unmap(&self, memory: &Memory) -> Result<()> {
        for region in memory.iter() {
            self.translator
                .unmap(region.start_addr().0)
                .map_err(|error| Error::Config(error.to_string()))?;
        }
        Ok(())
    }

    fn protect(&self, memory: &Memory, offset: u64, bytes: u64, writable: bool) -> Result<()> {
        let region = memory.iter().next().expect("one region");
        if !(offset | bytes).is_multiple_of(PAGE)
            || offset
                .checked_add(bytes)
                .is_none_or(|end| end > region.len())
        {
            return Err(Error::Config("invalid write log range".into()));
        }
        if !writable && bytes != 0 {
            self.translator
                .rearm(region.start_addr().0 + offset, bytes)
                .map_err(|error| Error::Config(error.to_string()))?;
        }
        Ok(())
    }

    fn page(&self) -> u64 {
        PAGE
    }

    fn vcpu(&self, index: u32) -> Result<P::Cpu<'_>> {
        let vcpu = self.translator.vcpu();
        self.signals
            .get(index as usize)
            .ok_or_else(|| Error::Config(format!("invalid vCPU {index}")))?
            .set(Arc::clone(vcpu.signals()))
            .map_err(|_| Error::Config(format!("duplicate vCPU {index}")))?;
        Ok(P::attach(self, index, vcpu))
    }

    fn stopper(&self) -> Stopper {
        self.stopper.clone()
    }

    /// Neither board advertises a suspend call that the host ends.
    fn sleep(&self) -> Sleep {
        Sleep::new(|| {})
    }

    fn save(&self) -> Result<()> {
        Ok(())
    }

    fn restore(&self, _: &()) -> Result<()> {
        Ok(())
    }
}

/// The machine's buses as the translator's devices.
struct Machine<'a>(&'a mut Io);

impl Devices for Machine<'_> {
    fn read(&mut self, space: u32, address: u64, data: &mut [u8]) {
        let bus = match space {
            MEMORY => &mut self.0.mmio,
            PORTS => &mut self.0.pio,
            _ => return data.fill(0xff),
        };
        if !bus.read(address, data) {
            data.fill(0xff);
        }
    }

    fn write(&mut self, space: u32, address: u64, data: &[u8]) {
        let bus = match space {
            MEMORY => &mut self.0.mmio,
            PORTS => &mut self.0.pio,
            _ => return,
        };
        bus.write(address, data);
    }
}

impl Platform for Pc {
    type Frontend = X86;
    type Cpu<'a> = TranslatedVcpu<'a>;
    fn attach(
        vm: &Translated,
        index: u32,
        mut vcpu: Box<thufur_translator::Vcpu<State>>,
    ) -> TranslatedVcpu<'_> {
        let signals = Arc::clone(vcpu.signals());
        vm.translator
            .frontend
            .attach(&mut vcpu.state, index, &signals);
        set_tsc(&mut vcpu.state, vm.platform.hz);
        if index == 0 {
            vm.platform.intr.attach(&signals);
        }
        TranslatedVcpu {
            vm,
            index: index as usize,
            vcpu,
        }
    }
}

pub struct TranslatedVcpu<'a> {
    vm: &'a Translated,
    index: usize,
    vcpu: Box<thufur_translator::Vcpu<State>>,
}

impl TranslatedVcpu<'_> {
    /// Takes in what the vCPU's inbox holds, so that a save finds it.
    fn stop(&mut self) -> Stop {
        let signals = Arc::clone(self.vcpu.signals());
        let frontend = &self.vm.translator.frontend;
        frontend.wakes(&mut self.vcpu.state, &signals);
        self.vm.stopped()
    }

    /// Parks the vCPU while a debugger asks it to stay, returning the stop
    /// that ends the run if one came meanwhile.
    fn debug(&mut self) -> Option<Stop> {
        let vm = self.vm;
        let Some(debugger) = &vm.platform.debugger else {
            return None;
        };
        // An interrupt arriving after the check must still stop the next block.
        self.vcpu.signals().resume();
        if debugger.wanted() {
            let step = debugger.park(self.index, self, || vm.stopper.requested());
            self.vcpu.step(step);
        }
        vm.stopper.requested().then(|| self.stop())
    }
}

impl gdb::Cpu for TranslatedVcpu<'_> {
    fn state(&self) -> Option<State> {
        Some(self.vcpu.state)
    }

    fn set_state(&mut self, state: State) -> Option<()> {
        self.vcpu.state = state;
        Some(())
    }

    fn physical(&self, address: u64) -> Option<u64> {
        self.vm
            .translator
            .physical(&self.vcpu.state, address, thufur_translator::Access::Read)
    }

    fn peek(&self, at: u64, bytes: &mut [u8]) -> bool {
        self.vm.translator.peek(at, bytes)
    }

    fn poke(&self, at: u64, bytes: &[u8]) -> bool {
        self.vm.translator.poke(at, bytes)
    }

    fn breakpoint(&self, address: u64, _hardware: bool, add: bool) -> Option<()> {
        self.vm.translator.breakpoint(address, add);
        Some(())
    }
}

impl Vcpu for TranslatedVcpu<'_> {
    type State = (State, u64, Extended);

    fn restore_clock(ticks: u64, cpus: &mut [Vec<u8>]) -> Result<u64> {
        let hz = counter_frequency();
        let mut source = None;
        let mut clock = ticks;
        for bytes in cpus {
            // Older states lack what x86-64-v3 added, and the oldest count
            // the original host's ticks without recording its rate.
            let (mut cpu, from, extended) = snapshot::decode::<Self::State>(bytes)
                .or_else(|_| {
                    let (cpu, from) = snapshot::decode(bytes)?;
                    Ok((cpu, from, Extended::released()))
                })
                .or_else(|_: Error| {
                    Ok::<_, Error>((snapshot::decode(bytes)?, hz, Extended::released()))
                })?;
            if from == 0 || source.replace(from).is_some_and(|old| old != from) {
                return Err(Error::State("invalid saved counter frequency".into()));
            }
            if from != hz {
                clock = thufur_x86::rebase_clock(&mut cpu, ticks, from, hz)
                    .ok_or_else(|| Error::State("saved timer is out of range".into()))?;
            }
            *bytes = snapshot::encode(&(cpu, hz, extended))?;
        }
        Ok(clock)
    }

    fn run(&mut self, io: &mut Io) -> Result<Stop> {
        let vm = self.vm;
        let signals = Arc::clone(self.vcpu.signals());
        signals.resume();
        if vm.stopper.requested() {
            return Ok(self.stop());
        }
        resume(&mut self.vcpu.state, &signals, vm.clock.offset());
        let frontend = &vm.translator.frontend;
        let mut machine = Machine(io);
        loop {
            if let Some(stop) = self.debug() {
                return Ok(stop);
            }
            if self.vcpu.state.activity != RUNNING {
                if signals.stopping() {
                    if vm.stopper.requested() {
                        return Ok(self.stop());
                    }
                    continue;
                }
                let seen = signals.pending();
                if !frontend.wakes(&mut self.vcpu.state, &signals) {
                    signals.sleep(seen);
                    continue;
                }
            }
            let reason = vm
                .translator
                .run(&mut self.vcpu, &mut machine)
                .map_err(|error| Error::Guest(error.to_string()))?;
            match reason {
                EXIT_REQUESTED => {
                    if vm.stopper.requested() {
                        return Ok(self.stop());
                    }
                }
                EXIT_BREAK => {
                    if let Some(debugger) = &vm.platform.debugger {
                        debugger.hit(self.index, vm);
                    }
                }
                HALT => {
                    if self.vcpu.state.activity != WAITING {
                        self.vcpu.state.activity = HALTED;
                    }
                }
                SHUTDOWN_STOP => vm.power(Stop::Reset),
                reason => return Err(Error::Guest(format!("stopped with reason {reason}"))),
            }
        }
    }

    fn set_entry(&mut self, pc: u64, context: u64) -> Result<()> {
        self.vcpu.state.start_at(pc);
        self.vcpu.state.regs[7] = context;
        Ok(())
    }

    fn save(&mut self) -> Result<Self::State> {
        let signals = Arc::clone(self.vcpu.signals());
        let frontend = &self.vm.translator.frontend;
        frontend.settle(&mut self.vcpu.state, &signals);
        let state = self.vcpu.state;
        Ok((state, counter_frequency(), state.extended))
    }

    fn restore(&mut self, (state, _, extended): &Self::State) -> Result<()> {
        self.vcpu.state = State {
            extended: *extended,
            ..*state
        };
        let frontend = &self.vm.translator.frontend;
        frontend.restored(state);
        if let Some(board) = &self.vm.platform.board {
            board.apic_restored(&state.apic.tmr, frontend.cpus.len());
        }
        Ok(())
    }
}

#[cfg(test)]
impl Translated {
    pub(crate) fn for_test() -> Arc<Self> {
        let config = Config {
            cpus: 1,
            brand: String::new(),
            hz: counter_frequency(),
            model: thufur_x86::cpuid::Model::X86_64,
            debugger: None,
        };
        Self::new(config, None, Arc::new(Clock::paused_at(0))).unwrap()
    }

    pub(crate) fn translator(&self) -> &Translator<X86> {
        &self.translator
    }
}

#[test]
fn saved_timers_follow_the_restoring_counter() {
    let mut state = State {
        tsc_scale: 1 << 32,
        tsc_offset: 10,
        ..State::default()
    };
    state.apic.start = 80;
    state.apic.expires = Some(140);
    state.extended.upper[3].0 = [1, 2];
    let hz = counter_frequency();
    let restored = |bytes: Vec<u8>| {
        let mut cpus = [bytes];
        let clock = TranslatedVcpu::restore_clock(101, &mut cpus).unwrap();
        let (state, rate, extended): <TranslatedVcpu as Vcpu>::State =
            snapshot::decode(&cpus[0]).unwrap();
        assert_eq!(rate, hz);
        (clock, state, extended)
    };
    let new = snapshot::encode(&(state, hz * 2, state.extended)).unwrap();
    // As 1.0.0 saved it.
    let released = snapshot::encode(&(state, hz * 2)).unwrap();
    for (bytes, v3) in [(new, true), (released, false)] {
        let (clock, state, extended) = restored(bytes);
        assert_eq!(clock, 51);
        assert_eq!((state.tsc_scale, state.tsc_offset), (2 << 32, 9));
        assert_eq!((state.apic.start, state.apic.expires), (40, Some(70)));
        assert_eq!((extended.v3, extended.upper[3].0 == [1, 2]), (v3, v3));
    }
    let (clock, state, extended) = restored(snapshot::encode(&state).unwrap());
    assert_eq!((clock, state.tsc_offset, extended.v3), (101, 10, false));

    // A reset builds the machine again.
    let (old, reset) = (Translated::for_test(), Translated::for_test());
    let mut vcpu = old.vcpu(0).unwrap();
    vcpu.restore(&(state, hz, extended)).unwrap();
    assert!(!vcpu.save().unwrap().2.v3);
    assert!(reset.vcpu(0).unwrap().save().unwrap().2.v3);
}
