//! The session's conformance suite against a scripted agent: negotiation,
//! focus and settings, an outside client's clipboard, power and fuzzed
//! input. The features run end to end in the agent's suite.
#[path = "../../../vmm/protocol/tests/support/random.rs"]
mod random;
mod support;

use random::XorShift;
use support::{Agent, Event, Recorder, Shared, exchange, hello};
use thufur_guest::{
    Clipboard, ClipboardFetch, ClipboardRead, Policy, Session,
    protocol::{
        StreamId, frame,
        message::{Capability, Feature, Item, Message, Outcome, PNG, Representation, TEXT},
    },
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

fn clipboard(version: u16) -> Capability {
    Capability {
        feature: Feature::CLIPBOARD,
        version,
    }
}

/// A session with a connected agent that announced the clipboard, focused.
fn connected(host: Vec<Vec<u8>>) -> (Session<Recorder>, Agent) {
    let desktop = Recorder {
        host,
        ..Recorder::default()
    };
    let mut session = Session::new(desktop, BOTH);
    session.set_focus(true);
    let mut agent = Agent::new();
    agent.send(hello(vec![clipboard(1)]));
    exchange(&mut session, &mut agent).unwrap();
    (session, agent)
}

fn text(media_type: &str) -> Vec<Representation> {
    vec![Representation {
        media_type: media_type.into(),
        size: None,
    }]
}

#[test]
fn power_goes_to_an_agent_that_offers_it() {
    use thufur_guest::protocol::message::{FirmwareSetting, Power};
    let mut session = Session::new(Recorder::default(), BOTH);
    let mut agent = Agent::new();
    agent.send(hello(vec![clipboard(1)]));
    exchange(&mut session, &mut agent).unwrap();
    assert!(!session.guest_power(false), "no tools listen");
    session.restart();
    let mut agent = Agent::new();
    let power = Capability {
        feature: Feature::POWER,
        version: 1,
    };
    agent.send(hello(vec![power]));
    exchange(&mut session, &mut agent).unwrap();
    assert!(session.guest_power(true));
    exchange(&mut session, &mut agent).unwrap();
    assert_eq!(agent.received.last(), Some(&Message::Power(Power::Restart)));

    // A firmware restart shuts the guest down only where the front end
    // restarts the machine.
    let off = FirmwareSetting::SecureBoot(false);
    let firmware = Capability {
        feature: Feature::FIRMWARE,
        version: 1,
    };
    for allowed in [false, true] {
        session.set_policy(Policy {
            firmware: allowed,
            ..BOTH
        });
        session.restart();
        let mut agent = Agent::new();
        agent.send(hello(vec![power, firmware]));
        agent.send(Message::FirmwareRestart(off));
        exchange(&mut session, &mut agent).unwrap();
        let shut_down = agent.received.last() == Some(&Message::Power(Power::Off));
        let heard = session.desktop().events.last() == Some(&Event::FirmwareRestart(off));
        assert_eq!((shut_down, heard), (allowed, allowed));
    }
}

#[test]
fn negotiation_meets_at_the_lower_version_and_follows_the_settings() {
    let mut session = Session::new(Recorder::default(), BOTH);
    let mut agent = Agent::new();
    let unknown = Capability {
        feature: Feature(900),
        version: 1,
    };
    agent.send(hello(vec![unknown, clipboard(3)]));
    exchange(&mut session, &mut agent).unwrap();
    let rest = [
        Feature::DRAG,
        Feature::FOLDERS,
        Feature::MEDIA,
        Feature::WINDOW_LIST,
        Feature::WINDOW_CONTROL,
        Feature::APPLICATIONS,
        Feature::QUERIES,
        Feature::WINDOW_CAPTURE,
        Feature::POINTER_HOLD,
        Feature::EXEC,
        Feature::RESOLUTION,
        Feature::POWER,
        Feature::FIRMWARE,
        Feature::TRAY,
    ]
    .map(|feature| Capability {
        feature,
        version: 1,
    });
    assert!(
        matches!(&agent.received[0], Message::Hello(host) if host.capabilities[0] == clipboard(1) && host.capabilities[1..] == rest)
    );
    assert_eq!(agent.received[1], Message::Allowed(vec![clipboard(1)]));
    assert_eq!(session.agent().unwrap().capabilities, vec![clipboard(1)]);

    session.set_policy(Policy::default());
    exchange(&mut session, &mut agent).unwrap();
    assert_eq!(agent.received.last(), Some(&Message::Allowed(Vec::new())));

    // An agent of an unknown major connects with nothing allowed.
    session.restart();
    let mut newer = Agent::new();
    newer.send(Message::Hello(thufur_guest::protocol::message::Hello {
        major: 2,
        name: "Newer".into(),
        version: "9".into(),
        capabilities: vec![clipboard(1)],
    }));
    exchange(&mut session, &mut newer).unwrap();
    assert!(session.agent().unwrap().capabilities.is_empty());
    assert_eq!(newer.received[1], Message::Allowed(Vec::new()));
}

#[test]
fn nothing_crosses_while_unfocused_or_disabled() {
    let (mut session, mut agent) = connected(vec![b"secret".to_vec()]);
    session.set_focus(false);
    assert_eq!(session.announce(text("text/plain")), Ok(None));
    agent.offer(1, vec![("text/plain", b"guest".to_vec())]);
    exchange(&mut session, &mut agent).unwrap();
    assert!(
        !session
            .desktop()
            .events
            .iter()
            .any(|event| matches!(event, Event::GuestOffer(_)))
    );
    assert!(
        session
            .fetch(1, Item::Representation(0), Box::new(Shared::default()))
            .is_none()
    );

    session.set_focus(true);
    let id = session.announce(text("text/plain")).unwrap().unwrap();
    session.set_policy(Policy {
        clipboard_to_guest: false,
        ..BOTH
    });
    let stream = agent.fetch(id, 0);
    exchange(&mut session, &mut agent).unwrap();
    assert!(!agent.data.contains_key(&stream));
    assert_eq!(agent.closes(), vec![(stream, Outcome::Unavailable)]);
}

/// Starts a read of the guest's clipboard, which must fetch.
fn fetching(session: &mut Session<Recorder>) -> ClipboardFetch {
    match session.read_clipboard() {
        Ok(ClipboardRead::Fetching(fetch)) => fetch,
        _ => panic!("the read does not fetch"),
    }
}

#[test]
fn an_outside_client_uses_the_clipboard_without_focus_or_the_hosts() {
    let (mut session, mut agent) = connected(Vec::new());
    session.set_focus(false);
    agent.offer(1, vec![(TEXT, "guest 文字".as_bytes().to_vec())]);
    exchange(&mut session, &mut agent).unwrap();
    let fetch = fetching(&mut session);
    exchange(&mut session, &mut agent).unwrap();
    let outcome = fetch.done.try_recv().unwrap();
    assert_eq!(
        fetch.finish(outcome),
        Ok(Clipboard::Text("guest 文字".into()))
    );

    // Text the client writes comes from the session, not the host's clipboard.
    session.write_clipboard("host 文字").unwrap();
    exchange(&mut session, &mut agent).unwrap();
    let Some(Message::Offer(offer)) = agent.received.last().cloned() else {
        panic!("no offer reached the agent");
    };
    let stream = agent.fetch(offer.id, 0);
    exchange(&mut session, &mut agent).unwrap();
    assert_eq!(agent.data[&stream], "host 文字".as_bytes());
    assert!(!has_opened(&session));
    assert!(matches!(
        session.read_clipboard(),
        Ok(ClipboardRead::Held(Clipboard::Text(text))) if text == "host 文字"
    ));

    // A later copy in the guest is the guest's again, here as an image.
    agent.offer(2, vec![(PNG, vec![0x89, b'P'])]);
    exchange(&mut session, &mut agent).unwrap();
    let fetch = fetching(&mut session);
    exchange(&mut session, &mut agent).unwrap();
    let outcome = fetch.done.try_recv().unwrap();
    assert_eq!(fetch.finish(outcome), Ok(Clipboard::Png(vec![0x89, b'P'])));

    // What the host's own clipboard offered is not the guest's to give.
    session.set_focus(true);
    session.announce(text(TEXT)).unwrap().unwrap();
    assert!(session.read_clipboard().is_err());

    // The settings still decide each direction.
    let mut policy = session.policy();
    policy.clipboard_to_guest = false;
    session.set_policy(policy);
    assert!(session.write_clipboard("no").is_err());
    policy.clipboard_to_guest = true;
    policy.clipboard_to_host = false;
    session.set_policy(policy);
    assert!(session.read_clipboard().is_err());
}

fn has_opened(session: &Session<Recorder>) -> bool {
    let events = &session.desktop().events;
    events
        .iter()
        .any(|event| matches!(event, Event::Opened(..)))
}

impl XorShift {
    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

#[test]
fn hostile_input_faults_or_passes_but_never_breaks_the_session() {
    let mut random = XorShift(0x9e37_79b9_7f4a_7c15);
    let mut valid = Vec::new();
    for message in [
        Message::Credit {
            stream: StreamId(1),
            bytes: 4096,
        },
        Message::Close {
            stream: StreamId(2),
            outcome: Outcome::Complete,
        },
        Message::Offer(thufur_guest::protocol::message::Offer {
            id: 1,
            purpose: thufur_guest::protocol::message::Purpose::Clipboard,
            representations: text("text/plain"),
            tree: None,
        }),
        Message::Unsupported(3),
    ] {
        message.encode(&mut valid).unwrap();
    }
    for case in 0..2000 {
        let (mut session, mut agent) = connected(vec![vec![0; 1024]]);
        session.announce(text("text/plain")).unwrap();
        let mut input = match case % 3 {
            0 => (0..random.below(256))
                .map(|_| random.next() as u8)
                .collect(),
            _ => valid.clone(),
        };
        for _ in 0..1 + random.below(8) {
            if input.is_empty() {
                break;
            }
            let at = random.below(input.len());
            match random.below(3) {
                0 => input[at] = random.next() as u8,
                1 => input.truncate(at),
                _ => input.insert(at, random.next() as u8),
            }
        }
        agent.raw(&input);
        let _ = exchange(&mut session, &mut agent);
        // Whatever happened, a restart and a clean agent recover the channel.
        session.restart();
        let mut fresh = Agent::new();
        fresh.send(hello(vec![clipboard(1)]));
        exchange(&mut session, &mut fresh).unwrap_or_else(|fault| panic!("case {case}: {fault}"));
        assert!(session.agent().is_some(), "case {case}");
    }

    // An agent that sends without reading the answers is cut off before
    // they pile up in the host.
    let (mut session, _) = connected(Vec::new());
    let mut unknown = Vec::new();
    while unknown.len() < 64 * 1024 {
        frame::encode(StreamId::CONTROL, &0x1234u16.to_le_bytes(), &mut unknown).unwrap();
    }
    let faulted = (0..1024).any(|_| session.receive(&unknown).is_err());
    assert!(faulted);

    // A second Hello is the next agent's, which ends the connection unlogged.
    let (mut session, mut agent) = connected(Vec::new());
    agent.send(hello(Vec::new()));
    assert_eq!(
        exchange(&mut session, &mut agent),
        Err(thufur_guest::Fault::Successor)
    );

    // Changes the guest cannot name do not reach it.
    let folders = Capability {
        feature: Feature::FOLDERS,
        version: 1,
    };
    let mut session = Session::new(
        Recorder::default(),
        Policy {
            folders: true,
            ..BOTH
        },
    );
    let mut agent = Agent::new();
    agent.send(hello(vec![folders]));
    exchange(&mut session, &mut agent).unwrap();
    session.changed(vec!["Shared/a:b".into(), "x".repeat(1100)]);
    exchange(&mut session, &mut agent).unwrap();
    assert!(
        !agent
            .received
            .iter()
            .any(|m| matches!(m, Message::Changed(_)))
    );
}

/// A desktop that panics when the first agent connects.
#[derive(Default)]
struct Panicking {
    connections: u32,
    faults: Vec<thufur_guest::Fault>,
}

impl thufur_guest::Desktop for Panicking {
    fn connected(&mut self, _agent: &thufur_guest::Agent) {
        self.connections += 1;
        assert!(self.connections > 1, "the first agent");
    }

    fn disconnected(&mut self) {}

    fn faulted(&mut self, fault: &thufur_guest::Fault) {
        self.faults.push(fault.clone());
    }

    fn guest_offer(&mut self, _offer: &thufur_guest::protocol::message::Offer) {}

    fn open(&mut self, _offer: u32, _item: Item) -> Option<Box<dyn std::io::Read + Send>> {
        None
    }

    fn fetched(&mut self, _stream: StreamId, _outcome: Outcome) {}
}

#[test]
fn a_panic_ends_its_connection_and_the_next_one_is_served() {
    use std::{io::Read, io::Write, time::Duration};
    use thufur_platform::LocalStream;
    let socket = std::env::temp_dir().join(format!("thufur-panic-{}.sock", std::process::id()));
    let channel = thufur_guest::Channel::listen(&socket, Panicking::default(), BOTH).unwrap();
    let mut said = Vec::new();
    hello(Vec::new()).encode(&mut said).unwrap();
    let serve = || {
        let mut stream = LocalStream::connect(&socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream.write_all(&said).unwrap();
        stream
    };
    // The panic closes the connection after the host's Hello.
    let mut first = serve();
    let mut ignored = Vec::new();
    first.read_to_end(&mut ignored).unwrap();
    let second = serve();
    let mut connected = false;
    for _ in 0..1000 {
        connected = channel.with(|session| session.agent().is_some());
        if connected {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(second);
    let _ = std::fs::remove_file(&socket);
    assert!(connected);
    let faults = channel.with(|session| session.desktop().faults.clone());
    assert!(
        matches!(&faults[..], [thufur_guest::Fault::Panic(message)] if message == "the first agent")
    );
}
