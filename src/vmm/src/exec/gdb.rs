//! The GDB remote stub for x86: `tcp:ADDRESS` or `unix:PATH`, for
//! one debugger at a time, stopping every vCPU together. A flat image's boot
//! vCPU waits for the debugger before its first instruction; on a board that
//! runs on its own, connecting stops the guest. While a breakpoint is set
//! or a step runs, the translator takes one instruction per translation, so
//! a stop always lands on an instruction; otherwise the guest runs at full
//! speed, and a debugger's interrupt stops it at a block boundary. Memory is
//! read through the stopped vCPU's own translation.
use super::{Stopper, x86::X86Vm};
use crate::{Error, Result};
use mio::{Events, Interest, Poll, Token, Waker, event::Source};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    io::{self, Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use thufur_x86::{State, fpu::Xmm, rflags, set_rflags};

const PACKET: usize = 0x4000;

/// GDB's registers in `State::regs`, RAX to RSP.
const REGISTERS: [usize; 8] = [0, 3, 1, 2, 6, 7, 5, 4];
const SEGMENTS: [usize; 6] = [1, 2, 3, 0, 4, 5];
const TARGET: &str = concat!(
    r#"<?xml version="1.0"?><!DOCTYPE target SYSTEM "gdb-target.dtd"><target>"#,
    r#"<architecture>i386:x86-64</architecture><feature name="org.gnu.gdb.i386.core">"#,
    r#"<reg name="rax" bitsize="64" type="int64"/><reg name="rbx" bitsize="64" type="int64"/>"#,
    r#"<reg name="rcx" bitsize="64" type="int64"/><reg name="rdx" bitsize="64" type="int64"/>"#,
    r#"<reg name="rsi" bitsize="64" type="int64"/><reg name="rdi" bitsize="64" type="int64"/>"#,
    r#"<reg name="rbp" bitsize="64" type="data_ptr"/><reg name="rsp" bitsize="64" type="data_ptr"/>"#,
    r#"<reg name="r8" bitsize="64" type="int64"/><reg name="r9" bitsize="64" type="int64"/>"#,
    r#"<reg name="r10" bitsize="64" type="int64"/><reg name="r11" bitsize="64" type="int64"/>"#,
    r#"<reg name="r12" bitsize="64" type="int64"/><reg name="r13" bitsize="64" type="int64"/>"#,
    r#"<reg name="r14" bitsize="64" type="int64"/><reg name="r15" bitsize="64" type="int64"/>"#,
    r#"<reg name="rip" bitsize="64" type="code_ptr"/><reg name="eflags" bitsize="32" type="int32"/>"#,
    r#"<reg name="cs" bitsize="32" type="int32"/><reg name="ss" bitsize="32" type="int32"/>"#,
    r#"<reg name="ds" bitsize="32" type="int32"/><reg name="es" bitsize="32" type="int32"/>"#,
    r#"<reg name="fs" bitsize="32" type="int32"/><reg name="gs" bitsize="32" type="int32"/>"#,
    r#"<reg name="st0" bitsize="80" type="i387_ext"/><reg name="st1" bitsize="80" type="i387_ext"/>"#,
    r#"<reg name="st2" bitsize="80" type="i387_ext"/><reg name="st3" bitsize="80" type="i387_ext"/>"#,
    r#"<reg name="st4" bitsize="80" type="i387_ext"/><reg name="st5" bitsize="80" type="i387_ext"/>"#,
    r#"<reg name="st6" bitsize="80" type="i387_ext"/><reg name="st7" bitsize="80" type="i387_ext"/>"#,
    r#"<reg name="fctrl" bitsize="32" type="int"/><reg name="fstat" bitsize="32" type="int"/>"#,
    r#"<reg name="ftag" bitsize="32" type="int"/><reg name="fiseg" bitsize="32" type="int"/>"#,
    r#"<reg name="fioff" bitsize="32" type="int"/><reg name="foseg" bitsize="32" type="int"/>"#,
    r#"<reg name="fooff" bitsize="32" type="int"/><reg name="fop" bitsize="32" type="int"/>"#,
    r#"</feature><feature name="org.gnu.gdb.i386.sse">"#,
    r#"<reg name="xmm0" bitsize="128" type="uint128"/><reg name="xmm1" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm2" bitsize="128" type="uint128"/><reg name="xmm3" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm4" bitsize="128" type="uint128"/><reg name="xmm5" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm6" bitsize="128" type="uint128"/><reg name="xmm7" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm8" bitsize="128" type="uint128"/><reg name="xmm9" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm10" bitsize="128" type="uint128"/><reg name="xmm11" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm12" bitsize="128" type="uint128"/><reg name="xmm13" bitsize="128" type="uint128"/>"#,
    r#"<reg name="xmm14" bitsize="128" type="uint128"/><reg name="xmm15" bitsize="128" type="uint128"/>"#,
    r#"<reg name="mxcsr" bitsize="32" type="int"/>"#,
    r#"</feature><feature name="org.thufur.x86.system">"#,
    r#"<reg name="fs_base" bitsize="64" type="int64"/><reg name="gs_base" bitsize="64" type="int64"/>"#,
    r#"<reg name="k_gs_base" bitsize="64" type="int64"/><reg name="cr0" bitsize="64" type="int64"/>"#,
    r#"<reg name="cr2" bitsize="64" type="int64"/><reg name="cr3" bitsize="64" type="int64"/>"#,
    r#"<reg name="cr4" bitsize="64" type="int64"/><reg name="efer" bitsize="64" type="int64"/>"#,
    r#"</feature></target>"#,
);
/// Where the registers lie in a `g` packet: the x87 data registers, the x87
/// control registers after them, and the XMM registers. A debugger may edit
/// the general registers and these data registers, leaving the execution
/// mode and control registers alone.
const SEGMENTS_AT: usize = 8 * 17 + 4;
const ST_AT: usize = SEGMENTS_AT + 4 * 6;
const CONTROL_AT: usize = ST_AT + 10 * 8;
const XMM_AT: usize = CONTROL_AT + 4 * 8;
const MXCSR_AT: usize = XMM_AT + 16 * 16;

/// The full tag word a debugger reads, from the abridged one FXSAVE stores and
/// the values in R0 to R7: valid, zero, special or, with the bit clear, empty.
fn full_tags(abridged: u64, registers: &[Xmm; 8]) -> u64 {
    let tag = |index: usize| {
        if abridged >> index & 1 == 0 {
            return 3;
        }
        let [mantissa, exponent] = registers[index].0;
        let exponent = exponent & 0x7fff;
        match (exponent, mantissa) {
            (0, 0) => 1,
            (0 | 0x7fff, _) => 2,
            (_, mantissa) if mantissa >> 63 == 0 => 2,
            _ => 0,
        }
    };
    (0..8).fold(0, |tags, index| tags | tag(index) << (2 * index))
}

pub(super) trait Target: X86Vm {
    fn interrupt(&self);
    fn stopped(&self) {}
    fn resume(&self, step: bool);
    fn detach(&self);
}

/// Requests run on the owning thread while the vCPU is parked.
pub(super) trait Cpu {
    fn state(&self) -> Option<State>;
    fn set_state(&mut self, state: State) -> Option<()>;
    fn physical(&self, address: u64) -> Option<u64>;
    fn peek(&self, at: u64, bytes: &mut [u8]) -> bool;
    fn poke(&self, at: u64, bytes: &[u8]) -> bool;
    fn breakpoint(&self, address: u64, hardware: bool, add: bool) -> Option<()>;
    /// Whether continuing needs a private step with breakpoints removed.
    fn step_over(&self) -> bool {
        false
    }
}

type Request = Box<dyn FnOnce(&mut dyn Cpu) + Send>;

pub(super) struct Debugger {
    halting: AtomicBool,
    waker: OnceLock<Waker>,
    stops: Mutex<Stops>,
}

struct Stops {
    parked: Vec<Option<mpsc::Sender<Request>>>,
    step: Option<usize>,
    hit: usize,
}

impl Debugger {
    pub(super) fn new(cpus: u32, halting: bool) -> Self {
        Self {
            halting: AtomicBool::new(halting),
            waker: OnceLock::new(),
            stops: Mutex::new(Stops {
                parked: vec![None; cpus as usize],
                step: None,
                hit: 0,
            }),
        }
    }

    /// A pause or shutdown also releases vCPUs waiting for a command.
    pub(super) fn watch(self: &Arc<Self>, stopper: &mut Stopper) {
        let kick = Arc::clone(&stopper.kick);
        let debugger = Arc::downgrade(self);
        stopper.kick = Arc::new(move || {
            kick();
            if let Some(debugger) = debugger.upgrade() {
                debugger.stops.lock().unwrap().parked.fill(None);
                debugger.wake();
            }
        });
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.get() {
            let _ = waker.wake();
        }
    }

    pub(super) fn wanted(&self) -> bool {
        self.halting.load(Ordering::Acquire)
    }

    /// The first vCPU to stop gives the stop its thread ID.
    pub(super) fn hit(&self, index: usize, vm: &impl Target) {
        let mut stops = self.stops.lock().unwrap();
        if !self.halting.swap(true, Ordering::AcqRel) {
            stops.hit = index;
            drop(stops);
            vm.interrupt();
        }
    }

    /// Dropping a thread's sender releases just that vCPU for a step,
    /// or all of them for a continue.
    pub(super) fn park(&self, index: usize, cpu: &mut dyn Cpu, stopped: impl Fn() -> bool) -> bool {
        let (send, receive) = mpsc::channel();
        {
            let mut stops = self.stops.lock().unwrap();
            if !self.wanted() || stopped() {
                return false;
            }
            stops.parked[index] = Some(send);
            if stops.parked.iter().all(Option::is_some) {
                self.wake();
            }
        }
        for request in receive {
            request(cpu);
        }
        self.stops
            .lock()
            .unwrap()
            .step
            .take_if(|i| *i == index)
            .is_some()
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        self.wake();
    }
}

trait Stream: Read + Write + Source + Send {}
impl<S: Read + Write + Source + Send> Stream for S {}

/// Serves the debugger connecting at `address` on a thread of its own.
pub(super) fn serve<T: Target>(address: &str, debugger: Arc<Debugger>, vm: Arc<T>) -> Result<()> {
    let failed = |e: io::Error| Error::Config(format!("the debugger's {address}: {e}"));
    let mut poll = Poll::new().map_err(failed)?;
    let _ = debugger
        .waker
        .set(Waker::new(poll.registry(), Token(0)).map_err(failed)?);
    let register = |listener: &mut dyn Source| {
        poll.registry()
            .register(listener, Token(1), Interest::READABLE)
            .map_err(failed)
    };
    let accept: Box<dyn FnMut() -> io::Result<Box<dyn Stream>> + Send> =
        if let Some(address) = address.strip_prefix("tcp:") {
            let listener = TcpListener::bind(address).map_err(failed)?;
            listener.set_nonblocking(true).map_err(failed)?;
            let mut listener = mio::net::TcpListener::from_std(listener);
            register(&mut listener)?;
            Box::new(move || {
                let stream = listener.accept()?.0;
                stream.set_nodelay(true)?;
                Ok(Box::new(stream))
            })
        } else {
            #[cfg(unix)]
            if let Some(path) = address.strip_prefix("unix:") {
                // A reset's previous machine leaves its path behind.
                let _ = std::fs::remove_file(path);
                let mut listener = mio::net::UnixListener::bind(path).map_err(failed)?;
                register(&mut listener)?;
                Box::new(move || Ok(Box::new(listener.accept()?.0) as Box<dyn Stream>))
            } else {
                return Err(Error::Config(format!(
                    "expected tcp:ADDRESS or unix:PATH, got {address}"
                )));
            }
            #[cfg(windows)]
            return Err(Error::Config(format!(
                "expected tcp:ADDRESS, got {address}"
            )));
        };
    let mut accept = accept;
    // The machine ends without this thread, which waits on it only weakly.
    let machine = Arc::downgrade(&vm);
    let stub = Arc::downgrade(&debugger);
    drop(vm);
    thread::spawn(move || {
        let mut events = Events::with_capacity(3);
        while let Some(vm) = machine.upgrade() {
            let mut stream = match accept() {
                Ok(stream) => stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    drop(vm);
                    if poll.poll(&mut events, None).is_err() {
                        return;
                    }
                    continue;
                }
                Err(_) => return,
            };
            let Some(debugger) = stub.upgrade() else {
                return;
            };
            if poll
                .registry()
                .register(&mut *stream, Token(2), Interest::READABLE)
                .is_err()
            {
                continue;
            }
            let mut session = Session {
                stream,
                debugger,
                poll: &mut poll,
                events: &mut events,
                vm,
                thread: 0,
                ack: true,
                physical: false,
                passing: false,
                ahead: VecDeque::new(),
            };
            session.interrupt();
            let _ = session.run();
            session.detach();
        }
    });
    Ok(())
}

