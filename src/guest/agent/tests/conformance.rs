//! The real agent and host session exchange frames through an in-memory
//! carrier so each end can observe the other's flow control and faults.
#[path = "../../../vmm/protocol/tests/support/random.rs"]
mod random;
use random::XorShift;
use std::{
    io::{self, Cursor, Read, Write},
    sync::{Arc, Mutex},
};
use thufur_agent::{
    Agent, Desktop as GuestDesktop, Drag as GuestDrag, Fault,
    protocol::{
        StreamId,
        frame::{self, MAX_PAYLOAD},
        message::{
            Answer, Capability, Drag, Feature, FolderAnswer, FolderChange, Hold, Item,
            MediaCommand, Message, Offer, Outcome, Player, PointerShape, Position, Purpose, Query,
            Rect, Representation, Shared as Item_, Window, WindowControl, WindowKind,
        },
        tree::{self, Entry, Kind},
    },
};
use thufur_guest::{
    Agent as Connected, Desktop as HostDesktop, Drag as HostDrag, Fault as HostFault, Policy,
    Session,
};

const CLIPBOARD: Capability = Capability {
    feature: Feature::CLIPBOARD,
    version: 1,
};

const DRAG: Capability = Capability {
    feature: Feature::DRAG,
    version: 1,
};
const BOTH: Policy = Policy {
    clipboard_to_guest: true,
    clipboard_to_host: true,
    drag: true,
    folders: false,
    media: false,
    windows: false,
    commands: false,
    resolution: false,
    firmware: false,
};

#[derive(Clone, Debug, Eq, PartialEq)]
enum Event {
    Allowed(Vec<Capability>),
    Connected(Vec<Capability>),
    Disconnected,
    Offer(Offer),
    Opened(u32, u16),
    Fetched(StreamId, Outcome),
    Dragged(String),
    Shared(Vec<Item_>),
    Changed(Vec<String>),
    Answer(u32, FolderAnswer),
    Media(String),
    Windows(String),
    Query(u32, Query),
    Run(u32, String, Vec<String>),
    Killed(u32),
}

/// One side's desktop: what it was told, and the content it offers.
#[derive(Default)]
struct Recorder {
    events: Vec<Event>,
    content: Vec<Vec<u8>>,
    /// The files of the side's tree offer, by place.
    files: Vec<Vec<u8>>,
    /// A file the host wrote, as it is written and once whole.
    writing: Option<(String, Shared)>,
    written: Option<(String, Vec<u8>)>,
}

impl Recorder {
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        let bytes = match item {
            Item::Representation(index) => {
                self.events.push(Event::Opened(offer, index));
                self.content.get(usize::from(index))?.clone()
            }
            Item::File(index) => self.files.get(index as usize)?.clone(),
            Item::Tree => return None,
        };
        Some(Box::new(Cursor::new(bytes)))
    }
}

