//! Negotiation, policy and the offers of one machine's channel.
mod control;
mod offers;
mod programs;

use crate::{
    Desktop, folders,
    vmport::{Clip, Rpc},
};
use std::{
    fmt,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
};
use thufur_guest_protocol::{
    Error, INITIAL_CREDIT, MAJOR, MAX_STREAMS, Side, StreamId,
    frame::Decoder,
    message::{
        Answer, Capability, Exit, Feature, FileResult, Hello, MediaCommand, Message, Outcome,
        Position, Power, Purpose, Query, TrayClick, WindowControl,
    },
    offers::Offers,
    transfer::{Bytes, Transfers},
    tree,
};
use thufur_vmm_protocol::Relay;

/// The features this host speaks, at their highest versions.
const HOST: &[Capability] = &[
    Capability {
        feature: Feature::CLIPBOARD,
        version: 1,
    },
    Capability {
        feature: Feature::DRAG,
        version: 1,
    },
    Capability {
        feature: Feature::FOLDERS,
        version: 1,
    },
    Capability {
        feature: Feature::MEDIA,
        version: 1,
    },
    Capability {
        feature: Feature::WINDOW_LIST,
        version: 1,
    },
    Capability {
        feature: Feature::WINDOW_CONTROL,
        version: 1,
    },
    Capability {
        feature: Feature::APPLICATIONS,
        version: 1,
    },
    Capability {
        feature: Feature::QUERIES,
        version: 1,
    },
    Capability {
        feature: Feature::WINDOW_CAPTURE,
        version: 1,
    },
    Capability {
        feature: Feature::POINTER_HOLD,
        version: 1,
    },
    Capability {
        feature: Feature::EXEC,
        version: 1,
    },
    Capability {
        feature: Feature::RESOLUTION,
        version: 1,
    },
    Capability {
        feature: Feature::POWER,
        version: 1,
    },
    Capability {
        feature: Feature::FIRMWARE,
        version: 1,
    },
    Capability {
        feature: Feature::TRAY,
        version: 1,
    },
];
/// Outgoing stream bytes one call to [`Session::take_output`] produces.
const PUMP_BUDGET: usize = 1 << 20;
/// The control messages the host holds for an agent that keeps sending but
/// does not read their answers: as much as all its streams' credit. An agent
/// that reads leaves far less waiting, since streams' bytes join the output
/// only as a take sends them.
const MAX_UNSENT: usize = MAX_STREAMS * INITIAL_CREDIT as usize;
/// The most of the guest's clipboard an outside client reads at once.
const MAX_READ: usize = 16 << 20;
/// The offers of the guest's clipboard that VMware's copy and paste gave,
/// apart from the agent's.
const RPC_OFFERS: u32 = 1 << 31;

/// The user's settings for one machine. Content crosses only while the
/// machine's window has focus as well.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Policy {
    pub clipboard_to_guest: bool,
    pub clipboard_to_host: bool,
    /// Files dragged between the guest and the host, either way.
    pub drag: bool,
    /// The shared folder, when the machine shares any items.
    pub folders: bool,
    /// The guest's player in the host's Now Playing, driven by its controls.
    pub media: bool,
    /// The guest's windows as host windows, which the host may move.
    pub windows: bool,
    /// Programs the host runs in the guest as its signed-in user.
    pub commands: bool,
    /// The guest's heads following the window's size.
    pub resolution: bool,
    /// The front end changes a firmware setting the guest asks for once the
    /// guest has shut down, and starts the machine again.
    pub firmware: bool,
}

impl Policy {
    fn allows(self, feature: Feature) -> bool {
        match feature {
            Feature::CLIPBOARD => self.clipboard_to_guest || self.clipboard_to_host,
            Feature::DRAG => self.drag,
            Feature::FOLDERS => self.folders,
            Feature::MEDIA => self.media,
            Feature::WINDOW_LIST
            | Feature::WINDOW_CONTROL
            | Feature::APPLICATIONS
            | Feature::QUERIES
            | Feature::WINDOW_CAPTURE
            | Feature::TRAY => self.windows,
            // Only says the pointer is held, which carries nothing of the user's.
            Feature::POINTER_HOLD => true,
            Feature::EXEC => self.commands,
            Feature::RESOLUTION => self.resolution,
            // Only what the user asks of the machine itself.
            Feature::POWER => true,
            Feature::FIRMWARE => self.firmware,
            _ => false,
        }
    }
}

/// What an outside client reads from the guest's clipboard.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Clipboard {
    Text(String),
    Png(Vec<u8>),
}

