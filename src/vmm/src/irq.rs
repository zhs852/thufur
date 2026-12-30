use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

/// Devices own the level and re-drive it on restore; lines carry no saved state.
pub trait Line: Send + Sync {
    fn set(&self, level: bool);
}

pub struct Shared {
    line: Box<dyn Line>,
    raised: Mutex<u64>,
    sources: AtomicU32,
}

impl Shared {
    pub fn new(line: Box<dyn Line>) -> Arc<Self> {
        Arc::new(Self {
            line,
            raised: Mutex::new(0),
            sources: AtomicU32::new(0),
        })
    }

    pub fn source(self: &Arc<Self>) -> Box<dyn Line> {
        let index = self.sources.fetch_add(1, Ordering::Relaxed);
        assert!(index < 64, "at most 64 sources share a line");
        Box::new(Source {
            shared: Arc::clone(self),
            bit: 1 << index,
        })
    }
}

struct Source {
    shared: Arc<Shared>,
    bit: u64,
}

impl Line for Source {
    fn set(&self, level: bool) {
        let mut raised = self.shared.raised.lock().unwrap();
        *raised = *raised & !self.bit | if level { self.bit } else { 0 };
        self.shared.line.set(*raised != 0);
    }
}

pub trait Msi: Send + Sync {
    fn send(&self, address: u64, data: u32);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Recorded(Arc<Mutex<Vec<bool>>>);

    impl Line for Recorded {
        fn set(&self, level: bool) {
            self.0.lock().unwrap().push(level);
        }
    }

    #[test]
    fn a_shared_line_stays_raised_while_any_source_raises_it() {
        let levels = Arc::new(Mutex::new(Vec::new()));
        let shared = Shared::new(Box::new(Recorded(Arc::clone(&levels))));
        let (display, sound) = (shared.source(), shared.source());
        display.set(true);
        sound.set(false);
        sound.set(true);
        display.set(false);
        sound.set(false);
        assert_eq!(*levels.lock().unwrap(), [true, true, true, true, false]);
    }
}