impl GuestDesktop for Recorder {
    fn allowed(&mut self, allowed: &[Capability]) {
        self.events.push(Event::Allowed(allowed.to_vec()));
    }
    fn disconnected(&mut self) {
        self.events.push(Event::Disconnected);
    }
    fn host_offer(&mut self, offer: &Offer) {
        self.events.push(Event::Offer(offer.clone()));
    }
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        Recorder::open(self, offer, item)
    }
    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.events.push(Event::Fetched(stream, outcome));
    }
    fn host_drag(&mut self, event: thufur_agent::Drag) {
        self.events.push(Event::Dragged(format!("{event:?}")));
    }
    fn drag_query(&mut self, position: Position) {
        self.events
            .push(Event::Dragged(format!("Query({position:?})")));
    }
    fn shared(&mut self, items: &[Item_]) {
        self.events.push(Event::Shared(items.to_vec()));
    }
    fn changed(&mut self, paths: &[String]) {
        self.events.push(Event::Changed(paths.to_vec()));
    }
    fn folder_answer(&mut self, id: u32, answer: FolderAnswer) {
        self.events.push(Event::Answer(id, answer));
    }
    fn media_command(&mut self, command: MediaCommand) {
        self.events.push(Event::Media(format!("{command:?}")));
    }
    fn seamless(&mut self, on: bool) {
        self.events.push(Event::Windows(format!("Seamless({on})")));
    }
    fn window_control(&mut self, id: u64, control: WindowControl) {
        self.events
            .push(Event::Windows(format!("{id} {control:?}")));
    }
    fn query(&mut self, id: u32, query: Query) {
        self.events.push(Event::Query(id, query));
    }
    fn run(&mut self, id: u32, run: thufur_guest::protocol::message::Run) {
        self.events.push(Event::Run(id, run.program, run.arguments));
    }
    fn kill(&mut self, id: u32) {
        self.events.push(Event::Killed(id));
    }
    fn write_file(&mut self, path: &str) -> Result<thufur_guest::Sink, String> {
        if path == "refused" {
            return Err("refused".into());
        }
        let (shared, sink) = sink();
        self.writing = Some((path.into(), shared));
        Ok(sink)
    }
    fn wrote_file(&mut self, path: &str, complete: bool) -> Result<u64, String> {
        let (_, shared) = self.writing.take().ok_or("nothing written")?;
        let bytes = shared.0.lock().unwrap().clone();
        let size = bytes.len() as u64;
        if complete {
            self.written = Some((path.into(), bytes));
        }
        Ok(size)
    }
    fn read_file(&mut self, path: &str) -> Result<(Box<dyn Read + Send>, u64), String> {
        match (path, self.content.first()) {
            ("/etc/a.bin", Some(bytes)) => {
                Ok((Box::new(Cursor::new(bytes.clone())), bytes.len() as u64))
            }
            _ => Err("no such file".into()),
        }
    }
}

impl HostDesktop for Recorder {
    fn connected(&mut self, agent: &Connected) {
        self.events
            .push(Event::Connected(agent.capabilities.clone()));
    }
    fn disconnected(&mut self) {
        self.events.push(Event::Disconnected);
    }
    fn guest_offer(&mut self, offer: &Offer) {
        self.events.push(Event::Offer(offer.clone()));
    }
    fn open(&mut self, offer: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        Recorder::open(self, offer, item)
    }
    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.events.push(Event::Fetched(stream, outcome));
    }
    fn guest_drag(&mut self, event: thufur_guest::Drag) {
        self.events.push(Event::Dragged(format!("{event:?}")));
    }
    fn guest_media(&mut self, player: Option<&Player>) {
        self.events.push(Event::Media(format!("{player:?}")));
    }
    fn guest_pointer(&mut self, shape: PointerShape) {
        self.events.push(Event::Windows(format!("{shape:?}")));
    }
    fn guest_pointer_held(&mut self, held: Option<Hold>) {
        self.events.push(Event::Windows(format!("held {held:?}")));
    }
    fn guest_windows(&mut self, windows: Option<&[Window]>) {
        let titles =
            windows.map(|windows| windows.iter().map(|w| w.title.clone()).collect::<Vec<_>>());
        self.events.push(Event::Windows(format!("{titles:?}")));
    }
}

/// A sink the test reads back.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Pair {
    host: Session<Recorder>,
    agent: Agent<Recorder>,
}

impl Pair {
    fn clipboard(policy: Policy) -> Self {
        let mut host = Session::new(Recorder::default(), policy);
        host.set_focus(true);
        let agent = Agent::new(Recorder::default(), "Windows", "11", vec![CLIPBOARD]);
        Self::connect(host, agent)
    }

    fn new(policy: Policy, features: &[Feature]) -> Self {
        let capabilities = features
            .iter()
            .map(|&feature| Capability {
                feature,
                version: 1,
            })
            .collect();
        let host = Session::new(Recorder::default(), policy);
        let agent = Agent::new(Recorder::default(), "Windows", "11", capabilities);
        Self::connect(host, agent)
    }

