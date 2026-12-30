//! The virtual clock: guest time in host ticks that stops while the VM is
//! paused. Guest time is the [host's ticks](host::now) less an offset, the
//! same relation Hypervisor.framework uses for the virtual timer offset.
use crate::host::clock::{self as host, nanoseconds};
use std::{sync::Mutex, time::Duration};

pub struct Clock {
    state: Mutex<State>,
    /// Told whenever the clock starts again or is set, after which a wait
    /// measured on it before no longer ends at its deadline.
    watchers: Mutex<Vec<Box<dyn Fn() + Send + Sync>>>,
}

struct State {
    offset: u64,
    paused: Option<u64>,
}

impl State {
    fn now(&self) -> u64 {
        self.paused
            .unwrap_or_else(|| host::now().wrapping_sub(self.offset))
    }
}

impl Clock {
    pub fn paused_at(ticks: u64) -> Self {
        Self {
            state: Mutex::new(State {
                offset: 0,
                paused: Some(ticks),
            }),
            watchers: Mutex::default(),
        }
    }

    pub fn now(&self) -> u64 {
        self.state.lock().unwrap().now()
    }

    pub fn nanoseconds(&self) -> u64 {
        nanoseconds(self.now())
    }

    /// Host time until guest time reaches `at` nanoseconds, zero once it
    /// has; none while the clock is stopped short of it, when only a watcher
    /// learns that it moves again.
    pub fn until_nanoseconds(&self, at: u64) -> Option<Duration> {
        let state = self.state.lock().unwrap();
        match at.saturating_sub(nanoseconds(state.now())) {
            0 => Some(Duration::ZERO),
            _ if state.paused.is_some() => None,
            wait => Some(Duration::from_nanos(wait)),
        }
    }

    /// Calls `changed` whenever the clock starts again or is set. It runs
    /// on the thread that changed the clock, after the change.
    pub fn watch(&self, changed: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(changed));
    }

    fn changed(&self) {
        for changed in self.watchers.lock().unwrap().iter() {
            changed();
        }
    }

    pub fn until(&self, ticks: u64) -> Duration {
        Duration::from_nanos(nanoseconds(ticks.saturating_sub(self.now())))
    }

    /// The host-to-guest offset; meaningful while the clock runs.
    pub fn offset(&self) -> u64 {
        self.state.lock().unwrap().offset
    }

    pub fn pause(&self) {
        let mut state = self.state.lock().unwrap();
        if state.paused.is_none() {
            state.paused = Some(host::now().wrapping_sub(state.offset));
        }
    }

    pub fn pause_at(&self, ticks: u64) {
        self.state.lock().unwrap().paused = Some(ticks);
        self.changed();
    }

    pub fn resume(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(ticks) = state.paused.take() {
            state.offset = host::now().wrapping_sub(ticks);
            drop(state);
            self.changed();
        }
    }
}