struct Session<'a, T> {
    poll: &'a mut Poll,
    events: &'a mut Events,
    stream: Box<dyn Stream>,
    debugger: Arc<Debugger>,
    vm: Arc<T>,
    /// The vCPU the debugger looks at.
    thread: usize,
    ack: bool,
    /// Whether addresses are physical (`Qqemu.PhyMemMode`), to read another
    /// process's memory.
    physical: bool,
    passing: bool,
    /// What arrived while the guest ran.
    ahead: VecDeque<u8>,
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len() / 2)
        .map(|index| u8::from_str_radix(text.get(2 * index..2 * index + 2)?, 16).ok())
        .collect()
}

impl<T: Target> Session<'_, T> {
    fn access<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn Cpu) -> Option<R> + Send + 'static,
    ) -> Option<R> {
        let (send, receive) = mpsc::channel();
        self.debugger.stops.lock().unwrap().parked[self.thread]
            .as_ref()?
            .send(Box::new(move |cpu| {
                let _ = send.send(f(cpu));
            }))
            .ok()?;
        receive.recv().ok()?
    }

    fn receive(&mut self, running: bool) -> io::Result<()> {
        let mut bytes = [0; 1024];
        match self.stream.read(&mut bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                if self.ahead.len() + n > PACKET + 4 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if running && bytes[..n].contains(&3) {
                    self.interrupt();
                }
                self.ahead.extend(&bytes[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.poll.poll(self.events, None)?,
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn byte(&mut self) -> io::Result<u8> {
        loop {
            if let Some(byte) = self.ahead.pop_front() {
                return Ok(byte);
            }
            if self.vm.stopper().requested() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.receive(false)?;
        }
    }

    /// The next packet, or `None` once the debugger interrupts with Ctrl-C.
    fn packet(&mut self) -> io::Result<Option<String>> {
        loop {
            match self.byte()? {
                b'$' => break,
                3 => return Ok(None),
                _ => {}
            }
        }
        let mut body = Vec::new();
        loop {
            match self.byte()? {
                b'#' => break,
                byte if body.len() < PACKET => body.push(byte),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        self.byte()?;
        self.byte()?;
        if self.ack {
            self.stream.write_all(b"+")?;
        }
        if !body.is_ascii() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some(String::from_utf8(body).unwrap()))
    }

    fn send(&mut self, body: &str) -> io::Result<()> {
        let sum = body.bytes().fold(0u8, u8::wrapping_add);
        write!(self.stream, "${body}#{sum:02x}")?;
        self.stream.flush()
    }

    /// Waits until every vCPU has stopped, passing on a debugger's interrupt,
    /// and returns false if the machine stopped instead.
    fn wait(&mut self) -> io::Result<bool> {
        if self.ahead.contains(&3) {
            self.interrupt();
        }
        loop {
            let stops = self.debugger.stops.lock().unwrap();
            if stops.parked.iter().all(Option::is_some) {
                self.thread = stops.hit;
                drop(stops);
                self.vm.stopped();
                if std::mem::take(&mut self.passing) {
                    self.release(None);
                    continue;
                }
                return Ok(true);
            }
            drop(stops);
            if self.vm.stopper().requested() {
                return Ok(false);
            }
            self.receive(true)?;
        }
    }

    fn interrupt(&mut self) {
        self.passing = false;
        self.debugger.halting.store(true, Ordering::Release);
        self.vm.interrupt();
    }

    fn resume(&mut self, step: Option<usize>) {
        self.passing = step.is_none() && self.access(|cpu| Some(cpu.step_over())).unwrap_or(false);
        self.release(if self.passing {
            Some(self.thread)
        } else {
            step
        });
    }

    fn release(&self, step: Option<usize>) {
        let mut stops = self.debugger.stops.lock().unwrap();
        // A concurrent save must not release the vCPUs between patching
        // their breakpoints and publishing the resume.
        self.vm.resume(step.is_some());
        stops.step = step;
        self.debugger.halting.store(false, Ordering::Release);
        if let Some(index) = step {
            stops.parked[index] = None;
        } else {
            stops.parked.fill(None);
        }
    }

    fn detach(&mut self) {
        if !self.debugger.wanted() {
            self.interrupt();
        }
        while !self.vm.stopper().requested()
            && !self
                .debugger
                .stops
                .lock()
                .unwrap()
                .parked
                .iter()
                .all(Option::is_some)
        {
            if self.poll.poll(self.events, None).is_err() {
                break;
            }
        }
        self.vm.detach();
        self.release(None);
    }

    fn registers(state: &State) -> Vec<u8> {
        let mut bytes = Vec::new();
        for index in REGISTERS {
            bytes.extend(state.regs[index].to_le_bytes());
        }
        for register in &state.regs[8..] {
            bytes.extend(register.to_le_bytes());
        }
        bytes.extend(state.rip.to_le_bytes());
        bytes.extend((rflags(state) as u32).to_le_bytes());
        for index in SEGMENTS {
            bytes.extend((state.segments[index].selector as u32).to_le_bytes());
        }
        let fpu = &state.fpu;
        let top = (fpu.fsw >> 11 & 7) as usize;
        for index in 0..8 {
            let register = fpu.st[(top + index) & 7];
            let mut raw = [0; 16];
            raw[..8].copy_from_slice(&register.0[0].to_le_bytes());
            raw[8..].copy_from_slice(&register.0[1].to_le_bytes());
            bytes.extend(&raw[..10]);
        }
        let control = [
            fpu.fcw,
            fpu.fsw,
            full_tags(fpu.ftw, &fpu.st),
            fpu.fip >> 32,
            fpu.fip,
            fpu.fdp >> 32,
            fpu.fdp,
            fpu.fop,
        ];
        for value in control {
            bytes.extend((value as u32).to_le_bytes());
        }
        for register in &fpu.xmm[..16] {
            bytes.extend(register.0[0].to_le_bytes());
            bytes.extend(register.0[1].to_le_bytes());
        }
        bytes.extend((fpu.mxcsr as u32).to_le_bytes());
        let system = [
            state.segments[4].base,
            state.segments[5].base,
            state.kernel_gs_base,
            state.cr0,
            state.cr2,
            state.cr3,
            state.cr4,
            state.efer,
        ];
        for value in system {
            bytes.extend(value.to_le_bytes());
        }
        bytes
    }

    fn set_registers(cpu: &mut dyn Cpu, bytes: &[u8]) -> Option<()> {
        let word = |index: usize| {
            let bytes = bytes.get(8 * index..8 * index + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        };
        let mut state = cpu.state()?;
        let current = Self::registers(&state);
        let same = |range: std::ops::Range<usize>| bytes.get(range.clone()) == current.get(range);
        let fixed = same(SEGMENTS_AT..ST_AT)
            && same(CONTROL_AT..XMM_AT)
            && same(MXCSR_AT..current.len())
            && bytes.len() == current.len();
        if !fixed {
            return None;
        }
        let top = (state.fpu.fsw >> 11 & 7) as usize;
        for index in 0..8 {
            let at = ST_AT + 10 * index;
            let mut raw = [0; 16];
            raw[..10].copy_from_slice(&bytes[at..at + 10]);
            let high = u64::from_le_bytes(raw[8..].try_into().ok()?);
            let low = u64::from_le_bytes(raw[..8].try_into().ok()?);
            state.fpu.st[(top + index) & 7].0 = [low, high];
        }
        for index in 0..16 {
            let at = XMM_AT + 16 * index;
            let low = u64::from_le_bytes(bytes[at..at + 8].try_into().ok()?);
            let high = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().ok()?);
            state.fpu.xmm[index].0 = [low, high];
        }
        for (at, index) in REGISTERS.into_iter().enumerate() {
            state.regs[index] = word(at)?;
        }
        for index in 8..16 {
            state.regs[index] = word(index)?;
        }
        state.rip = word(16)?;
        let flags = bytes.get(8 * 17..8 * 17 + 4)?;
        set_rflags(
            &mut state,
            u32::from_le_bytes(flags.try_into().ok()?).into(),
        );
        cpu.set_state(state)
    }

    fn memory(&self, mut address: u64, len: usize, write: Option<Vec<u8>>) -> Option<String> {
        if len > PACKET / 2 || write.as_ref().is_some_and(|bytes| bytes.len() != len) {
            return None;
        }
        address.checked_add(len as u64)?;
        let physical = self.physical;
        self.access(move |cpu| {
            let reading = write.is_none();
            let mut bytes = write.unwrap_or_else(|| vec![0; len]);
            let mut left = bytes.as_mut_slice();
            while !left.is_empty() {
                let part = (0x1000 - (address & 0xfff) as usize).min(left.len());
                let at = if physical {
                    address
                } else {
                    cpu.physical(address)?
                };
                let (data, rest) = left.split_at_mut(part);
                if reading {
                    cpu.peek(at, data)
                } else {
                    cpu.poke(at, data)
                }
                .then_some(())?;
                address += part as u64;
                left = rest;
            }
            Some(if reading { hex(&bytes) } else { "OK".into() })
        })
    }

    fn thread(&self, id: &str) -> Option<usize> {
        let index = usize::from_str_radix(id, 16).ok()?.checked_sub(1)?;
        (index < self.debugger.stops.lock().unwrap().parked.len()).then_some(index)
    }

    fn stop_reply(&self) -> String {
        format!("T05thread:{:x};", self.thread + 1)
    }

    /// The answer to `body`, or `None` where it resumes the guest.
    fn answer(&mut self, body: &str) -> Option<String> {
        let (head, rest) = body.split_at(1.min(body.len()));
        let ok = |done: Option<()>| done.map_or("E01".into(), |()| "OK".to_string());
        let range = |text: &str| {
            let (address, len) = text.split_once(',')?;
            let (len, _) = len.split_once(':').unwrap_or((len, ""));
            Some((
                u64::from_str_radix(address, 16).ok()?,
                usize::from_str_radix(len, 16).ok()?,
            ))
        };
        Some(match head {
            "?" => self.stop_reply(),
            "g" => self
                .access(|cpu| Some(hex(&Self::registers(&cpu.state()?))))
                .unwrap_or_else(|| "E01".into()),
            "G" => ok(unhex(rest)
                .and_then(|bytes| self.access(move |cpu| Self::set_registers(cpu, &bytes)))),
            "m" => range(rest)
                .and_then(|(address, len)| self.memory(address, len, None))
                .unwrap_or_else(|| "E01".into()),
            "M" => range(rest)
                .and_then(|(address, len)| {
                    let bytes = unhex(rest.split_once(':')?.1)?;
                    self.memory(address, len, Some(bytes))
                })
                .unwrap_or_else(|| "E01".into()),
            "H" => match rest.get(1..) {
                Some("-1" | "0") => "OK".into(),
                Some(id) if let Some(index) = self.thread(id) => {
                    self.thread = index;
                    "OK".into()
                }
                _ => "E01".into(),
            },
            "T" => ok(self.thread(rest).map(|_| ())),
            "Z" | "z" => {
                let mut fields = rest.split(',');
                let hardware = match fields.next() {
                    Some("0") => false,
                    Some("1") => true,
                    _ => return Some(String::new()),
                };
                let add = head == "Z";
                ok(fields.next().and_then(|text| {
                    let address = u64::from_str_radix(text, 16).ok()?;
                    (fields.next()? == "1" && fields.next().is_none()).then_some(())?;
                    self.access(move |cpu| cpu.breakpoint(address, hardware, add))
                }))
            }
            "c" => {
                self.resume(None);
                return None;
            }
            "s" => {
                self.resume(Some(self.thread));
                return None;
            }
            "v" => return self.verbose(body),
            "q" | "Q" => self.query(body),
            "D" => "OK".into(),
            "k" => {
                self.vm.power(super::Stop::Requested);
                // GDB expects no answer to this, and LLDB how the process ended.
                "X09".into()
            }
            _ => String::new(),
        })
    }

    fn verbose(&mut self, body: &str) -> Option<String> {
        let Some(actions) = body.strip_prefix("vCont;") else {
            return Some(match body {
                "vCont?" => "vCont;c;s".into(),
                _ => String::new(),
            });
        };
        let mut step = None;
        for action in actions.split(';') {
            let (kind, id) = action.split_once(':').unwrap_or((action, ""));
            if kind == "s" && step.is_none() {
                step = match id {
                    "" | "0" | "-1" => Some(self.thread),
                    _ => self.thread(id),
                };
                if step.is_none() {
                    return Some("E01".into());
                }
            } else if kind != "c" {
                return Some(String::new());
            }
        }
        self.resume(step);
        None
    }

    fn query(&mut self, body: &str) -> String {
        if body.starts_with("qSupported") {
            return format!("PacketSize={PACKET:x};qXfer:features:read+;QStartNoAckMode+");
        }
        if let Some(range) = body.strip_prefix("qXfer:features:read:target.xml:") {
            let (offset, len) = range.split_once(',').unwrap_or((range, "0"));
            let offset = usize::from_str_radix(offset, 16)
                .unwrap_or(0)
                .min(TARGET.len());
            let len = usize::from_str_radix(len, 16).unwrap_or(0);
            let part = &TARGET[offset..offset.saturating_add(len).min(TARGET.len())];
            let more = offset + part.len() < TARGET.len();
            return format!("{}{part}", if more { "m" } else { "l" });
        }
        if let Some(mode) = body.strip_prefix("Qqemu.PhyMemMode:") {
            self.physical = mode == "1";
            return "OK".into();
        }
        match body {
            "qAttached" => "1".into(),
            "qC" => format!("QC{:x}", self.thread + 1),
            "QStartNoAckMode" => {
                self.ack = false;
                "OK".into()
            }
            "qfThreadInfo" => {
                let cpus = self.debugger.stops.lock().unwrap().parked.len();
                let threads: Vec<_> = (1..=cpus).map(|cpu| format!("{cpu:x}")).collect();
                format!("m{}", threads.join(","))
            }
            "qsThreadInfo" => "l".into(),
            _ => String::new(),
        }
    }

    fn run(&mut self) -> io::Result<()> {
        if !self.wait()? {
            return self.send("W00");
        }
        loop {
            let Some(body) = self.packet()? else {
                continue;
            };
            if let Some(answer) = self.answer(&body) {
                self.send(&answer)?;
                if matches!(body.as_str(), "D" | "k") {
                    return Ok(());
                }
            } else if self.wait()? {
                let reply = self.stop_reply();
                self.send(&reply)?;
            } else {
                return self.send("W00");
            }
        }
    }
}
