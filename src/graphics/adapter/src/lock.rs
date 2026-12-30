//! Prioritizes guest register accesses over the device thread's decoding slices
//! so a vCPU is not starved across consecutive slices (which stalls interrupts
//! and DPCs such as audio). The device thread starts a slice only when no guest
//! access is waiting and none finished within `GRACE`.
use std::{
    hint,
    ops::{Deref, DerefMut},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// How long the device thread still leaves the lock alone after an access:
/// longer than the gap between the accesses of one driver call and its
/// next, which shorter graces measurably left waiting for whole slices.
const GRACE: Duration = Duration::from_micros(50);
/// The longest the device thread defers a slice to a guest that keeps
/// polling its registers, which needs the slice to make progress.
const DEFER: Duration = Duration::from_millis(1);

pub struct Lock<T> {
    inner: Mutex<T>,
    guests: AtomicUsize,
    /// When the grace after the last guest access ends, in nanoseconds
    /// since `epoch`.
    grace: AtomicU64,
    epoch: Instant,
}

impl<T> Lock<T> {
    pub fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
            guests: AtomicUsize::new(0),
            grace: AtomicU64::new(0),
            epoch: Instant::now(),
        }
    }

    pub fn guest(&self) -> Guest<'_, T> {
        self.guests.fetch_add(1, Ordering::SeqCst);
        Guest {
            lock: self,
            guard: Some(self.inner.lock().unwrap()),
        }
    }

    pub fn slice(&self) -> MutexGuard<'_, T> {
        self.slice_within(DEFER)
    }

    fn slice_within(&self, defer: Duration) -> MutexGuard<'_, T> {
        let start = Instant::now();
        while self.guest_turn() && start.elapsed() < defer {
            hint::spin_loop();
        }
        self.inner.lock().unwrap()
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.inner.lock().unwrap()
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    fn guest_turn(&self) -> bool {
        self.guests.load(Ordering::SeqCst) != 0 || self.now() < self.grace.load(Ordering::Relaxed)
    }
}

pub struct Guest<'a, T> {
    lock: &'a Lock<T>,
    guard: Option<MutexGuard<'a, T>>,
}

impl<T> Deref for Guest<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.guard.as_ref().expect("a held lock")
    }
}

impl<T> DerefMut for Guest<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().expect("a held lock")
    }
}

impl<T> Drop for Guest<'_, T> {
    fn drop(&mut self) {
        // Released before the access counts as over, so the device thread
        // never finds the lock still held once it may take it.
        self.guard = None;
        let lock = self.lock;
        let grace = lock.now() + GRACE.as_nanos() as u64;
        lock.grace.store(grace, Ordering::Relaxed);
        lock.guests.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn a_waiting_guest_goes_before_the_next_slice() {
        let lock = Lock::new(Vec::new());
        thread::scope(|scope| {
            let slice = lock.slice();
            let guest = scope.spawn(|| lock.guest().push("guest"));
            while lock.guests.load(Ordering::SeqCst) == 0 {
                thread::yield_now();
            }
            drop(slice);
            // Long enough for the guest thread to wake on any host.
            lock.slice_within(Duration::from_secs(10)).push("slice");
            guest.join().unwrap();
        });
        assert_eq!(*lock.lock(), ["guest", "slice"]);
    }
}