/// A read of the guest's clipboard: what the session already holds, or a fetch
/// whose outcome arrives on `done`.
pub enum ClipboardRead {
    Held(Clipboard),
    Fetching(ClipboardFetch),
    /// Asked of VMware's copy and paste, which answers with what the guest
    /// holds of its own, if anything.
    Requested(Receiver<Option<Clipboard>>),
}

pub struct ClipboardFetch {
    pub stream: StreamId,
    pub done: Receiver<Outcome>,
    bytes: Bytes,
    image: bool,
}

impl ClipboardFetch {
    /// What the fetch gave, once it ended with `outcome`.
    pub fn finish(self, outcome: Outcome) -> Result<Clipboard, &'static str> {
        if self.bytes.overflowed() {
            return Err("The guest's clipboard is larger than 16 MiB.");
        }
        if outcome != Outcome::Complete {
            return Err("The guest could not read its clipboard.");
        }
        let bytes = self.bytes.take();
        match self.image {
            true => Ok(Clipboard::Png(bytes)),
            false => String::from_utf8(bytes)
                .map(Clipboard::Text)
                .map_err(|_| "The guest's clipboard text is not UTF-8."),
        }
    }
}

/// The connected agent as its Hello describes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Agent {
    pub major: u16,
    /// A display string, never a reason to branch.
    pub name: String,
    /// The agent's version, which says when to offer an update.
    pub version: String,
    /// The features both sides speak, each at the lower version.
    pub capabilities: Vec<Capability>,
}

/// Why the channel must reset: the front end has the VMM replug the
/// carrier, then restarts the session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fault {
    Protocol(Error),
    Violation(&'static str),
    /// A second Hello, which is another agent's: a guest starts one as its
    /// last exits, at a sign-out or a shutdown, and it has no other way to
    /// start an epoch.
    Successor,
    /// The agent's own report of a protocol error.
    Agent(String),
    /// The host's own code panicked while serving the connection, with the
    /// panic's message.
    Panic(String),
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        Self::Protocol(error)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(error) => error.fmt(f),
            Self::Violation(what) => f.write_str(what),
            Self::Successor => f.write_str("a second Hello"),
            Self::Agent(reason) => write!(f, "the agent reported: {reason}"),
            Self::Panic(message) => write!(f, "a panic: {message}"),
        }
    }
}

impl std::error::Error for Fault {}

pub struct Session<D> {
    desktop: D,
    policy: Policy,
    focused: bool,
    agent: Option<Agent>,
    fault: Option<Fault>,
    decoder: Decoder,
    output: Vec<u8>,
    transfers: Transfers,
    /// The host's next stream, and the highest the agent has opened.
    next_stream: u32,
    agent_stream: u32,
    /// The host's current clipboard and drag offers, each with any text an
    /// outside client put on the guest's clipboard, which the session serves
    /// itself so that it never touches the host's own clipboard.
    host_offers: Offers<Option<Vec<u8>>>,
    /// The guest's current offers the host may fetch from, by purpose.
    guest_offers: Vec<(Purpose, u32)>,
    /// The guest's clipboard offer with its media types, whether or not it
    /// crossed to the host's clipboard, for an outside client to read.
    guest_clipboard: Option<(u32, Vec<String>)>,
    /// The fetches an outside client waits on.
    reads: Vec<(StreamId, Sender<Outcome>)>,
    /// The queries waiting for the agent's answer.
    next_query: u32,
    queries: Vec<(u32, Sender<Answer>)>,
    folders: Option<Arc<folders::Server>>,
    /// Whether the host shows the guest's windows, so the agent lists them.
    seamless: bool,
    /// The shared folder's writes under way, by stream.
    writes: Vec<(StreamId, u32, Option<folders::Pending>)>,
    /// The backdoor port's guest RPC, and the guest's clipboard it gave.
    rpc: Rpc,
    rpc_offer: Option<(u32, Clip)>,
    /// Outside clients waiting for the guest's clipboard from it.
    rpc_reads: Vec<Sender<Option<Clipboard>>>,
    /// The programs running in the guest for outside clients.
    next_run: u32,
    runs: Vec<Running>,
    /// The files the host writes and reads for outside clients.
    puts: Vec<(u32, Sender<Result<u64, String>>)>,
    gets: Vec<Getting>,
}

/// What a program the host ran in the guest wrote, and how it ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ran {
    pub exit: Exit,
    pub output: Vec<u8>,
    pub errors: Vec<u8>,
    /// Whether the wait ran out and the host ended the program.
    pub timed_out: bool,
}

