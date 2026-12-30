//! Drives BlackBerry 10's boot menu over VGA/keyboard on guest time (so
//! pause stops it) without modifying the disk.
use crate::{
    clock::Clock,
    control::Keys,
    device::vga::Vga,
    timer::{Queue, Timer},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const COLUMNS: usize = 80;
const ROWS: usize = 25;
const POLL: Duration = Duration::from_millis(100);
/// How long a key stays down, and up before the next one.
const KEY: Duration = Duration::from_millis(60);
const LIMIT: Duration = Duration::from_secs(120);

const USAGE_ENTER: u8 = 0x28;
const USAGE_1: u8 = 0x1e;

pub type Notice = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct Prompts {
    partition_selected: bool,
    menu_opened: bool,
    finished: bool,
}

impl Prompts {
    fn answer(&mut self, text: &str, label: &str) -> Result<Vec<u8>, String> {
        // The first prompt includes the actual default partition. Enter
        // accepts it.
        if !self.partition_selected
            && !text.contains("QNX v1.2b Boot Loader:")
            && text.contains("Press F1-F4 to select drive or select partition 1,2,3,4?")
        {
            self.partition_selected = true;
            return Ok(vec![USAGE_ENTER]);
        }
        // Match the current menu and its label rather than assuming fixed
        // indices.
        if text.contains("Available boot options:") && text.contains("Please select device type:") {
            self.finished = true;
            let choice = text.lines().find_map(|line| {
                let (number, entry) = line.trim().split_once(") ")?;
                let digit = *number.as_bytes().first()?;
                (entry.trim() == label && number.len() == 1 && (b'1'..=b'9').contains(&digit))
                    .then_some(digit - b'1')
            });
            let choice = choice.ok_or("This simulator does not offer the selected BlackBerry device type. Select an available device in the guest boot menu.")?;
            return Ok(vec![USAGE_1 + choice, USAGE_ENTER]);
        }
        if !self.menu_opened && text.contains("Press [Enter] to select which device to boot into.")
        {
            self.menu_opened = true;
            return Ok(vec![USAGE_ENTER]);
        }
        Ok(Vec::new())
    }
}

fn lines(screen: &[u8]) -> String {
    screen
        .chunks(COLUMNS)
        .flat_map(|row| {
            row.iter()
                .map(|&byte| {
                    if byte.is_ascii_graphic() {
                        char::from(byte)
                    } else {
                        ' '
                    }
                })
                .chain(['\n'])
        })
        .collect()
}

#[derive(Default)]
struct State {
    prompts: Prompts,
    pending: VecDeque<(u8, bool)>,
}

pub struct BootMenu {
    label: String,
    vga: Arc<Vga>,
    keys: Arc<dyn Keys>,
    clock: Arc<Clock>,
    notice: Notice,
    state: Mutex<State>,
    timer: OnceLock<Timer>,
}

impl BootMenu {
    pub fn start(
        label: String,
        vga: Arc<Vga>,
        keys: Arc<dyn Keys>,
        clock: Arc<Clock>,
        queue: &Queue,
        notice: Notice,
    ) -> Arc<Self> {
        let menu = Arc::new(Self {
            label,
            vga,
            keys,
            clock,
            notice,
            state: Mutex::default(),
            timer: OnceLock::new(),
        });
        let weak = Arc::downgrade(&menu);
        let _ = menu.timer.set(queue.timer(move || {
            if let Some(menu) = weak.upgrade() {
                menu.tick();
            }
        }));
        menu.arm(POLL);
        menu
    }

    /// Stops watching, for a machine that continues a saved state.
    pub fn stop(&self) {
        if let Some(timer) = self.timer.get() {
            timer.cancel();
        }
    }

    fn arm(&self, after: Duration) {
        if let Some(timer) = self.timer.get() {
            timer.arm(self.clock.nanoseconds() + after.as_nanos() as u64);
        }
    }

    fn tick(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some((usage, down)) = state.pending.pop_front() {
            self.keys.key(usage, down);
            return self.arm(KEY);
        }
        if state.prompts.finished {
            return;
        }
        if self.clock.nanoseconds() >= LIMIT.as_nanos() as u64 {
            state.prompts.finished = true;
            drop(state);
            let error = "Automatic BlackBerry device selection timed out. Select the device in the guest boot menu.";
            return (self.notice)(error.into());
        }
        let Some(screen) = self.vga.text(COLUMNS, ROWS) else {
            return self.arm(POLL);
        };
        match state.prompts.answer(&lines(&screen), &self.label) {
            Ok(keys) => {
                let wait = if keys.is_empty() { POLL } else { KEY };
                state
                    .pending
                    .extend(keys.into_iter().flat_map(|key| [(key, true), (key, false)]));
                self.arm(wait);
            }
            Err(error) => {
                drop(state);
                (self.notice)(error);
            }
        }
    }
}