    fn commands(policy: Policy, guest: Recorder) -> Self {
        let host = Session::new(Recorder::default(), policy);
        let exec = Capability {
            feature: Feature::EXEC,
            version: 1,
        };
        let agent = Agent::new(guest, "Linux", "1", vec![exec]);
        Self::connect(host, agent)
    }

    fn connect(host: Session<Recorder>, mut agent: Agent<Recorder>) -> Self {
        agent.restart();
        let mut pair = Self { host, agent };
        pair.carry().unwrap();
        pair
    }

    /// Moves bytes both ways until neither side has more to say.
    fn carry(&mut self) -> Result<(), String> {
        loop {
            let to_agent = self.host.take_output();
            let to_host = self.agent.take_output();
            if to_agent.is_empty() && to_host.is_empty() {
                return Ok(());
            }
            self.agent
                .receive(&to_agent)
                .map_err(|fault| format!("agent: {fault}"))?;
            self.host
                .receive(&to_host)
                .map_err(|fault| format!("host: {fault}"))?;
        }
    }
}

fn content(length: usize) -> Vec<u8> {
    (0..length).map(|n| (n * 7 % 251) as u8).collect()
}

fn text(size: usize) -> Vec<Representation> {
    vec![Representation {
        media_type: "text/plain;charset=utf-8".into(),
        size: Some(size as u64),
    }]
}

#[test]
fn both_sides_negotiate_the_clipboard() {
    let pair = Pair::clipboard(BOTH);
    assert_eq!(
        pair.host.desktop().events,
        [Event::Connected(vec![CLIPBOARD])]
    );
    assert_eq!(
        pair.agent.desktop().events,
        [Event::Allowed(vec![CLIPBOARD])]
    );
    assert_eq!(pair.agent.host().unwrap().name, "Thufur");
}

#[test]
fn offers_cross_each_way_beyond_the_initial_credit() {
    let mut pair = Pair::clipboard(BOTH);
    let large = content(700 * 1024);

    // Host to guest: the agent learns of the offer and fetches it.
    pair.host.desktop_mut().content = vec![large.clone()];
    let offer = pair.host.announce(text(large.len())).unwrap().unwrap();
    pair.carry().unwrap();
    assert!(matches!(pair.agent.desktop().events.last(), Some(Event::Offer(o)) if o.id == offer));
    let sink = Shared::default();
    let stream = pair
        .agent
        .fetch(offer, Item::Representation(0), Box::new(sink.clone()))
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(*sink.0.lock().unwrap(), large);
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Fetched(stream, Outcome::Complete))
    );

    // Guest to host.
    pair.agent.desktop_mut().content = vec![large.clone()];
    let offer = pair.agent.announce(text(large.len())).unwrap().unwrap();
    pair.carry().unwrap();
    let sink = Shared::default();
    let stream = pair
        .host
        .fetch(offer, Item::Representation(0), Box::new(sink.clone()))
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(*sink.0.lock().unwrap(), large);
    assert_eq!(
        pair.host.desktop().events.last(),
        Some(&Event::Fetched(stream, Outcome::Complete))
    );
}

#[test]
fn a_disallowed_clipboard_crosses_nowhere() {
    let mut pair = Pair::clipboard(Policy::default());
    assert_eq!(pair.agent.desktop().events, [Event::Allowed(vec![])]);
    assert_eq!(pair.agent.announce(text(1)).unwrap(), None);
    assert_eq!(pair.host.announce(text(1)).unwrap(), None);
    pair.host.set_policy(Policy {
        clipboard_to_host: false,
        ..BOTH
    });
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Allowed(vec![CLIPBOARD]))
    );
}

