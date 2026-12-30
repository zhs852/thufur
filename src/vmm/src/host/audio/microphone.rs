//! The guest's microphone, which opens the host's input only while the
//! guest records, so the host shows the microphone in use only then.
use super::{HostInput, Input, Ring};
use crate::report::{self, Source};
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

#[derive(Default)]
struct Demand {
    recording: bool,
    ended: bool,
}

pub struct Microphone {
    ring: Arc<Ring>,
    demand: Arc<(Mutex<Demand>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Microphone {
    pub fn new() -> Arc<Self> {
        let ring = Arc::new(Ring::default());
        let demand = Arc::new((Mutex::new(Demand::default()), Condvar::new()));
        let thread = {
            let (ring, demand) = (Arc::clone(&ring), Arc::clone(&demand));
            // Opening a device can take a while, so it happens here rather
            // than on a vCPU's or the sound thread's time.
            thread::spawn(move || {
                let (state, changed) = &*demand;
                let mut input = None;
                let mut state = state.lock().unwrap();
                while !state.ended {
                    if state.recording != input.is_some() {
                        drop(state);
                        input = match input {
                            Some(_) => None,
                            None => HostInput::start(Arc::clone(&ring))
                                .inspect_err(|error| {
                                    report::warning(Source::Vmm, format!("No microphone: {error}"))
                                })
                                .ok(),
                        };
                        state = demand.0.lock().unwrap();
                        // A device that would not open is not tried again
                        // until the guest stops and starts recording.
                        if input.is_none() && state.recording {
                            state = changed
                                .wait_while(state, |s| s.recording && !s.ended)
                                .unwrap();
                        }
                        continue;
                    }
                    state = changed.wait(state).unwrap();
                }
            })
        };
        Arc::new(Self {
            ring,
            demand,
            thread: Some(thread),
        })
    }

    pub fn ring(&self) -> &Ring {
        &self.ring
    }

    pub fn demand(&self, recording: bool) {
        let (state, changed) = &*self.demand;
        let mut state = state.lock().unwrap();
        if state.recording != recording {
            state.recording = recording;
            changed.notify_all();
        }
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        self.demand.0.lock().unwrap().ended = true;
        self.demand.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