/// A guest file being read for an outside client: the agent's answer and
/// the stream's end, both of which it waits for.
struct Getting {
    id: u32,
    stream: StreamId,
    result: Option<FileResult>,
    outcome: Option<Outcome>,
    done: Sender<Result<u64, String>>,
}

/// A program running for an outside client: its streams and what they
/// brought, its exit once the agent reports it, and who waits.
struct Running {
    id: u32,
    streams: [(StreamId, Bytes, Option<Outcome>); 2],
    exit: Option<Exit>,
    done: Sender<Ran>,
}

fn send(message: Message, out: &mut Vec<u8>) {
    message
        .encode(out)
        .expect("the host's messages satisfy their bounds");
}

impl<D: Desktop> Session<D> {
    pub fn new(desktop: D, policy: Policy) -> Self {
        let mut session = Self {
            desktop,
            policy,
            focused: false,
            agent: None,
            fault: None,
            decoder: Decoder::default(),
            output: Vec::new(),
            transfers: Transfers::default(),
            next_stream: 0,
            agent_stream: 0,
            host_offers: Offers::default(),
            guest_offers: Vec::new(),
            guest_clipboard: None,
            reads: Vec::new(),
            next_query: 1,
            queries: Vec::new(),
            folders: None,
            seamless: false,
            writes: Vec::new(),
            rpc: Rpc::default(),
            rpc_offer: None,
            rpc_reads: Vec::new(),
            next_run: 1,
            runs: Vec::new(),
            puts: Vec::new(),
            gets: Vec::new(),
        };
        session.restart();
        session
    }

    pub fn desktop(&self) -> &D {
        &self.desktop
    }

    pub fn desktop_mut(&mut self) -> &mut D {
        &mut self.desktop
    }

    pub fn agent(&self) -> Option<&Agent> {
        self.agent.as_ref()
    }

    /// Starts a new epoch after the carrier attached or replugged: what was
    /// in flight is dropped and reported, and the host says Hello.
    pub fn restart(&mut self) {
        for stream in self.transfers.clear() {
            self.ended(stream, Outcome::Failed);
        }
        if self.agent.take().is_some() {
            self.desktop.disconnected();
        }
        self.fault = None;
        self.decoder.clear();
        self.output.clear();
        self.next_stream = Side::Host.first_stream().0;
        self.agent_stream = 0;
        self.host_offers.clear();
        self.guest_offers.clear();
        self.guest_clipboard = None;
        self.queries.clear();
        // Their waiters see the channel close.
        self.runs.clear();
        self.puts.clear();
        self.gets.clear();
        // Each pending write removes its file as it goes.
        self.writes.clear();
        let hello = Hello {
            major: MAJOR,
            name: "Thufur".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            capabilities: HOST.to_vec(),
        };
        send(Message::Hello(hello), &mut self.output);
    }

    /// Why the current connection must end, once it must.
    pub fn fault(&self) -> Option<&Fault> {
        self.fault.as_ref()
    }

    /// Ends the current connection on `fault` unless it already faulted.
    pub fn fail(&mut self, fault: Fault) {
        self.fault.get_or_insert(fault);
    }