#[test]
fn hostile_input_ends_the_epoch_with_a_report() {
    let mut pair = Pair::clipboard(BOTH);
    // Data on a stream the agent never opened.
    let mut bytes = Vec::new();
    frame::encode(StreamId(5), b"stray", &mut bytes).unwrap();
    assert!(matches!(
        pair.agent.receive(&bytes),
        Err(Fault::Violation(_))
    ));
    // The report reaches the host, which faults and has the carrier replugged.
    let report = pair.agent.take_output();
    assert!(matches!(
        pair.host.receive(&report),
        Err(HostFault::Agent(_))
    ));
    assert!(pair.agent.take_output().is_empty());

    // Mutated control frames never panic the agent, and each fault leaves a
    // report alone in its output.
    let mut random = XorShift(0x2545_f491_4f6c_dd1d);
    for _ in 0..2000 {
        let mut agent = Agent::new(Recorder::default(), "Windows", "11", vec![CLIPBOARD]);
        agent.restart();
        let _ = agent.take_output();
        let mut bytes = Vec::new();
        Message::Hello(thufur_agent::protocol::message::Hello {
            major: 1,
            name: "Thufur".into(),
            version: "1".into(),
            capabilities: vec![CLIPBOARD],
        })
        .encode(&mut bytes)
        .unwrap();
        let length = (random.next() % 64) as usize;
        let mut payload: Vec<u8> = (0..length).map(|_| random.next() as u8).collect();
        if let Some(kind) = payload.first_mut() {
            *kind %= 12;
        }
        let stream = StreamId((random.next() % 4) as u32);
        frame::encode(
            stream,
            &payload[..payload.len().min(MAX_PAYLOAD)],
            &mut bytes,
        )
        .unwrap();
        if agent.receive(&bytes).is_err() {
            let report = agent.take_output();
            let mut decoder = frame::Decoder::default();
            decoder.push(&report);
            let frame = decoder.next_frame().unwrap().unwrap();
            assert!(decoder.next_frame().unwrap().is_none());
            assert!(matches!(
                Message::decode(&frame.payload),
                Ok(thufur_agent::protocol::message::Decoded::Message(
                    Message::ProtocolError(_)
                ))
            ));
        }
    }
}

/// A folder of two files, one beyond the initial credit, and a file beside
/// it, with the files' bytes by place in the listing.
fn folder() -> (Vec<Entry>, Vec<Vec<u8>>) {
    let entry = |path: &str, kind, size| Entry {
        path: path.into(),
        kind,
        size,
        modified: Some(1_700_000_000_000),
    };
    let (large, small) = (content(600 * 1024), content(1234));
    let entries = vec![
        entry("Folder", Kind::Directory, 0),
        entry("Folder/large.bin", Kind::File, large.len() as u64),
        entry("Folder/empty.txt", Kind::File, 0),
        entry("small.txt", Kind::File, small.len() as u64),
    ];
    let files = vec![Vec::new(), large, Vec::new(), small];
    (entries, files)
}

fn sink() -> (Shared, Box<Shared>) {
    let sink = Shared::default();
    (sink.clone(), Box::new(sink))
}

