//! `thufur run`'s Thufur Tools session: the carrier connects to its socket,
//! the monitor sees the agent arrive and leave and what the guest offers, and
//! reads and writes the guest's clipboard, as an outside client does.
use serde_json::json;
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use thufur_desktop::Event;
use thufur_guest::{
    Agent, Channel, Clipboard, Desktop, Fault, GuestTools, Policy,
    protocol::{
        StreamId,
        message::{
            Answer, FirmwareSetting, Hold, Item, Offer, Outcome, PointerShape, Position, Query,
            TrayClick, WindowControl,
        },
    },
};

/// How long a read of the guest's clipboard waits for the agent.
const READ: Duration = Duration::from_secs(10);
/// How long a query waits for the agent, which takes longer than a capture's
/// first frame may.
const QUERY: Duration = Duration::from_secs(8);

/// Where the session's events go: the monitor's output, or nowhere.
pub type Report = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// What the monitor asks of this run's session.
pub trait Session: Send + Sync {
    fn agent(&self) -> Option<Agent>;
    /// The guest's names on its network, as its agent last reported them.
    fn network(&self) -> Option<thufur_guest::protocol::message::Network> {
        None
    }
    fn write_clipboard(&self, text: &str) -> Result<(), String>;
    fn read_clipboard(&self) -> Result<Clipboard, String>;
    fn query(&self, query: Query) -> Result<Answer, String>;
    fn window_control(&self, window: u64, control: WindowControl);
    /// Treats the machine as focused or not, as a click into or away from
    /// its window does.
    fn focus(&self, focused: bool);
    /// Has the agent list and capture its windows, or stop.
    fn seamless(&self, on: bool);
    fn launch(&self, id: u32);
    /// Clicks a listed notification-area icon, opening what it opens at `at`.
    fn tray_click(&self, id: u32, click: TrayClick, at: Position);
    /// Closes the menu the last secondary click on an icon opened.
    fn tray_dismiss(&self);
    fn serve_vmport(&self, socket: &Path) -> Result<(), String>;
    fn serve_files(&self, socket: &Path) -> Result<(), String>;
    /// Has the guest's tools shut it down or restart it: Thufur Tools, else
    /// VMware Tools; false when neither listens.
    fn guest_power(&self, restart: bool) -> bool;
    /// What VMware Tools in the guest says of itself and its guest.
    fn guest_tools(&self) -> GuestTools;
    /// Has VMware Tools set the guest's displays to `heads`; false when
    /// none serves resolutions.
    fn guest_topology(&self, heads: &[(u32, u32)]) -> bool;
    /// Runs a program in the guest as its signed-in user, ending it after
    /// `limit`.
    fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: Duration,
    ) -> Result<thufur_guest::Ran, String>;
    /// Writes a file in the guest as its signed-in user.
    fn put_file(&self, path: &str, source: Box<dyn Read + Send>, size: u64) -> Result<u64, String>;
    fn get_file(&self, path: &str, sink: thufur_guest::Sink) -> Result<u64, String>;
    fn media(&self, command: thufur_guest::protocol::message::MediaCommand);
    /// The firmware setting the guest asked to restart with, which the run
    /// applies once the guest has shut down.
    fn firmware_restart(&self) -> Option<FirmwareSetting> {
        None
    }
}

/// How long a file may take to cross.
const FILE: Duration = Duration::from_secs(600);

impl Session for thufur_desktop::Tools {
    fn agent(&self) -> Option<Agent> {
        thufur_desktop::Tools::agent(self)
    }

    fn write_clipboard(&self, text: &str) -> Result<(), String> {
        thufur_desktop::Tools::write_clipboard(self, text)
    }

    fn read_clipboard(&self) -> Result<Clipboard, String> {
        thufur_desktop::Tools::read_clipboard(self)
    }

    fn query(&self, query: Query) -> Result<Answer, String> {
        thufur_desktop::Tools::query(self, query)
    }

    fn window_control(&self, window: u64, control: WindowControl) {
        thufur_desktop::Tools::window_control(self, window, control);
    }

