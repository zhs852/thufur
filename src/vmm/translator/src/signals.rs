use crate::codegen;
use std::{
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

#[repr(C)]
#[derive(Default)]
pub struct Signals {
    /// Nonzero makes generated code leave at its next block: [`STOP`] while
    /// a stop is requested, [`HOLD`] while another vCPU holds the others,
    /// and the rest until the dispatcher looks.
    pub(crate) exit: AtomicU32,
    pending: AtomicU64,
    alarm: Arc<Alarm>,
    this: Weak<Signals>,
    sleeping: AtomicBool,
    sleep: Mutex<()>,
    woken: Condvar,
}

#[derive(Default)]
struct Alarm {
    set: Mutex<Setting>,
    changed: Condvar,
    /// Cached alarm state so redundant APIC register writes skip locking and
    /// waking the thread.
    at: AtomicU64,
    lines: AtomicU64,
}

#[derive(Default)]
struct Setting {
    at: Option<u64>,
    lines: u64,
    running: bool,
    closed: bool,
}

impl Alarm {
    fn wait(&self, signals: &Weak<Signals>) {
        let frequency = codegen::counter_frequency();
        let mut set = self.set.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if set.closed {
                return;
            }
            let Some(at) = set.at else {
                set = self.changed.wait(set).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            let now = codegen::counter();
            if now < at {
                let nanos = u128::from(at - now) * 1_000_000_000 / u128::from(frequency);
                let wait = Duration::from_nanos(nanos.min(u128::from(u64::MAX)) as u64);
                set = self
                    .changed
                    .wait_timeout(set, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            set.at = None;
            self.at.store(u64::MAX, SeqCst);
            let lines = set.lines;
            drop(set);
            let Some(signals) = signals.upgrade() else {
                return;
            };
            signals.set(lines, true);
            drop(signals);
            set = self.set.lock().unwrap_or_else(|e| e.into_inner());
        }
    }
}

pub(crate) const STOP: u32 = 1;
pub(crate) const KICK: u32 = 2;
pub(crate) const HOLD: u32 = 1 << 2;
pub(crate) const JUMPS: u32 = 1 << 3;
pub(crate) const MAP: u32 = 1 << 4;
pub(crate) const FLUSH: u32 = 1 << 5;

impl Signals {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            exit: AtomicU32::new(0),
            pending: AtomicU64::new(0),
            alarm: Arc::default(),
            this: this.clone(),
            sleeping: AtomicBool::new(false),
            sleep: Mutex::new(()),
            woken: Condvar::new(),
        })
    }

    pub fn stop(&self) {
        self.request(STOP);
    }

    pub fn resume(&self) {
        self.exit.fetch_and(!STOP, SeqCst);
    }

    pub fn stopping(&self) -> bool {
        self.exit.load(SeqCst) & STOP != 0
    }

    pub(crate) fn request(&self, bits: u32) {
        self.exit.fetch_or(bits, SeqCst);
        if bits & (STOP | KICK) != 0 && self.sleeping.load(SeqCst) {
            let _sleep = self.sleep.lock().unwrap_or_else(|e| e.into_inner());
            self.woken.notify_all();
        }
    }

    pub fn sleep(&self, seen: u64) {
        let mut sleep = self.sleep.lock().unwrap_or_else(|e| e.into_inner());
        self.sleeping.store(true, SeqCst);
        while self.pending() == seen && self.exit.load(SeqCst) & (STOP | KICK) == 0 {
            sleep = self.woken.wait(sleep).unwrap_or_else(|e| e.into_inner());
        }
        self.sleeping.store(false, SeqCst);
        self.exit.fetch_and(!KICK, SeqCst);
    }

    pub fn set(&self, lines: u64, raised: bool) {
        if !raised {
            self.pending.fetch_and(!lines, SeqCst);
        } else if self.pending.fetch_or(lines, SeqCst) & lines != lines {
            self.request(KICK);
        }
    }

    pub fn pending(&self) -> u64 {
        self.pending.load(SeqCst)
    }

    pub fn kick(&self) {
        self.request(KICK);
    }

    pub fn alarm(&self, at: Option<u64>, lines: u64) {
        let word = at.unwrap_or(u64::MAX);
        if self.alarm.at.load(SeqCst) == word && self.alarm.lines.load(SeqCst) == lines {
            return;
        }
        let mut set = self.alarm.set.lock().unwrap_or_else(|e| e.into_inner());
        (set.at, set.lines) = (at, lines);
        self.alarm.at.store(word, SeqCst);
        self.alarm.lines.store(lines, SeqCst);
        if at.is_some() && !set.running {
            set.running = true;
            let (alarm, signals) = (self.alarm.clone(), self.this.clone());
            std::thread::spawn(move || alarm.wait(&signals));
        }
        self.alarm.changed.notify_one();
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        let mut set = self.alarm.set.lock().unwrap_or_else(|e| e.into_inner());
        set.closed = true;
        self.alarm.changed.notify_one();
    }
}