#[test]
fn a_dragged_tree_crosses_each_way_with_its_files() {
    let mut pair = Pair::new(BOTH, &[Feature::CLIPBOARD, Feature::DRAG]);
    assert_eq!(
        pair.agent.desktop().events,
        [Event::Allowed(vec![CLIPBOARD, DRAG])]
    );
    let (entries, files) = folder();

    // Host to guest: a drop, then the listing and each file, unfocused.
    pair.host.desktop_mut().files = files.clone();
    let offer = pair
        .host
        .offer(Purpose::Drag, Vec::new(), Some(entries.clone()))
        .unwrap()
        .unwrap();
    let at = |x| Position { head: 0, x, y: 5 };
    pair.host.drag(HostDrag::Enter(Drag {
        offer,
        head: 0,
        x: 1,
        y: 5,
    }));
    pair.host.drag(HostDrag::Move(at(9)));
    pair.host.drag(HostDrag::Drop);
    pair.carry().unwrap();
    let events = &pair.agent.desktop().events;
    assert!(matches!(&events[1], Event::Offer(o) if o.tree == Some(tree::summary(&entries))));
    assert_eq!(events[2..].len(), 3);
    let (listing, sink_box) = sink();
    pair.agent.fetch(offer, Item::Tree, sink_box).unwrap();
    pair.carry().unwrap();
    let received = tree::decode(&listing.0.lock().unwrap()).unwrap();
    assert_eq!(received, entries);
    for (index, entry) in received.iter().enumerate() {
        let (bytes, sink_box) = sink();
        let stream = pair
            .agent
            .fetch(offer, Item::File(index as u32), sink_box)
            .unwrap();
        pair.carry().unwrap();
        let outcome = match entry.kind {
            Kind::File => Outcome::Complete,
            Kind::Directory => Outcome::Unavailable,
        };
        assert_eq!(
            pair.agent.desktop().events.last(),
            Some(&Event::Fetched(stream, outcome))
        );
        if entry.kind == Kind::File {
            assert_eq!(*bytes.0.lock().unwrap(), files[index]);
        }
    }

    // Guest to host, after the host's pointer leaves with a button held.
    pair.host.drag_query(at(640));
    pair.carry().unwrap();
    assert!(matches!(
        pair.agent.desktop().events.last(),
        Some(Event::Dragged(query)) if query.starts_with("Query")
    ));
    pair.agent.desktop_mut().files = files.clone();
    let offer = pair
        .agent
        .offer(Purpose::Drag, Vec::new(), Some(entries.clone()))
        .unwrap()
        .unwrap();
    pair.agent.drag(GuestDrag::Enter(Drag {
        offer,
        head: 0,
        x: 3,
        y: 4,
    }));
    pair.agent.drag(GuestDrag::Drop);
    pair.carry().unwrap();
    let (bytes, sink_box) = sink();
    pair.host.fetch(offer, Item::File(1), sink_box).unwrap();
    pair.carry().unwrap();
    assert_eq!(*bytes.0.lock().unwrap(), files[1]);
    let dragged = pair
        .host
        .desktop()
        .events
        .iter()
        .filter(|event| matches!(event, Event::Dragged(_)))
        .count();
    assert_eq!(dragged, 2);

    // A tree that leaves its root is refused before it is sent.
    let mut escaping = entries.clone();
    escaping[3].path = "../small.txt".into();
    assert!(
        pair.agent
            .offer(Purpose::Drag, Vec::new(), Some(escaping))
            .is_err()
    );
}