    fn focus(&self, focused: bool) {
        thufur_desktop::Tools::focus(self, focused);
    }

    fn seamless(&self, on: bool) {
        self.set_seamless(on);
    }

    fn launch(&self, id: u32) {
        thufur_desktop::Tools::launch(self, id);
    }

    fn tray_click(&self, id: u32, click: TrayClick, at: Position) {
        thufur_desktop::Tools::tray_click(self, id, click, at);
    }

    fn tray_dismiss(&self) {
        thufur_desktop::Tools::tray_dismiss(self);
    }

    fn serve_vmport(&self, socket: &Path) -> Result<(), String> {
        thufur_desktop::Tools::serve_vmport(self, socket).map_err(|e| e.to_string())
    }

    fn serve_files(&self, socket: &Path) -> Result<(), String> {
        thufur_desktop::Tools::serve_files(self, socket).map_err(|e| e.to_string())
    }

    fn guest_power(&self, restart: bool) -> bool {
        thufur_desktop::Tools::guest_power(self, restart)
    }

    fn guest_tools(&self) -> GuestTools {
        thufur_desktop::Tools::guest_tools(self)
    }

    fn guest_topology(&self, heads: &[(u32, u32)]) -> bool {
        thufur_desktop::Tools::guest_topology(self, heads)
    }

    fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: Duration,
    ) -> Result<thufur_guest::Ran, String> {
        thufur_desktop::Tools::run(self, program, arguments, directory, limit)
    }

    fn put_file(&self, path: &str, source: Box<dyn Read + Send>, size: u64) -> Result<u64, String> {
        thufur_desktop::Tools::put_file(self, path, source, size, FILE)
    }

    fn get_file(&self, path: &str, sink: thufur_guest::Sink) -> Result<u64, String> {
        thufur_desktop::Tools::get_file(self, path, sink, FILE)
    }

    fn media(&self, command: thufur_guest::protocol::message::MediaCommand) {
        self.media_command(command);
    }
}

struct Monitored {
    report: Report,
    network: Option<thufur_guest::protocol::message::Network>,
    firmware: Option<FirmwareSetting>,
}

impl Desktop for Monitored {
    fn connected(&mut self, agent: &Agent) {
        let features: Vec<u16> = agent.capabilities.iter().map(|c| c.feature.0).collect();
        (self.report)(json!({
            "event": "agent",
            "name": agent.name,
            "version": agent.version,
            "features": features,
        }));
    }

    fn disconnected(&mut self) {
        self.network = None;
        (self.report)(json!({"event": "agent_gone"}));
    }

    fn faulted(&mut self, fault: &Fault) {
        eprintln!("thufur: {}", closed(fault));
    }

    fn guest_applications(
        &mut self,
        applications: &[thufur_guest::protocol::message::Application],
    ) {
        (self.report)(json!({"event": "applications", "applications": applications}));
    }

    fn guest_application_icon(&mut self, id: u32, png: &[u8]) {
        (self.report)(json!({"event": "application_icon", "id": id, "bytes": png.len()}));
    }

    fn guest_window_icon(&mut self, id: u64, png: &[u8]) {
        (self.report)(json!({"event": "window_icon", "id": id, "bytes": png.len()}));
    }

    fn guest_tray(&mut self, icons: &[thufur_guest::protocol::message::TrayIcon]) {
        (self.report)(json!({"event": "tray", "icons": icons}));
    }

    fn guest_tray_image(&mut self, id: u32, png: &[u8]) {
        (self.report)(json!({"event": "tray_image", "id": id, "bytes": png.len()}));
    }

    fn guest_windows(&mut self, windows: Option<&[thufur_guest::protocol::message::Window]>) {
        (self.report)(json!({"event": "windows", "windows": windows}));
    }

    fn guest_pointer(&mut self, shape: PointerShape) {
        (self.report)(json!({"event": "pointer", "shape": shape}));
    }

    fn guest_pointer_held(&mut self, held: Option<Hold>) {
        (self.report)(json!({"event": "pointer_held", "held": held}));
    }

    fn guest_media(&mut self, player: Option<&thufur_guest::protocol::message::Player>) {
        (self.report)(json!({"event": "media", "player": player}));
    }

