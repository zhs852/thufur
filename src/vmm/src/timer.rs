//! Guest-clock timer queue. Callbacks run outside the queue's lock so devices
//! can take their own lock and re-arm a timer inside a callback.
use crate::{clock::Clock, host::alarm::Alarm};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

type Callback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    /// `(deadline_ns, timer_id)` in guest time.
    armed: BTreeMap<(u64, u64), Callback>,
    deadlines: HashMap<u64, u64>,
    next: u64,
    closed: bool,
}

struct Shared {
    clock: Arc<Clock>,
    state: Mutex<State>,
    changed: Alarm,
}

pub struct Queue {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Queue {
    pub fn new(clock: Arc<Clock>) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            clock,
            state: Mutex::default(),
            changed: Alarm::new()?,
        });
        let watching = Arc::downgrade(&shared);
        shared.clock.watch(move || {
            if let Some(shared) = watching.upgrade() {
                // Under the lock, the thread either waits already or has yet
                // to read the clock.
                let _state = shared.state.lock().unwrap();
                shared.changed.notify();
            }
        });
        let running = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("timers".into())
            .spawn(move || run(&running))?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    pub fn timer(&self, callback: impl Fn() + Send + Sync + 'static) -> Timer {
        let mut state = self.shared.state.lock().unwrap();
        state.next += 1;
        Timer {
            shared: Arc::clone(&self.shared),
            id: state.next,
            callback: Arc::new(callback),
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.changed.notify();
        if let Some(thread) = self.thread.lock().unwrap().take()
            && thread.thread().id() != thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

fn run(shared: &Shared) {
    let mut state = shared.state.lock().unwrap();
    while !state.closed {
        let wait = state
            .armed
            .keys()
            .next()
            .and_then(|&(at, _)| shared.clock.until_nanoseconds(at));
        if wait != Some(Duration::ZERO) {
            state = shared.changed.wait(&shared.state, state, wait);
            continue;
        }
        let ((_, id), callback) = state.armed.pop_first().expect("the first timer");
        state.deadlines.remove(&id);
        drop(state);
        callback();
        state = shared.state.lock().unwrap();
    }
}

pub struct Timer {
    shared: Arc<Shared>,
    id: u64,
    callback: Callback,
}

impl Timer {
    /// Fires at `at` ns of guest time, replacing any earlier deadline.
    pub fn arm(&self, at: u64) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(old) = state.deadlines.insert(self.id, at) {
            state.armed.remove(&(old, self.id));
        }
        state
            .armed
            .insert((at, self.id), Arc::clone(&self.callback));
        self.shared.changed.notify();
    }

    pub fn cancel(&self) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(old) = state.deadlines.remove(&self.id) {
            state.armed.remove(&(old, self.id));
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::clock;
    use std::sync::mpsc;

    #[test]
    fn a_timer_follows_the_clock_as_it_is_set_and_started() {
        let clock = Arc::new(Clock::paused_at(0));
        let queue = Queue::new(Arc::clone(&clock)).unwrap();
        let (fired, fires) = mpsc::channel();
        let timer = queue.timer(move || fired.send(()).unwrap());
        let millisecond = clock::ticks(Duration::from_millis(1));
        let wait = Duration::from_secs(10);
        timer.arm(1_000_000);
        fires.recv_timeout(Duration::from_millis(20)).unwrap_err();
        clock.pause_at(millisecond);
        fires.recv_timeout(wait).unwrap();
        timer.arm(2_000_000);
        clock.resume();
        fires.recv_timeout(wait).unwrap();

        timer.arm(u64::MAX);
        fires.recv_timeout(Duration::from_millis(20)).unwrap_err();
        timer.arm(clock.nanoseconds() + 1_000_000);
        fires.recv_timeout(wait).unwrap();
    }
}