#[test]
fn the_shared_folder_serves_reads_writes_and_changes_within_its_items() {
    use thufur_guest::folders::{Item as Folder, Server};
    let root = std::env::temp_dir().join(format!("thufur-share-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("Work/docs")).unwrap();
    std::fs::create_dir_all(root.join("Reference")).unwrap();
    let big = content(600 * 1024);
    std::fs::write(root.join("Work/docs/big.bin"), &big).unwrap();
    let policy = Policy {
        folders: true,
        ..Policy::default()
    };
    let mut pair = Pair::new(policy, &[Feature::FOLDERS]);
    pair.host.share(Some(Server::new(vec![
        Folder {
            name: "Work".into(),
            path: root.join("Work"),
            writable: true,
        },
        Folder {
            name: "Reference".into(),
            path: root.join("Reference"),
            writable: false,
        },
    ])));
    pair.carry().unwrap();
    // An empty share follows the connection, and this one the server.
    let shared = pair
        .agent
        .desktop()
        .events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::Shared(items) => Some(items.clone()),
            _ => None,
        });
    assert_eq!(shared.unwrap().len(), 2);

    // Listings and a range past the initial credit.
    let (listing, sink_box) = sink();
    pair.agent.folder_read("Work/docs", None, sink_box).unwrap();
    pair.carry().unwrap();
    let entries = tree::decode(&listing.0.lock().unwrap()).unwrap();
    assert_eq!(entries[0].path, "big.bin");
    let (bytes, sink_box) = sink();
    let range = Some((100, 500 * 1024));
    pair.agent
        .folder_read("Work/docs/big.bin", range, sink_box)
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(*bytes.0.lock().unwrap(), big[100..100 + 500 * 1024]);

    // A write over the version the guest saw, and one into a read-only item.
    let answer = |pair: &Pair| match pair.agent.desktop().events.last() {
        Some(Event::Answer(_, answer)) => answer.clone(),
        other => panic!("{other:?}"),
    };
    let base = entries[0].modified;
    let written = content(300 * 1024);
    let source = Box::new(Cursor::new(written.clone()));
    let size = written.len() as u64;
    pair.agent
        .folder_write("Work/docs/big.bin", size, None, base, source)
        .unwrap();
    pair.carry().unwrap();
    assert!(matches!(answer(&pair), FolderAnswer::Done(Some(_))));
    assert_eq!(
        std::fs::read(root.join("Work/docs/big.bin")).unwrap(),
        written
    );
    let source = Box::new(Cursor::new(vec![1; 10]));
    pair.agent
        .folder_write("Reference/x.bin", 10, None, None, source)
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(answer(&pair), FolderAnswer::ReadOnly);
    assert!(!root.join("Reference/x.bin").exists());

    // Changes, the host's notice, and a path that leaves the folder.
    let change = FolderChange::MakeDirectory("Work/new".into());
    pair.agent.folder_change(change).unwrap();
    pair.carry().unwrap();
    assert_eq!(answer(&pair), FolderAnswer::Done(None));
    pair.host.changed(vec!["Work".into()]);
    pair.carry().unwrap();
    assert!(matches!(
        pair.agent.desktop().events.last(),
        Some(Event::Changed(_))
    ));
    let escape = FolderChange::Delete("Work/../Reference".into());
    assert_eq!(pair.agent.folder_change(escape), None);
    pair.carry().unwrap();

    // Sharing turned off shares nothing, at once and on the next connection.
    let off = Policy {
        folders: false,
        ..policy
    };
    pair.host.set_policy(off);
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Shared(Vec::new()))
    );
    pair.host.restart();
    pair.agent.restart();
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Shared(Vec::new()))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_guest_player_and_its_artwork_cross_and_commands_return() {
    let policy = Policy {
        media: true,
        windows: true,
        ..Policy::default()
    };
    let mut pair = Pair::new(policy, &[Feature::MEDIA]);

    // The artwork is an offer of its own, which the host fetches.
    pair.agent.desktop_mut().content = vec![content(90 * 1024)];
    let png = Representation {
        media_type: "image/png".into(),
        size: Some(90 * 1024),
    };
    let artwork = pair.agent.offer(Purpose::Artwork, vec![png], None).unwrap();
    let player = Player {
        title: "Track".into(),
        playback: Some(thufur_agent::protocol::message::Playback::Playing),
        duration_us: Some(180_000_000),
        position_us: Some((12_000_000, 300_000)),
        artwork,
        ..Player::default()
    };
    pair.agent.media(Some(player.clone()));
    pair.carry().unwrap();
    assert!(matches!(
        pair.host.desktop().events.last(),
        Some(Event::Media(text)) if text.contains("Track")
    ));
    let (bytes, sink_box) = sink();
    pair.host
        .fetch(artwork.unwrap(), Item::Representation(0), sink_box)
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(bytes.0.lock().unwrap().len(), 90 * 1024);

    // The host's controls reach the player, and its end reaches the host.
    pair.host.media_command(MediaCommand::Seek(30_000_000));
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Media("Seek(30000000)".into()))
    );
    pair.agent.media(None);
    pair.carry().unwrap();
    assert_eq!(
        pair.host.desktop().events.last(),
        Some(&Event::Media("None".into()))
    );
}

