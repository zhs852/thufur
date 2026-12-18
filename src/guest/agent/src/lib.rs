//! The guest's side of Thufur Tools, written once for every guest: an
//! [`Agent`] speaks the protocol with the host session over the carrier's
//! byte stream and turns it into calls on the guest's [`Desktop`]. Each OS
//! adds a backend module with its carrier and desktop; the core does no I/O
//! of its own.
//!
//! An epoch starts when the carrier arrives: the agent says Hello, the host
//! answers with its own and the features it allows. A protocol error ends
//! the epoch: the agent says why in a last message and waits for the
//! carrier to leave and return.
#![deny(unsafe_code)]
pub use thufur_guest_protocol as protocol;

pub mod convert;
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub mod linux;
pub mod runtime;
pub mod text;
#[cfg(windows)]
#[allow(unsafe_code)]
pub mod windows;

use protocol::{
    Error, MAJOR, MAX_STREAMS, Side, StreamId,
    frame::{Decoder, Frame},
    message::{
        self, Capability, Feature, Fetch, FolderAnswer, FolderChange, FolderRead, FolderWrite,
        Hello, Item, Message, Offer, Outcome, Position, Purpose, Representation, Shared,
    },
    offers::{Offers, Source},
    transfer::{Sink, Transfers},
    tree::Entry,
};
use std::{
    fmt,
    io::{Cursor, Read},
};

/// A drag of one side's drag offer over the other's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drag {
    Enter(message::Drag),
    Move(Position),
    Drop,
    Leave,
}

/// The addresses others can reach the guest at, for [`Agent::network`]:
/// IPv4 first, each once, without loopback, link-local or unspecified ones.
pub fn reachable(found: impl IntoIterator<Item = std::net::IpAddr>) -> Vec<String> {
    use std::net::IpAddr;
    let mut addresses: Vec<IpAddr> = Vec::new();
    for ip in found {
        let reachable = match ip {
            IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified(),
            IpAddr::V6(ip) => {
                !ip.is_loopback() && !ip.is_unicast_link_local() && !ip.is_unspecified()
            }
        };
        if reachable && !addresses.contains(&ip) {
            addresses.push(ip);
        }
    }
    addresses.sort_by_key(IpAddr::is_ipv6);
    addresses.iter().map(IpAddr::to_string).collect()
}

/// Outgoing stream bytes one call to [`Agent::take_output`] produces.
const PUMP_BUDGET: usize = 1 << 20;