    fn guest_pointer_position(&mut self, position: Position) {
        (self.report)(json!({"event": "pointer_position", "position": position}));
    }

    fn guest_tools(&mut self, tools: &GuestTools) {
        (self.report)(vmware_tools(tools));
    }

    fn guest_network(&mut self, network: &thufur_guest::protocol::message::Network) {
        self.network = Some(network.clone());
        (self.report)(json!({
            "event": "network",
            "host_name": network.host_name,
            "addresses": network.addresses,
        }));
    }

    fn guest_firmware_restart(&mut self, setting: FirmwareSetting) {
        self.firmware = Some(setting);
        (self.report)(match setting {
            FirmwareSetting::SecureBoot(on) => {
                json!({"event": "firmware_restart", "secure_boot": on})
            }
            FirmwareSetting::ThufurDisplay { secure_boot } => json!({
                "event": "firmware_restart",
                "secure_boot": secure_boot,
                "identity": "thufur",
            }),
        });
    }

    fn guest_offer(&mut self, offer: &Offer) {
        let types: Vec<&str> = offer
            .representations
            .iter()
            .map(|representation| representation.media_type.as_str())
            .collect();
        (self.report)(json!({"event": "guest_offer", "types": types}));
    }

    // The session serves what the monitor writes; a headless run has no
    // clipboard of its own.
    fn open(&mut self, _offer: u32, _item: Item) -> Option<Box<dyn Read + Send>> {
        None
    }

    fn fetched(&mut self, _stream: StreamId, _outcome: Outcome) {}
}

/// The session a headless run serves.
#[derive(Clone)]
pub struct Tools {
    channel: Channel<Monitored>,
}

impl Tools {
    /// Serves a session for the monitor at a socket of its own, which the
    /// machine's carrier connects to, returning it and the socket's path.
    pub fn start(report: Report, policy: Policy) -> Result<(Self, PathBuf), String> {
        let path = socket("tools")?;
        let channel = Channel::listen(
            &path,
            Monitored {
                report,
                network: None,
                firmware: None,
            },
            policy,
        )
        .map_err(|e| format!("Thufur Tools socket {}: {e}", path.display()))?;
        // The monitor drives a headless machine, which always has focus.
        channel.with(|session| session.set_focus(true));
        Ok((Self { channel }, path))
    }

    /// Shares `items` as the guest's shared folder; with no window to
    /// watch them, the guest hears of the host's changes only as it lists.
    pub fn share(&self, items: Vec<thufur_guest::folders::Item>) {
        let server = (!items.is_empty()).then(|| thufur_guest::folders::Server::new(items));
        self.channel.with(|session| session.share(server));
    }
}

impl Session for Tools {
    fn agent(&self) -> Option<Agent> {
        self.channel.with(|session| session.agent().cloned())
    }

    fn network(&self) -> Option<thufur_guest::protocol::message::Network> {
        self.channel
            .with(|session| session.desktop().network.clone())
    }

    fn write_clipboard(&self, text: &str) -> Result<(), String> {
        let written = self.channel.with(|session| session.write_clipboard(text));
        written.map_err(Into::into)
    }

    fn read_clipboard(&self) -> Result<Clipboard, String> {
        self.channel.read_clipboard(READ)
    }

    fn query(&self, query: Query) -> Result<Answer, String> {
        self.channel.query(query, QUERY)
    }

    fn window_control(&self, window: u64, control: WindowControl) {
        self.channel
            .with(|session| session.window_control(window, control));
    }

    fn focus(&self, focused: bool) {
        self.channel.with(|session| session.set_focus(focused));
    }

    fn seamless(&self, on: bool) {
        self.channel.with(|session| session.seamless(on));
    }

    fn launch(&self, id: u32) {
        self.channel.with(|session| session.launch(id));
    }

    fn tray_click(&self, id: u32, click: TrayClick, at: Position) {
        self.channel
            .with(|session| session.tray_click(id, click, at));
    }

    fn tray_dismiss(&self) {
        self.channel.with(|session| session.tray_dismiss());
    }