#[test]
fn seamless_mode_lists_windows_only_while_on_and_controls_return() {
    let policy = Policy {
        windows: true,
        ..Policy::default()
    };
    let mut pair = Pair::new(policy, &[Feature::WINDOW_LIST, Feature::WINDOW_CONTROL]);
    let window = Window {
        id: 42,
        head: 0,
        frame: Rect {
            x: 10,
            y: 20,
            width: 640,
            height: 480,
        },
        radius: 8,
        kind: WindowKind::Normal,
        owner: None,
        title: "Notepad".into(),
        maximized: false,
        minimized: false,
        resizable: true,
        topmost: false,
        focused: true,
        surface: None,
    };
    let windows = |pair: &Pair| -> Vec<String> {
        let events = &pair.host.desktop().events;
        events
            .iter()
            .filter_map(|event| match event {
                Event::Windows(windows) => Some(windows.clone()),
                _ => None,
            })
            .collect()
    };

    // A list before the host asks for one stays on the guest.
    pair.agent.windows(Some(vec![window.clone()]));
    pair.carry().unwrap();
    assert!(windows(&pair).is_empty());

    pair.host.seamless(true);
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Windows("Seamless(true)".into()))
    );
    pair.agent.windows(Some(vec![window.clone()]));
    pair.agent.windows(None);
    pair.carry().unwrap();
    assert_eq!(windows(&pair), ["Some([\"Notepad\"])", "None"]);

    pair.host.window_control(42, WindowControl::Activate);
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Windows("42 Activate".into()))
    );

    pair.agent.pointer(PointerShape::Text);
    pair.carry().unwrap();
    assert_eq!(
        pair.host.desktop().events.last(),
        Some(&Event::Windows("Text".into()))
    );

    // A new epoch asks again, and leaving seamless mode stops the lists.
    pair.agent.restart();
    pair.host.restart();
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Windows("Seamless(true)".into()))
    );
    pair.host.seamless(false);
    pair.agent.windows(Some(vec![window]));
    pair.carry().unwrap();
    assert_eq!(windows(&pair).len(), 3);
}

#[test]
fn a_held_pointer_reaches_the_host_whatever_its_settings() {
    let mut pair = Pair::new(Policy::default(), &[Feature::POINTER_HOLD]);
    let area = Hold {
        head: 0,
        frame: Rect {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        },
    };
    pair.agent.pointer_held(Some(area));
    pair.agent.pointer_held(Some(area));
    pair.carry().unwrap();
    let held = |pair: &Pair| {
        let events = &pair.host.desktop().events;
        events
            .iter()
            .filter(|event| matches!(event, Event::Windows(e) if e.starts_with("held")))
            .count()
    };
    // Once per change, and again for a host that connects while it lasts.
    assert_eq!(held(&pair), 1);
    pair.agent.restart();
    pair.host.restart();
    pair.carry().unwrap();
    assert_eq!(held(&pair), 2);
    assert_eq!(
        pair.host.desktop().events.last(),
        Some(&Event::Windows(format!("held {:?}", Some(area))))
    );
}

#[test]
fn a_query_is_answered_once_without_seamless_mode() {
    let policy = Policy {
        windows: true,
        ..Policy::default()
    };
    let mut pair = Pair::new(policy, &[Feature::WINDOW_LIST, Feature::QUERIES]);

    let answer = pair.host.query(Query::Windows).unwrap();
    pair.carry().unwrap();
    assert_eq!(
        pair.agent.desktop().events.last(),
        Some(&Event::Query(1, Query::Windows))
    );
    pair.agent.answer(1, Answer::Windows(Some(Vec::new())));
    // An answer nobody waits for is dropped.
    pair.agent.answer(9, Answer::Captured(None));
    pair.carry().unwrap();
    assert_eq!(answer.try_recv(), Ok(Answer::Windows(Some(Vec::new()))));
    // The list stays out of the desktop, whose windows follow seamless mode.
    assert!(
        !pair
            .host
            .desktop()
            .events
            .iter()
            .any(|event| matches!(event, Event::Windows(_)))
    );

    // An agent that does not announce a feature is not asked for it.
    assert!(pair.host.query(Query::Capture(7)).is_err());

    // A reset ends the wait.
    let answer = pair.host.query(Query::Applications).unwrap();
    pair.host.restart();
    assert!(answer.recv().is_err());
}

