use super::{Action, Commands, Desktop, SessionState, paces_desktop, state};
use crate::api::{GuestApplication, GuestTrayIcon, GuestWindowIcon};
use crate::config::Config;
use crate::logs::Archive;
use std::{
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_desktop::{Event, Tools};
use thufur_guest::protocol::message::{Feature, FirmwareSetting, MAX_WINDOWS};
use thufur_guest::{Agent, Fault};
use thufur_vmm_protocol::Severity;

#[derive(Default)]
pub(super) struct Reported {
    pub state: OnceLock<Arc<SessionState>>,
    pub artwork: Arc<Mutex<Option<Vec<u8>>>>,
    pub applications: Arc<Mutex<Vec<GuestApplication>>>,
    pub window_icons: Arc<Mutex<Vec<GuestWindowIcon>>>,
    pub tray: Arc<Mutex<Vec<GuestTrayIcon>>>,
    pub firmware: Arc<Mutex<Option<FirmwareSetting>>>,
    /// Whether the displays publish slowly: in seamless mode while every
    /// listed window shows its own picture, none a crop of the desktop.
    pub desktop_paced: Arc<AtomicBool>,
    pub commands: Arc<Commands>,
    notifications: Option<Mutex<crate::notifications::Forwarder>>,
    pacer: Pacer,
}

/// Coalesces frontend wakes to at most once per [`PACE`] because each wake
/// triggers a full library reload.
#[derive(Default)]
struct Pacer(Arc<Mutex<Paced>>);

#[derive(Default)]
struct Paced {
    woken: Option<Instant>,
    waiting: bool,
}

const PACE: Duration = Duration::from_millis(100);

impl Pacer {
    fn wake(&self, updates: &Arc<crate::Updates>) {
        let mut paced = self.0.lock().unwrap();
        if paced.waiting {
            return;
        }
        let now = Instant::now();
        let due = paced.woken.map_or(now, |woken| woken + PACE);
        if due <= now {
            paced.woken = Some(now);
            drop(paced);
            updates.notify();
            return;
        }
        paced.waiting = true;
        drop(paced);
        let (pacer, waking) = (Arc::clone(&self.0), Arc::clone(updates));
        let spawned = thread::Builder::new()
            .name("tools-reports".into())
            .spawn(move || {
                thread::sleep(due - now);
                let mut paced = pacer.lock().unwrap();
                (paced.woken, paced.waiting) = (Some(Instant::now()), false);
                drop(paced);
                waking.notify();
            });
        if spawned.is_err() {
            self.0.lock().unwrap().waiting = false;
            updates.notify();
        }
    }
}

impl Reported {
    pub(super) fn new(config: &Config, updates: &crate::Channels) -> Self {
        Self {
            notifications: (config.tools.notifications && config.supports_notifications())
                .then(|| Mutex::new(crate::notifications::Forwarder::new(config.id, updates))),
            ..Self::default()
        }
    }

    fn update(&self, state: &SessionState, change: impl FnOnce(&mut state::State)) {
        if state.update_unannounced(change) {
            self.pacer.wake(&state.updates);
        }
    }

    fn event(&self, event: Event, log: &Archive) {
        let Some(state) = self.state.get() else {
            return;
        };
        match event {
            Event::Connected(agent) => connected(state, Some(agent)),
            Event::Disconnected => {
                if let Some(forwarder) = &self.notifications {
                    forwarder.lock().unwrap().clear();
                }
                connected(state, None);
            }
            Event::Notification(id, content) => {
                if let Some(forwarder) = &self.notifications {
                    forwarder.lock().unwrap().change(id, content);
                }
            }
            Event::Faulted(fault) => {
                // A panic is Thufur's own failure; any other fault, the guest's.
                let severity = match fault {
                    Fault::Panic(_) => Severity::Error,
                    _ => Severity::Warning,
                };
                let message = format!("Thufur Tools closed a guest connection: {fault}.");
                let _ = log.record(severity, &message, None);
            }
            Event::GuestOffer(_) => {}
            Event::GuestDrag(token) => self.update(state, |state| state.guest_drag = token),
            Event::Windows(windows) => {
                let paced = paces_desktop(windows.as_deref());
                if self.desktop_paced.swap(paced, Ordering::SeqCst) != paced {
                    let _ = self.commands.send(Action::DesktopPaced(paced));
                }
                if let Some(windows) = &windows {
                    self.window_icons
                        .lock()
                        .unwrap()
                        .retain(|icon| windows.iter().any(|window| window.id == icon.window));
                }
                state.update_desktop(|desktop| desktop.windows = windows);
            }
            Event::Pointer(shape) => state.update_desktop(|desktop| desktop.pointer = shape),
            Event::PointerHeld(held) => self.update(state, |state| state.pointer_held = held),
            Event::PointerPosition(position) => {
                state.update_desktop(|desktop| desktop.pointer_position = Some(position));
            }
            Event::Media(player) => self.update(state, |state| {
                state.media = player;
                state.media_at = Some(Instant::now());
            }),
            Event::Network(network) => self.update(state, |state| {
                if let Some(tools) = &mut state.tools {
                    tools.host_name = (!network.host_name.is_empty()).then_some(network.host_name);
                    tools.addresses = network.addresses;
                }
            }),
            Event::Applications(list) => {
                *self.applications.lock().unwrap() = list
                    .into_iter()
                    .map(|application| GuestApplication {
                        id: application.id,
                        name: application.name,
                        icon: None,
                    })
                    .collect();
                self.update(state, |state| state.applications += 1);
            }
            Event::ApplicationIcon(id, png) => {
                if let Some(application) = self
                    .applications
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|application| application.id == id)
                {
                    application.icon = Some(thufur_mcp::base64::encode(&png));
                }
                self.update(state, |state| state.applications += 1);
            }
            Event::WindowIcon(window, png) => {
                let mut icons = self.window_icons.lock().unwrap();
                // An icon may come before the list with its window, so a
                // window's latest stands, and the oldest go past what one
                // list can show.
                icons.retain(|icon| icon.window != window);
                if icons.len() >= MAX_WINDOWS {
                    icons.remove(0);
                }
                icons.push(GuestWindowIcon {
                    window,
                    icon: thufur_mcp::base64::encode(&png),
                });
                drop(icons);
                self.update(state, |state| state.window_icons += 1);
            }
            Event::Tray(icons) => {
                let mut held = self.tray.lock().unwrap();
                let images: Vec<_> = held.drain(..).collect();
                held.extend(icons.into_iter().map(|icon| {
                    GuestTrayIcon {
                        id: icon.id,
                        image: images
                            .iter()
                            .find(|held| held.id == icon.id)
                            .and_then(|held| held.image.clone()),
                        tip: icon.tip,
                        promoted: icon.promoted,
                    }
                }));
                self.update(state, |state| state.tray += 1);
            }
            Event::TrayImage(id, png) => {
                if let Some(icon) = self
                    .tray
                    .lock()
                    .unwrap()
                    .iter_mut()
                    .find(|icon| icon.id == id)
                {
                    icon.image = Some(thufur_mcp::base64::encode(&png));
                }
                self.update(state, |state| state.tray += 1);
            }
            Event::FirmwareRestart(setting) => *self.firmware.lock().unwrap() = Some(setting),
            Event::Artwork(image) => {
                *self.artwork.lock().unwrap() = image;
                self.update(state, |state| state.artwork += 1);
            }
            Event::GuestTools(tools) => {
                let tools = state::VmwareTools {
                    description: tools.tools,
                    system: tools.system,
                    host_name: tools.host_name,
                    address: tools.address,
                    resolution: tools.resolution,
                };
                self.update(state, |state| {
                    state.vmware_tools = (tools != state::VmwareTools::default()).then_some(tools);
                });
            }
        }
    }
}

