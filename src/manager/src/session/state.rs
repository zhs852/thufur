use crate::config::PortMapping;
use serde::Serialize;
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Stopped,
    Starting,
    Running,
    Paused,
    Saving,
    Saved,
    Stopping,
}
impl Status {
    pub fn active(self) -> bool {
        !matches!(self, Self::Stopped | Self::Saved)
    }
}

/// The Thufur Tools agent connected to a machine, the system it names and
/// the guest's names on its network, once it reports them.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ThufurTools {
    pub system: String,
    pub version: String,
    pub host_name: Option<String>,
    pub addresses: Vec<String>,
    /// Whether the agent sets Windows' resolution to the window's size.
    pub resolution: bool,
    /// Whether the agent shows the shared items.
    pub folders: bool,
}

/// VMware Tools in the guest, as it describes itself and its guest.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct VmwareTools {
    pub description: Option<String>,
    pub system: Option<String>,
    pub host_name: Option<String>,
    pub address: Option<String>,
    /// Whether the tools set the guest's displays to the window's size.
    pub resolution: bool,
}

/// A USB device of the host's on the machine, by its ID.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UsbDevice {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct State {
    pub status: Status,
    pub error: Option<String>,
    pub display_error: Option<String>,
    pub native_display_active: bool,
    /// Whether the guest put the machine to sleep, which a key press, a click
    /// or the power button ends.
    pub asleep: bool,
    /// Whether the guest reads the tablet's positions; without, the console
    /// captures the pointer on a click and sends motion.
    pub absolute_pointer: bool,
    pub ports: Vec<PortMapping>,
    pub pid: Option<u32>,
    pub save_ready: bool,
    pub save_generation: u64,
    pub ves_ready: bool,
    pub usb: Vec<UsbDevice>,
    pub tools: Option<ThufurTools>,
    /// Whether that agent is older than the one the app carries.
    pub tools_outdated: bool,
    /// What VMware Tools in the guest says of itself and its guest, through
    /// the backdoor port's guest RPC.
    pub vmware_tools: Option<VmwareTools>,
    /// A guest drag ready to leave the machine's view, by the token
    /// `thufur_desktop_drag_out` takes.
    pub guest_drag: Option<u64>,
    /// Whether the agent lists the guest's windows, for seamless mode.
    pub seamless: bool,
    pub pointer_held: Option<thufur_guest::protocol::message::Hold>,
    /// The guest's player, when it was reported, and a number that changes
    /// with its artwork.
    pub media: Option<thufur_guest::protocol::message::Player>,
    #[serde(skip)]
    pub media_at: Option<std::time::Instant>,
    pub artwork: u64,
    /// A number that changes with what the guest can open.
    pub applications: u64,
    /// A number that changes with the icons of the guest's windows.
    pub window_icons: u64,
    /// A number that changes with the guest's notification area.
    pub tray: u64,
    /// A number that changes with each reset of the machine, which takes its
    /// display away until the firmware shows a picture again.
    pub resets: u64,
}

impl State {
    /// The guest's address on its network, once its Tools tell it.
    pub fn address(&self) -> Option<&String> {
        let thufur = (self.tools.as_ref()).and_then(|tools| tools.addresses.first());
        let vmware = (self.vmware_tools.as_ref()).and_then(|tools| tools.address.as_ref());
        thufur.or(vmware)
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            status: Status::Stopped,
            error: None,
            display_error: None,
            native_display_active: false,
            asleep: false,
            absolute_pointer: true,
            ports: Vec::new(),
            pid: None,
            save_ready: false,
            save_generation: 0,
            ves_ready: false,
            usb: Vec::new(),
            tools: None,
            tools_outdated: false,
            vmware_tools: None,
            guest_drag: None,
            seamless: false,
            pointer_held: None,
            media: None,
            media_at: None,
            artwork: 0,
            applications: 0,
            window_icons: 0,
            tray: 0,
            resets: 0,
        }
    }
}

/// What seamless mode follows of the guest's desktop. It changes as often as
/// the guest's windows move, so it reaches the frontend apart from [`State`],
/// whose every change refreshes the whole library.
#[derive(Clone, Default, PartialEq, Serialize)]
pub struct Desktop {
    /// The guest's windows while seamless mode is on, front-most first, or
    /// none while the guest cannot list them.
    pub windows: Option<Vec<thufur_guest::protocol::message::Window>>,
    /// The guest pointer's shape while seamless mode is on.
    pub pointer: thufur_guest::protocol::message::PointerShape,
    /// Where the guest's pointer is while a program holds it, and where it
    /// was let go.
    pub pointer_position: Option<thufur_guest::protocol::message::Position>,
}

pub(super) struct SessionState {
    pub(super) value: Mutex<State>,
    pub(super) changed: Condvar,
    pub(super) updates: Arc<crate::Updates>,
    pub(super) desktop: Mutex<Desktop>,
    pub(super) desktop_updates: Arc<crate::Updates>,
    /// When the host last did something with the machine: input, a window
    /// change or any other request that means someone is using it. A machine
    /// left alone long enough pauses itself when its configuration asks.
    pub(super) activity: Mutex<Instant>,
    /// Whether agents may use the machines now, shared with the manager: a
    /// machine that leaves its idle pause unset stays running while they may.
    pub(super) agents_enabled: Arc<AtomicBool>,
}

impl SessionState {
    pub(super) fn get(&self) -> State {
        self.value.lock().unwrap().clone()
    }

    pub(super) fn update(&self, change: impl FnOnce(&mut State)) {
        if self.update_unannounced(change) {
            self.updates.notify();
        }
    }

    /// Applies `change` without waking the frontend, which the caller does
    /// if it returns that something changed.
    pub(super) fn update_unannounced(&self, change: impl FnOnce(&mut State)) -> bool {
        let mut state = self.value.lock().unwrap();
        let previous = state.clone();
        change(&mut state);
        let changed = *state != previous;
        drop(state);
        if changed {
            self.changed.notify_all();
        }
        changed
    }

    pub(super) fn touch(&self) {
        *self.activity.lock().unwrap() = Instant::now();
    }

    /// How long nothing has been done with the machine.
    pub(super) fn idle(&self) -> Duration {
        self.activity.lock().unwrap().elapsed()
    }

    /// Whether agents may use the machines now.
    pub(super) fn agents_enabled(&self) -> bool {
        self.agents_enabled.load(Ordering::Acquire)
    }

    pub(super) fn desktop(&self) -> Desktop {
        self.desktop.lock().unwrap().clone()
    }

    pub(super) fn update_desktop(&self, change: impl FnOnce(&mut Desktop)) {
        let mut desktop = self.desktop.lock().unwrap();
        let previous = desktop.clone();
        change(&mut desktop);
        let changed = *desktop != previous;
        drop(desktop);
        if changed {
            self.desktop_updates.notify();
        }
    }
}