#[test]
fn a_program_runs_where_allowed_and_its_output_returns() {
    use thufur_guest::{Ran, protocol::message::Exit};
    let mut pair = Pair::commands(Policy::default(), Recorder::default());
    // A machine that does not allow commands asks for none.
    assert!(pair.host.run("true", &[], None).is_err());

    let policy = Policy {
        commands: true,
        ..Policy::default()
    };
    pair.host.set_policy(policy);
    pair.carry().unwrap();
    let (first, pending) = pair.host.run("sleep", &["9".into()], None).unwrap();
    pair.carry().unwrap();
    let Some(&Event::Run(old, ..)) = pair.agent.desktop().events.last() else {
        panic!("the agent ran nothing");
    };

    // A restored machine has a fresh host while the old program can still finish.
    pair = Pair::connect(Session::new(Recorder::default(), policy), pair.agent);
    assert!(pending.recv().is_err());
    let (asked, ran) = pair.host.run("uname", &["-a".into()], None).unwrap();
    assert_eq!(asked, first);
    pair.carry().unwrap();
    let Some(Event::Run(id, program, arguments)) = pair.agent.desktop().events.last() else {
        panic!("the agent ran nothing");
    };
    let id = *id;
    assert_eq!(
        (program.as_str(), arguments.as_slice()),
        ("uname", &["-a".to_string()][..])
    );
    // Output beyond the first credit still arrives whole, before the exit.
    let output = content(300_000);
    pair.agent.ran(old, Exit::Code(1), Vec::new(), Vec::new());
    pair.agent
        .ran(id, Exit::Code(3), output.clone(), b"warning".to_vec());
    pair.carry().unwrap();
    assert_eq!(
        ran.try_recv(),
        Ok(Ran {
            exit: Exit::Code(3),
            output,
            errors: b"warning".to_vec(),
            timed_out: false,
        })
    );

    // A kill reaches the agent while the program runs.
    let (id, _ran) = pair.host.run("sleep", &["9".into()], None).unwrap();
    pair.host.kill(id);
    pair.carry().unwrap();
    assert!(matches!(
        pair.agent.desktop().events.as_slice(),
        [.., Event::Run(local, ..), Event::Killed(killed)] if local == killed
    ));

    // A reset ends the wait.
    let (_, ran) = pair.host.run("sleep", &["9".into()], None).unwrap();
    pair.host.restart();
    assert!(ran.recv().is_err());
}

#[test]
fn files_cross_each_way_where_allowed() {
    let guest = Recorder {
        content: vec![content(400_000)],
        ..Recorder::default()
    };
    let policy = Policy {
        commands: true,
        ..Policy::default()
    };
    let mut pair = Pair::commands(policy, guest);

    // A write beyond the first credit lands whole, then is answered.
    let bytes = content(300_000);
    let size = bytes.len() as u64;
    let put = pair
        .host
        .put_file("notes/a.bin", Box::new(Cursor::new(bytes.clone())), size)
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(put.try_recv(), Ok(Ok(size)));
    assert_eq!(
        pair.agent.desktop().written,
        Some(("notes/a.bin".into(), bytes))
    );

    // A read brings the guest's file whole.
    let (sink, sunk) = sink();
    let get = pair.host.get_file("/etc/a.bin", sunk).unwrap();
    pair.carry().unwrap();
    assert_eq!(get.try_recv(), Ok(Ok(400_000)));
    assert_eq!(*sink.0.lock().unwrap(), content(400_000));

    // A file the guest refuses is answered with why, both ways.
    let get = pair.host.get_file("missing", Box::new(io::sink())).unwrap();
    let put = pair
        .host
        .put_file("refused", Box::new(Cursor::new(vec![1, 2, 3])), 3)
        .unwrap();
    pair.carry().unwrap();
    assert_eq!(get.try_recv(), Ok(Err("no such file".into())));
    assert_eq!(put.try_recv(), Ok(Err("refused".into())));

    // A machine that does not allow commands moves no files.
    pair.host.set_policy(Policy::default());
    pair.carry().unwrap();
    assert!(
        pair.host
            .get_file("/etc/a.bin", Box::new(io::sink()))
            .is_err()
    );
}