/// The guest desktop as the agent sees it. Each backend implements it.
pub trait Desktop {
    /// The host allowed features; the clipboard may cross from now on when
    /// `allowed` names it.
    fn allowed(&mut self, allowed: &[Capability]);
    /// The channel ended; what the host offered is gone.
    fn disconnected(&mut self);
    /// The host offers content: its clipboard, which the guest takes only
    /// when something pastes it, or what it drags.
    fn host_offer(&mut self, offer: &Offer);
    /// The bytes of a representation or file of the guest's offer `offer`,
    /// which the host is fetching, or `None` when they are no longer there.
    /// The agent serves the offer's tree listing itself.
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>>;
    /// The host's drag of its drag offer moves over the guest.
    fn host_drag(&mut self, _event: Drag) {}
    /// The host's pointer left the guest at `position` with a button held:
    /// a guest drag under way becomes a drag offer and [`Agent::drag`]'s
    /// Enter.
    fn drag_query(&mut self, _position: Position) {}
    /// The host shares these items from now on, at the top of the shared
    /// folder.
    fn shared(&mut self, _items: &[Shared]) {}
    /// These directories of the shared folder changed on the host.
    fn changed(&mut self, _paths: &[String]) {}
    /// The host answered a write or change of the shared folder.
    fn folder_answer(&mut self, _id: u32, _answer: FolderAnswer) {}
    fn media_command(&mut self, _command: message::MediaCommand) {}
    /// The host shows the guest's windows from now on, so the agent lists
    /// them through [`Agent::windows`], or it stops. A new epoch starts
    /// with it stopped.
    fn seamless(&mut self, _on: bool) {}
    fn window_control(&mut self, _id: u64, _control: message::WindowControl) {}
    fn launch(&mut self, _id: u32) {}
    /// The host's click on a listed notification-area icon.
    fn tray_click(&mut self, _id: u32, _click: message::TrayClick, _at: Position) {}
    /// The host closes what the last secondary click on an icon opened.
    fn tray_dismiss(&mut self) {}
    /// The host asks to shut the guest down or restart it.
    fn power(&mut self, _power: message::Power) {}
    /// The host asks a question, which [`Agent::answer`] answers by `id`.
    fn query(&mut self, _id: u32, _query: message::Query) {}
    /// The host asks to run a program, which [`Agent::ran`] reports by
    /// `id`; [`runtime::run`] runs it for any backend.
    fn run(&mut self, _id: u32, _run: message::Run) {}
    /// The host asks to end the program of that id.
    fn kill(&mut self, _id: u32) {}
    /// Where the bytes of a file the host writes at `path` go until
    /// [`Desktop::wrote_file`]; [`runtime::files`] serves any backend.
    fn write_file(&mut self, _path: &str) -> Result<Sink, String> {
        Err("this guest takes no files".into())
    }
    /// The file the host wrote at `path` arrived whole, or did not; a whole
    /// one takes its place and reports its size.
    fn wrote_file(&mut self, _path: &str, _complete: bool) -> Result<u64, String> {
        Err("this guest takes no files".into())
    }
    /// A file the host reads, and its size.
    fn read_file(&mut self, _path: &str) -> Result<(Box<dyn Read + Send>, u64), String> {
        Err("this guest gives no files".into())
    }
    /// A fetch the agent started on `stream` ended.
    fn fetched(&mut self, stream: StreamId, outcome: Outcome);
}

/// Why the epoch ended: the agent reported it to the host, which replugs
/// the carrier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fault {
    Protocol(Error),
    Violation(&'static str),
    /// The host's own report of a protocol error.
    Host(String),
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
            Self::Host(reason) => write!(f, "the host reported: {reason}"),
        }
    }
}

impl std::error::Error for Fault {}

/// The host as its Hello describes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Host {
    pub major: u16,
    pub name: String,
    pub version: String,
}

struct Running {
    local: u32,
    request: u32,
    output: StreamId,
    errors: StreamId,
}

pub struct Agent<D> {
    desktop: D,
    hello: Hello,
    host: Option<Host>,
    allowed: Vec<Capability>,
    fault: Option<Fault>,
    /// Where a guest program holds the pointer, which each host that
    /// connects is told.
    pointer_held: Option<message::Hold>,
    /// The guest's names on its network, which each host that connects is
    /// told after the Hello.
    network: Option<message::Network>,
    runs: Vec<Running>,
    /// The files the host is writing: their streams, requests and paths.
    puts: Vec<(StreamId, u32, String)>,
    decoder: Decoder,
    output: Vec<u8>,
    transfers: Transfers,
    /// The agent's next stream, and the highest the host has opened.
    next_stream: u32,
    host_stream: u32,
    guest_offers: Offers,
    /// The host's current offers the guest may fetch from, by purpose.
    host_offers: Vec<(Purpose, u32)>,
    next_request: u32,
}

fn send(message: Message, out: &mut Vec<u8>) {
    message
        .encode(out)
        .expect("the agent's messages satisfy their bounds");
}

impl<D: Desktop> Agent<D> {
    /// An agent for `desktop`, describing its guest as `name` and `version`
    /// and offering `capabilities`; the epoch starts with [`Agent::restart`].
    pub fn new(desktop: D, name: &str, version: &str, capabilities: Vec<Capability>) -> Self {
        let hello = Hello {
            major: MAJOR,
            name: name.chars().take(64).collect(),
            version: version.chars().take(64).collect(),
            capabilities,
        };
        Self {
            desktop,
            hello,
            host: None,
            allowed: Vec::new(),
            fault: None,
            pointer_held: None,
            network: None,
            runs: Vec::new(),
            puts: Vec::new(),
            decoder: Decoder::default(),
            output: Vec::new(),
            transfers: Transfers::default(),
            next_stream: Side::Agent.first_stream().0,
            host_stream: 0,
            guest_offers: Offers::default(),
            host_offers: Vec::new(),
            next_request: 1,
        }
    }

