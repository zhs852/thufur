use crate::{Signals, signals::HOLD, vcpu::Shared};
use std::{
    ptr,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
/// Holds peer vCPUs outside generated code at block boundaries.
///
/// Only dispatchers participate, and a waiter yields while another hold is
/// active. Waiters spin briefly before sleeping because frequent
/// single-instruction holds (e.g. split locks) make sleep/wake too expensive.
#[derive(Default)]
pub(crate) struct Gate {
    /// Taken for each change of the state below, which waiters read without
    /// it while they spin.
    lock: Mutex<()>,
    changed: Condvar,
    inside: AtomicU32,
    held: AtomicBool,
    sleepers: AtomicU32,
}

const SPIN: Duration = Duration::from_micros(50);

impl Gate {
    fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait_until(&self, ready: impl Fn() -> bool) -> MutexGuard<'_, ()> {
        let start = Instant::now();
        while !ready() && start.elapsed() < SPIN {
            std::hint::spin_loop();
        }
        let mut guard = self.lock();
        while !ready() {
            self.sleepers.fetch_add(1, SeqCst);
            guard = self.changed.wait(guard).unwrap_or_else(|e| e.into_inner());
            self.sleepers.fetch_sub(1, SeqCst);
        }
        guard
    }

    fn notify(&self) {
        if self.sleepers.load(SeqCst) != 0 {
            self.changed.notify_all();
        }
    }

    pub(crate) fn enter(&self) {
        let _guard = self.wait_until(|| !self.held.load(SeqCst));
        self.inside.fetch_add(1, SeqCst);
    }

    pub(crate) fn leave(&self) {
        let guard = self.lock();
        self.inside.fetch_sub(1, SeqCst);
        drop(guard);
        self.notify();
    }

    /// No peer may still be using an old mapping when the guest reuses a
    /// page. Peers already outside will see the request when they enter.
    pub(crate) fn synchronize(&self, shared: &Shared, own: &Signals) {
        if self.inside.load(SeqCst) > 1 {
            self.hold(shared, own);
            self.release(shared);
        }
    }

    pub(crate) fn hold(&self, shared: &Shared, own: &Signals) {
        let mut guard = self.lock();
        while self.held.load(SeqCst) {
            self.inside.fetch_sub(1, SeqCst);
            drop(guard);
            self.notify();
            guard = self.wait_until(|| !self.held.load(SeqCst));
            self.inside.fetch_add(1, SeqCst);
        }
        self.held.store(true, SeqCst);
        drop(guard);
        // A vCPU asleep in a halt is outside already and needs no waking.
        for peer in shared.peers.lock().unwrap().iter() {
            if !ptr::eq(Arc::as_ptr(&peer.signals), own) {
                peer.signals.exit.fetch_or(HOLD, SeqCst);
            }
        }
        drop(self.wait_until(|| self.inside.load(SeqCst) == 1));
    }

    pub(crate) fn release(&self, shared: &Shared) {
        for peer in shared.peers.lock().unwrap().iter() {
            peer.signals.exit.fetch_and(!HOLD, SeqCst);
        }
        let guard = self.lock();
        self.held.store(false, SeqCst);
        drop(guard);
        self.notify();
    }
}