    fn serve_vmport(&self, socket: &Path) -> Result<(), String> {
        self.channel.serve_vmport(socket).map_err(|e| e.to_string())
    }

    fn serve_files(&self, socket: &Path) -> Result<(), String> {
        self.channel.serve_files(socket).map_err(|e| e.to_string())
    }

    fn guest_power(&self, restart: bool) -> bool {
        self.channel.with(|session| session.guest_power(restart))
    }

    fn guest_tools(&self) -> GuestTools {
        self.channel.with(|session| session.guest_tools())
    }

    fn guest_topology(&self, heads: &[(u32, u32)]) -> bool {
        self.channel.with(|session| session.guest_topology(heads))
    }

    fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: Duration,
    ) -> Result<thufur_guest::Ran, String> {
        self.channel.run(program, arguments, directory, limit)
    }

    fn put_file(&self, path: &str, source: Box<dyn Read + Send>, size: u64) -> Result<u64, String> {
        self.channel.put_file(path, source, size, FILE)
    }

    fn get_file(&self, path: &str, sink: thufur_guest::Sink) -> Result<u64, String> {
        self.channel.get_file(path, sink, FILE)
    }

    fn media(&self, command: thufur_guest::protocol::message::MediaCommand) {
        self.channel.with(|session| session.media_command(command));
    }

    fn firmware_restart(&self) -> Option<FirmwareSetting> {
        self.channel.with(|session| session.desktop().firmware)
    }
}

pub fn socket(name: &str) -> Result<PathBuf, String> {
    let directory = thufur_platform::socket_directory().map_err(|e| e.to_string())?;
    Ok(directory.join(format!("thufur-{name}-{}.sock", std::process::id())))
}

pub fn vmware_tools(tools: &GuestTools) -> serde_json::Value {
    json!({
        "event": "vmware_tools",
        "tools": tools.tools,
        "system": tools.system,
        "host_name": tools.host_name,
        "address": tools.address,
        "resolution": tools.resolution,
    })
}

/// Serves a session on the host's pasteboard for the window, reporting to
/// the monitor, returning it and the socket's path.
pub fn pasteboard(
    report: Report,
    policy: Policy,
) -> Result<(Arc<thufur_desktop::Tools>, PathBuf), String> {
    let path = socket("tools")?;
    let said = Arc::new(move |event: Event| match event {
        Event::Connected(agent) => report(json!({
            "event": "agent",
            "name": agent.name,
            "version": agent.version,
            "features": agent.capabilities.iter().map(|c| c.feature.0).collect::<Vec<_>>(),
        })),
        Event::Disconnected => report(json!({"event": "agent_gone"})),
        Event::Faulted(fault) => eprintln!("thufur: {}", closed(&fault)),
        Event::GuestOffer(types) => report(json!({"event": "guest_offer", "types": types})),
        Event::PointerHeld(held) => report(json!({"event": "pointer_held", "held": held})),
        Event::PointerPosition(position) => {
            report(json!({"event": "pointer_position", "position": position}))
        }
        Event::GuestTools(tools) => report(vmware_tools(&tools)),
        Event::Network(network) => report(json!({
            "event": "network",
            "host_name": network.host_name,
            "addresses": network.addresses,
        })),
        // The window takes no drags, has no seamless mode and does not
        // restart the machine.
        Event::GuestDrag(_)
        | Event::FirmwareRestart(_)
        | Event::Windows(_)
        | Event::Pointer(_)
        | Event::Media(_)
        | Event::Artwork(_)
        | Event::Applications(_)
        | Event::ApplicationIcon(..)
        | Event::WindowIcon(..)
        | Event::Tray(_)
        | Event::TrayImage(..) => {}
    });
    let tools = thufur_desktop::Tools::start(&path, policy, Some(said))
        .map_err(|e| format!("Thufur Tools socket {}: {e}", path.display()))?;
    Ok((Arc::new(tools), path))
}

/// The line a guest connection's fault leaves in the run's output.
fn closed(fault: &Fault) -> String {
    format!("Thufur Tools closed a guest connection: {fault}.")
}