    pub fn desktop(&self) -> &D {
        &self.desktop
    }

    pub fn desktop_mut(&mut self) -> &mut D {
        &mut self.desktop
    }

    pub fn host(&self) -> Option<&Host> {
        self.host.as_ref()
    }

    pub fn allows(&self, feature: Feature) -> bool {
        self.allowed
            .iter()
            .any(|capability| capability.feature == feature)
    }

    /// Starts an epoch as the carrier arrives: what was in flight is dropped
    /// and reported, and the agent says Hello.
    pub fn restart(&mut self) {
        for stream in self.transfers.clear() {
            self.desktop.fetched(stream, Outcome::Failed);
        }
        if self.host.take().is_some() {
            self.desktop.disconnected();
        }
        self.allowed.clear();
        self.fault = None;
        self.decoder.clear();
        self.output.clear();
        self.next_stream = Side::Agent.first_stream().0;
        self.host_stream = 0;
        self.guest_offers.clear();
        self.host_offers.clear();
        self.runs.clear();
        for (_, _, path) in std::mem::take(&mut self.puts) {
            let _ = self.desktop.wrote_file(&path, false);
        }
        send(Message::Hello(self.hello.clone()), &mut self.output);
        if let Some(network) = &self.network {
            send(Message::Network(network.clone()), &mut self.output);
        }
    }

    /// Reports how the program the host asked for by `id` ended, sending
    /// what it wrote first; a program of an epoch since gone is dropped.
    pub fn ran(&mut self, id: u32, exit: message::Exit, output: Vec<u8>, errors: Vec<u8>) {
        let Some(place) = self.runs.iter().position(|run| run.local == id) else {
            return;
        };
        let run = self.runs.swap_remove(place);
        if self.fault.is_some() {
            return;
        }
        self.transfers
            .send(run.output, Box::new(Cursor::new(output)));
        self.transfers
            .send(run.errors, Box::new(Cursor::new(errors)));
        let exit = match exit {
            message::Exit::Failed(reason) => {
                message::Exit::Failed(reason.chars().take(256).collect())
            }
            exit => exit,
        };
        send(
            Message::Exited {
                id: run.request,
                exit,
            },
            &mut self.output,
        );
    }

    /// Reports the guest's names on its network as they change, cut to the
    /// protocol's bounds.
    pub fn network(&mut self, mut network: message::Network) {
        network.host_name = network.host_name.chars().take(64).collect();
        network
            .addresses
            .retain(|address| address.len() <= message::MAX_TEXT);
        network.addresses.truncate(message::MAX_ADDRESSES);
        if self.network.as_ref() == Some(&network) {
            return;
        }
        self.network = Some(network.clone());
        if self.fault.is_none() {
            send(Message::Network(network), &mut self.output);
        }
    }

