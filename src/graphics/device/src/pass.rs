use crate::Waker;
use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Progress {
    Running,
    Completed,
    Failed,
}

pub struct Signal {
    state: AtomicU8,
    waker: Option<Waker>,
}

impl Signal {
    pub fn new(waker: Option<Waker>) -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(Progress::Running as u8),
            waker,
        })
    }

    pub fn state(&self) -> Progress {
        match self.state.load(Ordering::Acquire) {
            0 => Progress::Running,
            1 => Progress::Completed,
            _ => Progress::Failed,
        }
    }

    pub fn start(&self) {
        self.state.store(Progress::Running as u8, Ordering::Relaxed);
    }

    pub fn data(self: &Arc<Self>) -> *mut c_void {
        Arc::as_ptr(self).cast_mut().cast()
    }
}

pub extern "C" fn pass_done(data: *mut c_void, completed: bool) {
    // SAFETY: The signal the pass lent, which it keeps until the pass
    // finishes.
    let signal = unsafe { &*data.cast::<Signal>() };
    let state = if completed {
        Progress::Completed
    } else {
        Progress::Failed
    };
    signal.state.store(state as u8, Ordering::Release);
    if let Some(waker) = &signal.waker {
        waker.wake();
    }
}
