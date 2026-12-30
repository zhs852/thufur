use crate::{
    base,
    svga::watch::{Look, Watch},
};
use std::{
    collections::HashMap,
    ptr,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

pub struct Timers {
    epoch: Instant,
    state: Mutex<TimerState>,
    changed: Condvar,
}

#[derive(Default)]
struct TimerState {
    /// Armed timers by address.
    deadlines: HashMap<usize, i64>,
    woken: bool,
    stopping: bool,
    watch: Option<Arc<Watch>>,
}

impl Default for Timers {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            state: Mutex::default(),
            changed: Condvar::new(),
        }
    }
}

impl Timers {
    pub fn now(&self) -> i64 {
        self.epoch.elapsed().as_nanos() as i64
    }

    fn at(&self, instant: Instant) -> i64 {
        instant.saturating_duration_since(self.epoch).as_nanos() as i64
    }

    fn arm(&self, key: usize, deadline: i64, earlier: bool) {
        let mut state = self.state.lock().unwrap();
        let at = state.deadlines.entry(key).or_insert(deadline);
        if !earlier || deadline < *at {
            *at = deadline;
        }
        self.changed.notify_all();
    }

    pub fn wake(&self) {
        self.state.lock().unwrap().woken = true;
        self.changed.notify_all();
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().stopping = true;
        self.changed.notify_all();
    }

    pub(crate) fn set_watch(&self, watch: Option<Arc<Watch>>) {
        self.state.lock().unwrap().watch = watch;
        self.changed.notify_all();
    }

    pub fn wait(&self, until: Option<Instant>) -> Option<i64> {
        let until = until.map_or(i64::MAX, |until| self.at(until));
        let mut state = self.state.lock().unwrap();
        loop {
            if state.stopping {
                return None;
            }
            let now = self.now();
            let next = state.deadlines.values().copied().min().unwrap_or(i64::MAX);
            let next = next.min(until);
            if state.woken || next <= now {
                state.woken = false;
                return Some(now);
            }
            let mut nap = next - now;
            if let Some(watch) = state.watch.clone() {
                // The lock is the guest's to take for a wake while this looks.
                drop(state);
                let look = watch.look(self, next);
                state = self.state.lock().unwrap();
                match look {
                    Look::Ready => continue,
                    Look::Nap(Some(ns)) => nap = nap.min(ns),
                    Look::Nap(None) => {}
                }
                if state.woken || state.stopping {
                    continue;
                }
                nap = nap.min((next - self.now()).max(0));
            }
            let wait = Duration::from_nanos(nap as u64);
            state = self.changed.wait_timeout(state, wait).unwrap().0;
        }
    }

    /// Runs the timers due at `now`.
    ///
    /// # Safety
    /// The caller holds the device lock, under which the library frees its
    /// timers.
    pub unsafe fn run(&self, now: i64) {
        let due: Vec<usize> = {
            let state = self.state.lock().unwrap();
            let due = state.deadlines.iter().filter(|&(_, &at)| at <= now);
            due.map(|(&timer, _)| timer).collect()
        };
        for timer in due {
            // A callback may have cancelled or moved a later one.
            let still = {
                let mut state = self.state.lock().unwrap();
                let due = state.deadlines.get(&timer).is_some_and(|&at| at <= now);
                if due {
                    state.deadlines.remove(&timer);
                }
                due
            };
            if still {
                // SAFETY: An armed timer is live: the device drops timers
                // only under the device lock, which the caller holds, and so
                // runs alone on its device.
                let timer = unsafe { &*(timer as *const Timer) };
                // SAFETY: As above, the caller's lock lends the device.
                (timer.callback)(unsafe { &mut *timer.device });
            }
        }
    }
}

struct Timer {
    timers: Arc<Timers>,
    callback: fn(&mut base::State),
    device: *mut base::State,
}

pub(crate) struct TimerHandle(Box<Timer>);

impl TimerHandle {
    pub fn new(
        timers: &Arc<Timers>,
        callback: fn(&mut base::State),
        device: *mut base::State,
    ) -> Self {
        Self(Box::new(Timer {
            timers: Arc::clone(timers),
            callback,
            device,
        }))
    }

    fn key(&self) -> usize {
        ptr::from_ref(&*self.0) as usize
    }

    pub fn arm(&self, deadline: i64, earlier: bool) {
        self.0.timers.arm(self.key(), deadline, earlier);
    }

    pub fn cancel(&self) {
        self.0
            .timers
            .state
            .lock()
            .unwrap()
            .deadlines
            .remove(&self.key());
    }

    pub fn waker(&self) -> Waker {
        Waker {
            timers: Arc::clone(&self.0.timers),
            key: self.key(),
        }
    }
}

impl Drop for TimerHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
pub(crate) struct Waker {
    timers: Arc<Timers>,
    key: usize,
}

impl Waker {
    pub fn wake(&self) {
        // An overdue timer neither rearms nor interrupts the host's wait.
        self.timers.arm(self.key, self.timers.now() + 1, true);
        self.timers.wake();
    }
}