    /// Takes bytes from the carrier. A fault is reported to the host in a
    /// last message, and the agent takes nothing more until it restarts.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), Fault> {
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        self.decoder.push(bytes);
        loop {
            let result = match self.decoder.next_frame() {
                Ok(Some(frame)) => self.frame(frame),
                Ok(None) => return Ok(()),
                Err(error) => Err(error.into()),
            };
            if let Err(fault) = result {
                self.output.clear();
                if !matches!(fault, Fault::Host(_)) {
                    let reason = fault.to_string();
                    send(Message::ProtocolError(reason), &mut self.output);
                }
                self.fault = Some(fault.clone());
                return Err(fault);
            }
        }
    }

    /// The bytes for the carrier: control messages first, then streams'
    /// bytes within their credit. After a fault, only the report.
    pub fn take_output(&mut self) -> Vec<u8> {
        if self.fault.is_none() {
            self.transfers.pump(&mut self.output, PUMP_BUDGET);
        }
        std::mem::take(&mut self.output)
    }

    /// Offers the guest's clipboard to the host, if the host allows the
    /// clipboard. A new offer replaces the previous one.
    pub fn announce(&mut self, representations: Vec<Representation>) -> Result<Option<u32>, Error> {
        self.offer(Purpose::Clipboard, representations, None)
    }

    fn feature(purpose: Purpose) -> Feature {
        match purpose {
            Purpose::Clipboard => Feature::CLIPBOARD,
            Purpose::Drag => Feature::DRAG,
            Purpose::Artwork => Feature::MEDIA,
        }
    }

    /// Offers content for `purpose`, with a file tree, if the host allows
    /// that feature. It replaces the guest's previous offer of that purpose.
    pub fn offer(
        &mut self,
        purpose: Purpose,
        representations: Vec<Representation>,
        files: Option<Vec<Entry>>,
    ) -> Result<Option<u32>, Error> {
        if self.fault.is_some() || !self.allows(Self::feature(purpose)) {
            return Ok(None);
        }
        self.guest_offers
            .offer(purpose, representations, files, (), &mut self.output)
            .map(Some)
    }

    /// Moves the guest's drag of its drag offer over the host.
    pub fn drag(&mut self, event: Drag) {
        if self.fault.is_some() || !self.allows(Feature::DRAG) {
            return;
        }
        let current = |offer| self.guest_offers.is_current(Purpose::Drag, offer);
        let message = match event {
            Drag::Enter(drag) if current(drag.offer) => Message::DragEnter(drag),
            Drag::Enter(_) => return,
            Drag::Move(position) => Message::DragMove(position),
            Drag::Drop => Message::DragDrop,
            Drag::Leave => Message::DragLeave,
        };
        send(message, &mut self.output);
    }

    /// Fetches `item` of the host's current offer `offer` into `sink`;
    /// [`Desktop::fetched`] reports the stream's end.
    pub fn fetch(&mut self, offer: u32, item: Item, sink: Sink) -> Option<StreamId> {
        let current = self.fault.is_none()
            && self
                .host_offers
                .iter()
                .any(|(purpose, id)| *id == offer && self.allows(Self::feature(*purpose)));
        if !current || self.transfers.incoming() >= MAX_STREAMS {
            return None;
        }
        let stream = self.open_stream();
        self.transfers.receive_into(stream, sink);
        send(
            Message::Fetch(Fetch {
                stream,
                offer,
                item,
            }),
            &mut self.output,
        );
        Some(stream)
    }

    fn open_stream(&mut self) -> StreamId {
        let stream = StreamId(self.next_stream);
        self.next_stream = self.next_stream.wrapping_add(2);
        stream
    }

    fn request(&mut self) -> u32 {
        let id = self.next_request;
        self.next_request = self.next_request.wrapping_add(1);
        id
    }

    fn folders(&self) -> bool {
        self.fault.is_none() && self.allows(Feature::FOLDERS)
    }

    /// Reads a directory's listing, or a range of a file's bytes, of the
    /// shared folder into `sink`; [`Desktop::fetched`] reports the end.
    pub fn folder_read(
        &mut self,
        path: &str,
        range: Option<(u64, u64)>,
        sink: Sink,
    ) -> Option<StreamId> {
        if !self.folders() || self.transfers.incoming() >= MAX_STREAMS {
            return None;
        }
        let stream = StreamId(self.next_stream);
        let read = FolderRead {
            stream,
            path: path.into(),
            range,
        };
        Message::FolderRead(read).encode(&mut self.output).ok()?;
        self.open_stream();
        self.transfers.receive_into(stream, sink);
        Some(stream)
    }

    /// Writes `source`, `size` bytes, to the shared folder at `path`, as a
    /// change of the host's version of time `base`;
    /// [`Desktop::folder_answer`] reports the outcome by the id returned.
    pub fn folder_write(
        &mut self,
        path: &str,
        size: u64,
        modified: Option<u64>,
        base: Option<u64>,
        source: Box<dyn Read + Send>,
    ) -> Option<u32> {
        if !self.folders() || self.transfers.outgoing() >= MAX_STREAMS {
            return None;
        }
        let (stream, id) = (StreamId(self.next_stream), self.next_request);
        let write = FolderWrite {
            id,
            stream,
            path: path.into(),
            size,
            modified,
            base,
        };
        Message::FolderWrite(write).encode(&mut self.output).ok()?;
        self.open_stream();
        self.request();
        self.transfers.send(stream, source);
        Some(id)
    }

    /// Asks the host to change the shared folder; [`Desktop::folder_answer`]
    /// reports the outcome by the id returned.
    pub fn folder_change(&mut self, change: FolderChange) -> Option<u32> {
        if !self.folders() {
            return None;
        }
        let id = self.next_request;
        Message::FolderChange { id, change }
            .encode(&mut self.output)
            .ok()?;
        self.request();
        Some(id)
    }

    pub fn media(&mut self, player: Option<message::Player>) {
        if self.fault.is_none() && self.allows(Feature::MEDIA) {
            let _ = Message::Media(player).encode(&mut self.output);
        }
    }

    /// Reports the guest's windows, front-most first, or none while they
    /// cannot be listed, if the host allows listing them.
    pub fn windows(&mut self, windows: Option<Vec<message::Window>>) {
        if self.fault.is_none() && self.allows(Feature::WINDOW_LIST) {
            let _ = Message::Windows(windows).encode(&mut self.output);
        }
    }

    pub fn applications(&mut self, applications: Vec<message::Application>) {
        if self.fault.is_none() && self.allows(Feature::APPLICATIONS) {
            let _ = Message::Applications(applications).encode(&mut self.output);
        }
    }

    pub fn application_icon(&mut self, id: u32, png: Vec<u8>) {
        if self.fault.is_none() && self.allows(Feature::APPLICATIONS) {
            let _ = Message::ApplicationIcon { id, png }.encode(&mut self.output);
        }
    }

    pub fn window_icon(&mut self, id: u64, png: Vec<u8>) {
        if self.fault.is_none() && self.allows(Feature::APPLICATIONS) {
            let _ = Message::WindowIcon { id, png }.encode(&mut self.output);
        }
    }

    pub fn tray_icons(&mut self, icons: Vec<message::TrayIcon>) {
        if self.fault.is_none() && self.allows(Feature::TRAY) {
            let _ = Message::TrayIcons(icons).encode(&mut self.output);
        }
    }

    pub fn tray_image(&mut self, id: u32, png: Vec<u8>) {
        if self.fault.is_none() && self.allows(Feature::TRAY) {
            let _ = Message::TrayImage { id, png }.encode(&mut self.output);
        }
    }

    /// Reports the guest pointer's shape, if the host allows listing windows.
    pub fn pointer(&mut self, shape: message::PointerShape) {
        if self.fault.is_none() && self.allows(Feature::WINDOW_LIST) {
            let _ = Message::Pointer(shape).encode(&mut self.output);
        }
    }

    /// Reports where a guest program holds the pointer when it changes, if
    /// the host allows it; a host that connects later hears of a hold then.
    pub fn pointer_held(&mut self, held: Option<message::Hold>) {
        if std::mem::replace(&mut self.pointer_held, held) != held {
            self.send_pointer_held();
        }
    }

    /// Reports where the pointer is while a program holds it, if the host
    /// allows it.
    pub fn pointer_position(&mut self, position: message::Position) {
        if self.fault.is_none() && self.allows(Feature::POINTER_HOLD) {
            let _ = Message::PointerPosition(position).encode(&mut self.output);
        }
    }

    fn send_pointer_held(&mut self) {
        if self.fault.is_none() && self.allows(Feature::POINTER_HOLD) {
            let _ = Message::PointerHeld(self.pointer_held).encode(&mut self.output);
        }
    }

    /// Asks the host to shut the guest down, change `setting` while it is
    /// off and start it again; false when the host does not allow it.
    pub fn firmware_restart(&mut self, setting: message::FirmwareSetting) -> bool {
        let allowed = self.fault.is_none() && self.allows(Feature::FIRMWARE);
        if allowed {
            send(Message::FirmwareRestart(setting), &mut self.output);
        }
        allowed
    }

    pub fn answer(&mut self, id: u32, answer: message::Answer) {
        if self.fault.is_none() {
            let _ = Message::Answer { id, answer }.encode(&mut self.output);
        }
    }

    /// Gives up a fetch; its stream still reports `Cancelled` when it closes.
    pub fn cancel(&mut self, stream: StreamId) {
        self.transfers
            .abandon(stream, Outcome::Cancelled, &mut self.output);
    }

    fn frame(&mut self, frame: Frame) -> Result<(), Fault> {
        let Some(message) = self
            .transfers
            .frame(frame, &mut self.output, Fault::Violation)?
        else {
            return Ok(());
        };
        let connected = self.host.is_some();
        match message {
            Message::Hello(hello) if !connected => {
                self.host = Some(Host {
                    major: hello.major,
                    name: hello.name,
                    version: hello.version,
                });
                Ok(())
            }
            Message::Hello(_) => Err(Fault::Violation("a second Hello")),
            _ if !connected => Err(Fault::Violation("a message before Hello")),
            Message::Allowed(allowed) => {
                // A host of another major allows nothing here.
                let ours = &self.hello.capabilities;
                let major = self.host.as_ref().is_some_and(|host| host.major == MAJOR);
                self.allowed = allowed
                    .into_iter()
                    .filter(|capability| {
                        major
                            && ours.iter().any(|ours| {
                                ours.feature == capability.feature
                                    && capability.version <= ours.version
                            })
                    })
                    .collect();
                let allowed = self.allowed.clone();
                let keeps = |purpose: Purpose| {
                    allowed
                        .iter()
                        .any(|capability| capability.feature == Self::feature(purpose))
                };
                self.guest_offers.retain(keeps);
                self.host_offers.retain(|(purpose, _)| keeps(*purpose));
                self.desktop.allowed(&self.allowed);
                // A host that no longer allows the shared folder shares
                // nothing, so items left from an earlier share go.
                if ours.iter().any(|ours| ours.feature == Feature::FOLDERS)
                    && !self.allows(Feature::FOLDERS)
                {
                    self.desktop.shared(&[]);
                }
                // A host starts out with the pointer free.
                if self.pointer_held.is_some() {
                    self.send_pointer_held();
                }
                Ok(())
            }
            Message::Unsupported(_) => Ok(()),
            Message::ProtocolError(reason) => Err(Fault::Host(reason)),
            Message::Credit { stream, bytes } => {
                self.opened_by_host(stream)?;
                self.transfers
                    .credit(stream, bytes)
                    .map_err(Fault::Violation)
            }
            Message::Cancel(stream) => {
                self.opened_by_host(stream)?;
                self.transfers.cancel(stream, &mut self.output);
                Ok(())
            }
            Message::Close { stream, outcome } => {
                let outcome = self
                    .transfers
                    .close(stream, outcome)
                    .map_err(Fault::Violation)?;
                match self.puts.iter().position(|put| put.0 == stream) {
                    Some(place) => {
                        let (_, id, path) = self.puts.swap_remove(place);
                        let complete = outcome == Outcome::Complete;
                        let result = match self.desktop.wrote_file(&path, complete) {
                            Ok(size) if complete => message::FileResult::Done(size),
                            Ok(_) => message::FileResult::Failed("the host's bytes stopped".into()),
                            Err(reason) => message::FileResult::Failed(reason),
                        };
                        self.filed(id, result);
                    }
                    None => self.desktop.fetched(stream, outcome),
                }
                Ok(())
            }
            Message::Offer(offer) => {
                let allowed = self.allows(Self::feature(offer.purpose));
                self.host_offers
                    .retain(|(purpose, _)| *purpose != offer.purpose);
                if allowed {
                    self.host_offers.push((offer.purpose, offer.id));
                    self.desktop.host_offer(&offer);
                }
                Ok(())
            }
            Message::Fetch(fetch) => self.serve(fetch),
            Message::DragEnter(drag) => {
                let current = self
                    .host_offers
                    .iter()
                    .any(|(purpose, id)| *purpose == Purpose::Drag && *id == drag.offer);
                if current {
                    self.desktop.host_drag(Drag::Enter(drag));
                }
                Ok(())
            }
            Message::DragMove(position) => {
                self.host_drag(Drag::Move(position));
                Ok(())
            }
            Message::DragDrop => {
                self.host_drag(Drag::Drop);
                Ok(())
            }
            Message::DragLeave => {
                self.host_drag(Drag::Leave);
                Ok(())
            }
            Message::DragQuery(position) => {
                if self.allows(Feature::DRAG) {
                    self.desktop.drag_query(position);
                }
                Ok(())
            }
            Message::Share(items) => {
                if self.allows(Feature::FOLDERS) {
                    self.desktop.shared(&items);
                }
                Ok(())
            }
            Message::Changed(paths) => {
                if self.allows(Feature::FOLDERS) {
                    self.desktop.changed(&paths);
                }
                Ok(())
            }
            Message::FolderAnswer { id, answer } => {
                self.desktop.folder_answer(id, answer);
                Ok(())
            }
            Message::MediaCommand(command) => {
                if self.allows(Feature::MEDIA) {
                    self.desktop.media_command(command);
                }
                Ok(())
            }
            Message::Seamless(on) => {
                if self.allows(Feature::WINDOW_LIST) {
                    self.desktop.seamless(on);
                }
                Ok(())
            }
            Message::WindowControl { id, control } => {
                if self.allows(Feature::WINDOW_CONTROL) {
                    self.desktop.window_control(id, control);
                }
                Ok(())
            }
            Message::Launch(id) => {
                if self.allows(Feature::APPLICATIONS) {
                    self.desktop.launch(id);
                }
                Ok(())
            }
            Message::TrayClick { id, click, at } => {
                if self.allows(Feature::TRAY) {
                    self.desktop.tray_click(id, click, at);
                }
                Ok(())
            }
            Message::TrayDismiss => {
                if self.allows(Feature::TRAY) {
                    self.desktop.tray_dismiss();
                }
                Ok(())
            }
            Message::Power(power) => {
                if self.allows(Feature::POWER) {
                    self.desktop.power(power);
                }
                Ok(())
            }
            Message::Run { id, run } => {
                if run.output.0 > run.errors.0 {
                    return Err(Fault::Violation("a run's streams out of order"));
                }
                self.host_opened(run.output)?;
                self.host_opened(run.errors)?;
                if self.transfers.outgoing() + 2 > MAX_STREAMS {
                    return Err(Fault::Violation("more open streams than the limit"));
                }
                // A program can outlive the connection that assigned its request ID.
                let local = self.request();
                self.runs.push(Running {
                    local,
                    request: id,
                    output: run.output,
                    errors: run.errors,
                });
                if self.allows(Feature::EXEC) {
                    self.desktop.run(local, run);
                } else {
                    let refused = message::Exit::Failed("the guest does not run programs".into());
                    self.ran(local, refused, Vec::new(), Vec::new());
                }
                Ok(())
            }
            Message::Kill(id) => {
                if self.allows(Feature::EXEC)
                    && let Some(run) = self.runs.iter().find(|run| run.request == id)
                {
                    self.desktop.kill(run.local);
                }
                Ok(())
            }
            Message::PutFile { id, put } => {
                self.host_opened(put.stream)?;
                if self.transfers.incoming() >= MAX_STREAMS {
                    return Err(Fault::Violation("more open streams than the limit"));
                }
                let sink = match self.allows(Feature::EXEC) {
                    true => self.desktop.write_file(&put.path),
                    false => Err("the guest takes no files".into()),
                };
                match sink {
                    Ok(sink) => {
                        self.transfers.receive_into(put.stream, sink);
                        self.puts.push((put.stream, id, put.path));
                    }
                    Err(reason) => {
                        // The host's bytes, already on their way, go nowhere.
                        self.transfers
                            .receive_into(put.stream, Box::new(std::io::sink()));
                        self.transfers
                            .abandon(put.stream, Outcome::Cancelled, &mut self.output);
                        self.filed(id, message::FileResult::Failed(reason));
                    }
                }
                Ok(())
            }
            Message::GetFile { id, get } => {
                self.host_opened(get.stream)?;
                if self.transfers.outgoing() >= MAX_STREAMS {
                    return Err(Fault::Violation("more open streams than the limit"));
                }
                let source = match self.allows(Feature::EXEC) {
                    true => self.desktop.read_file(&get.path),
                    false => Err("the guest gives no files".into()),
                };
                match source {
                    Ok((source, size)) => {
                        self.transfers.send(get.stream, source);
                        self.filed(id, message::FileResult::Done(size));
                    }
                    Err(reason) => {
                        let outcome = Outcome::Unavailable;
                        let stream = get.stream;
                        send(Message::Close { stream, outcome }, &mut self.output);
                        self.filed(id, message::FileResult::Failed(reason));
                    }
                }
                Ok(())
            }
            Message::Query { id, query } => {
                let feature = match query {
                    message::Query::Windows | message::Query::Applications => Feature::QUERIES,
                    message::Query::Capture(_) | message::Query::EndCapture => {
                        Feature::WINDOW_CAPTURE
                    }
                };
                if self.allows(feature) {
                    self.desktop.query(id, query);
                }
                Ok(())
            }
            Message::FolderRead(_)
            | Message::FolderWrite(_)
            | Message::FolderChange { .. }
            | Message::Media(_)
            | Message::Windows(_)
            | Message::Pointer(_)
            | Message::PointerHeld(_)
            | Message::PointerPosition(_)
            | Message::Applications(_)
            | Message::ApplicationIcon { .. }
            | Message::WindowIcon { .. }
            | Message::TrayIcons(_)
            | Message::TrayImage { .. }
            | Message::Answer { .. }
            | Message::Network(_)
            | Message::FirmwareRestart(_)
            | Message::Exited { .. }
            | Message::Filed { .. } => Err(Fault::Violation("an agent's message from the host")),
        }
    }

    /// Takes `stream` as one the host just opened, the next of its own.
    fn host_opened(&mut self, stream: StreamId) -> Result<(), Fault> {
        if stream.opener() != Some(Side::Host) || stream.0 <= self.host_stream {
            return Err(Fault::Violation(
                "a request on a stream the host cannot open",
            ));
        }
        self.host_stream = stream.0;
        Ok(())
    }

    fn filed(&mut self, id: u32, result: message::FileResult) {
        let result = match result {
            message::FileResult::Failed(reason) => {
                message::FileResult::Failed(reason.chars().take(256).collect())
            }
            result => result,
        };
        send(Message::Filed { id, result }, &mut self.output);
    }

    fn host_drag(&mut self, event: Drag) {
        if self.allows(Feature::DRAG) {
            self.desktop.host_drag(event);
        }
    }

    /// Checks that `stream` is one opened before, by the host or, for a
    /// write the host receives, by the agent, so that a Credit or Cancel
    /// racing with its Close is harmless but one for no stream is not.
    fn opened_by_host(&self, stream: StreamId) -> Result<(), Fault> {
        let opened = match stream.opener() {
            Some(Side::Host) => stream.0 <= self.host_stream,
            Some(Side::Agent) => stream.0 < self.next_stream,
            None => false,
        };
        match opened {
            true => Ok(()),
            false => Err(Fault::Violation("a stream never opened")),
        }
    }

    fn serve(&mut self, fetch: Fetch) -> Result<(), Fault> {
        let stream = fetch.stream;
        if stream.opener() != Some(Side::Host) || stream.0 <= self.host_stream {
            return Err(Fault::Violation("a fetch on a stream the host cannot open"));
        }
        if self.transfers.outgoing() >= MAX_STREAMS {
            return Err(Fault::Violation("more open streams than the limit"));
        }
        self.host_stream = stream.0;
        let held = self
            .guest_offers
            .source(fetch.offer, fetch.item, |purpose, _| {
                self.allows(Self::feature(purpose))
            });
        let source: Option<Box<dyn Read + Send>> = match held {
            Some(Source::Representation(()) | Source::File) => {
                self.desktop.open(fetch.offer, fetch.item)
            }
            Some(Source::Listing(listing)) => Some(Box::new(Cursor::new(listing.to_vec()))),
            None => None,
        };
        match source {
            Some(source) => self.transfers.send(stream, source),
            None => send(
                Message::Close {
                    stream,
                    outcome: Outcome::Unavailable,
                },
                &mut self.output,
            ),
        }
        Ok(())
    }
}