fn connected(state: &SessionState, agent: Option<Agent>) {
    let offers = |feature| {
        agent
            .as_ref()
            .is_some_and(|agent| agent.capabilities.iter().any(|c| c.feature == feature))
    };
    let resolution = offers(Feature::RESOLUTION);
    let folders = offers(Feature::FOLDERS);
    // Each window shows apart from what covers it only where it is captured.
    let seamless = offers(Feature::WINDOW_LIST) && offers(Feature::WINDOW_CAPTURE);
    state.update(|state| {
        state.tools = agent.as_ref().map(|agent| state::ThufurTools {
            system: agent.name.clone(),
            version: agent.version.clone(),
            host_name: None,
            addresses: Vec::new(),
            resolution,
            folders,
        });
        state.tools_outdated = agent
            .as_ref()
            .is_some_and(|agent| thufur_guest::protocol::agent_outdated(&agent.version));
        state.seamless = seamless;
        state.pointer_held = None;
    });
    state.update_desktop(|desktop| *desktop = Desktop::default());
}

pub(super) fn start(
    config: &Config,
    runtime: &Path,
    reported: &Arc<Reported>,
    log: &Archive,
) -> Result<Option<Arc<Tools>>, String> {
    let guest_tools = config.supports_guest_tools();
    let vmport = config.has_vmport();
    if !guest_tools && !vmport {
        return Ok(None);
    }
    let folders = guest_tools.then(|| crate::sharing::folder_items(&config.sharing));
    let clipboard = config.tools.clipboard;
    let policy = thufur_guest::Policy {
        clipboard_to_guest: clipboard.crosses_to_guest(),
        clipboard_to_host: clipboard.crosses_to_host(),
        drag: true,
        folders: folders.as_ref().is_some_and(|items| !items.is_empty()),
        media: true,
        notifications: reported.notifications.is_some(),
        windows: true,
        commands: config.tools.commands,
        resolution: config.graphics.resizes(),
        firmware: true,
    };
    let held = Arc::clone(reported);
    let log = log.clone();
    let report: thufur_desktop::Report = Arc::new(move |event| held.event(event, &log));
    let tools = Tools::start(&runtime.join("g"), policy, Some(report))
        .map_err(|e| format!("Cannot start Thufur Tools: {e}"))?;
    if vmport {
        tools
            .serve_vmport(&runtime.join("v"))
            .map_err(|e| format!("Cannot serve VMware Tools: {e}"))?;
    }
    if config.has_shared_folder_device() {
        tools
            .serve_files(&runtime.join("f"))
            .map_err(|e| format!("Cannot serve the shared folder: {e}"))?;
    }
    tools.share(folders.unwrap_or_default());
    tools.set_media(true);
    Ok(Some(Arc::new(tools)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn a_burst_of_reports_wakes_the_frontend_once_and_once_after() {
        let woken = Arc::new(AtomicUsize::new(0));
        let updates = Arc::new(crate::Updates::default());
        let counting = Arc::clone(&woken);
        updates.set(Some(Box::new(move || {
            counting.fetch_add(1, Ordering::SeqCst);
        })));
        let pacer = Pacer::default();
        for _ in 0..1000 {
            pacer.wake(&updates);
        }
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        thread::sleep(PACE * 3);
        assert_eq!(woken.load(Ordering::SeqCst), 2);
    }
}