    /// Takes bytes from the carrier. After a fault the session takes nothing
    /// until it restarts.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), Fault> {
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        self.decoder.push(bytes);
        loop {
            let result = match self.decoder.next_frame() {
                Ok(Some(frame)) => self.frame(frame),
                Ok(None) if self.output.len() > MAX_UNSENT => {
                    Err(Fault::Violation("an agent that does not read"))
                }
                Ok(None) => return Ok(()),
                Err(error) => Err(error.into()),
            };
            if let Err(fault) = result {
                self.fault = Some(fault.clone());
                return Err(fault);
            }
        }
    }

    /// The bytes for the carrier: control messages first, then streams'
    /// bytes within their credit.
    pub fn take_output(&mut self) -> Vec<u8> {
        if self.fault.is_some() {
            return Vec::new();
        }
        self.transfers.pump(&mut self.output, PUMP_BUDGET);
        std::mem::take(&mut self.output)
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
        if self.agent.is_some() {
            self.send_allowed();
            self.send_share();
            self.send_seamless();
        }
    }

    pub fn seamless(&mut self, on: bool) {
        self.seamless = on;
        self.send_seamless();
    }

    fn send_seamless(&mut self) {
        if self.allows(Feature::WINDOW_LIST) {
            send(Message::Seamless(self.seamless), &mut self.output);
        }
    }

    pub fn launch(&mut self, id: u32) {
        if self.allows(Feature::APPLICATIONS) {
            send(Message::Launch(id), &mut self.output);
        }
    }

    /// Clicks a listed notification-area icon, whose program shows what it
    /// opens at `at`.
    pub fn tray_click(&mut self, id: u32, click: TrayClick, at: Position) {
        if self.seamless && self.allows(Feature::TRAY) {
            send(Message::TrayClick { id, click, at }, &mut self.output);
        }
    }

    /// Closes the menu the last secondary click on an icon opened, if it is
    /// still open.
    pub fn tray_dismiss(&mut self) {
        if self.seamless && self.allows(Feature::TRAY) {
            send(Message::TrayDismiss, &mut self.output);
        }
    }

    pub fn window_control(&mut self, id: u64, control: WindowControl) {
        if self.allows(Feature::WINDOW_CONTROL) {
            send(Message::WindowControl { id, control }, &mut self.output);
        }
    }

    /// Asks the agent `query` once; its answer arrives on the receiver, which
    /// disconnects if the channel resets first.
    pub fn query(&mut self, query: Query) -> Result<Receiver<Answer>, &'static str> {
        let feature = match query {
            Query::Windows | Query::Applications => Feature::QUERIES,
            Query::Capture(_) | Query::EndCapture => Feature::WINDOW_CAPTURE,
        };
        if !self.allows(feature) {
            return Err("The guest's agent does not offer this, or the machine does not allow it.");
        }
        let id = self.next_query;
        self.next_query = id.wrapping_add(1);
        let (sender, answer) = mpsc::channel();
        self.queries.push((id, sender));
        send(Message::Query { id, query }, &mut self.output);
        Ok(answer)
    }

    pub fn share(&mut self, server: Option<folders::Server>) {
        self.folders = server.map(Arc::new);
        self.send_share();
    }

    /// The shared folder's server while the user shares it, for the
    /// virtio-fs device, which needs no agent.
    pub(crate) fn file_server(&self) -> Option<Arc<folders::Server>> {
        self.folders.clone().filter(|_| self.policy.folders)
    }

    fn send_share(&mut self) {
        if self.allows(Feature::FOLDERS) {
            let items = self.folders.as_deref().map(folders::Server::shared);
            send(Message::Share(items.unwrap_or_default()), &mut self.output);
        }
    }

    /// Tells the guest that these directories of the shared folder changed
    /// on the host, `""` for its top; too many become the whole folder.
    pub fn changed(&mut self, mut paths: Vec<String>) {
        if !self.allows(Feature::FOLDERS) {
            return;
        }
        // The guest names nothing the protocol cannot carry, so it has
        // listed nothing there.
        paths.retain(|path| path.is_empty() || tree::relative(path));
        if paths.is_empty() {
            return;
        }
        if paths.len() > thufur_guest_protocol::message::MAX_CHANGED {
            paths = vec![String::new()];
        }
        send(Message::Changed(paths), &mut self.output);
    }

    pub fn media_command(&mut self, command: MediaCommand) {
        if self.allows(Feature::MEDIA) {
            send(Message::MediaCommand(command), &mut self.output);
        }
    }

    /// The machine's window gained or lost focus. Losing it asks VMware's
    /// copy and paste for the guest's clipboard, which the guest offers only
    /// when asked.
    pub fn set_focus(&mut self, focused: bool) {
        if self.focused && !focused && self.copy_paste() && self.policy.clipboard_to_host {
            self.rpc.request_clipboard();
        }
        self.focused = focused;
    }

    /// Starts over with a new connection to the backdoor port.
    pub fn vmport_restart(&mut self) {
        self.rpc.restart();
        self.rpc_offer = None;
        self.rpc_events();
    }

    pub fn vmport(&mut self, message: Relay) {
        self.rpc.receive(message);
        self.rpc_events();
    }

    pub fn take_vmport(&mut self) -> Vec<Relay> {
        self.rpc.take_output()
    }

    pub fn guest_tools(&self) -> crate::GuestTools {
        self.rpc.tools().clone()
    }

    /// Has the guest's tools shut it down, or restart it, as its user
    /// would: Thufur Tools, else VMware Tools; false when neither listens.
    pub fn guest_power(&mut self, restart: bool) -> bool {
        if self.allows(Feature::POWER) {
            let power = if restart { Power::Restart } else { Power::Off };
            send(Message::Power(power), &mut self.output);
            return true;
        }
        self.rpc.power(restart)
    }

    /// Has VMware Tools in the guest set its displays to `heads`, widths and
    /// heights left to right; false when no resolution server listens.
    pub fn guest_topology(&mut self, heads: &[(u32, u32)]) -> bool {
        self.rpc.topology(heads)
    }
}
