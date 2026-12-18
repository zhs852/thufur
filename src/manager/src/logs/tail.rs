//! The last of what the VMM wrote to standard error, kept to explain how it
//! ended. Reports arrive separately on the control channel.
use std::{
    collections::VecDeque,
    io::Read,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

const KEPT: usize = 16 * 1024;

pub(crate) struct Tail {
    kept: Arc<Mutex<VecDeque<u8>>>,
    reader: JoinHandle<()>,
}

impl Tail {
    /// Reads `stream` to its end on a thread of its own.
    pub fn follow(mut stream: impl Read + Send + 'static) -> Self {
        let kept = Arc::new(Mutex::new(VecDeque::with_capacity(KEPT)));
        let filling = Arc::clone(&kept);
        let reader = thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count) = stream.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                let mut kept = filling.lock().unwrap();
                kept.extend(&buffer[..count]);
                let over = kept.len().saturating_sub(KEPT);
                kept.drain(..over);
            }
        });
        Self { kept, reader }
    }

    /// Waits for the stream to end; the whole lines it kept, if any.
    pub fn finish(self) -> Option<String> {
        let _ = self.reader.join();
        let kept: Vec<u8> = self.kept.lock().unwrap().iter().copied().collect();
        let text = String::from_utf8_lossy(&kept);
        let text = match kept.len() == KEPT {
            true => text.split_once('\n').map_or("", |(_, rest)| rest),
            false => &text,
        };
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }
}
