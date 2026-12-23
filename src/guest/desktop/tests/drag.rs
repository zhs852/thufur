//! Folder drags and the shared folder's changes over a real host session and a
//! socket-connected test agent.
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use thufur_agent::{
    Agent, Desktop, Drag,
    protocol::{
        StreamId,
        message::{self, Capability, Feature, Item, Offer, Outcome, Position, Purpose},
        tree::{self, Entry, Kind},
    },
};
use thufur_desktop::{DragEvent, Event, Tools};
use thufur_guest::{Policy, folders};
use thufur_platform::LocalStream;

/// What the guest saw, and the files it offers by place.
#[derive(Default)]
struct Guest {
    offers: Vec<Offer>,
    drags: Vec<Drag>,
    fetched: Vec<(StreamId, Outcome)>,
    files: Vec<Vec<u8>>,
    changed: Vec<String>,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Guest>>);

impl Desktop for Shared {
    fn allowed(&mut self, _: &[Capability]) {}
    fn disconnected(&mut self) {}
    fn host_offer(&mut self, offer: &Offer) {
        self.0.lock().unwrap().offers.push(offer.clone());
    }
    fn open(&mut self, _: u32, item: Item) -> Option<Box<dyn Read + Send>> {
        let Item::File(index) = item else { return None };
        let bytes = self.0.lock().unwrap().files.get(index as usize)?.clone();
        Some(Box::new(Cursor::new(bytes)))
    }
    fn host_drag(&mut self, event: Drag) {
        self.0.lock().unwrap().drags.push(event);
    }
    fn fetched(&mut self, stream: StreamId, outcome: Outcome) {
        self.0.lock().unwrap().fetched.push((stream, outcome));
    }
    fn changed(&mut self, paths: &[String]) {
        self.0.lock().unwrap().changed.extend_from_slice(paths);
    }
}

/// Bytes a fetch fills.
#[derive(Clone, Default)]
struct Bytes(Arc<Mutex<Vec<u8>>>);

impl Write for Bytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

type Connected = Arc<Mutex<Agent<Shared>>>;

/// Connects an agent to the session at `socket` and carries bytes both ways.
fn connect(socket: &Path, guest: Shared) -> Connected {
    let features = [Feature::DRAG, Feature::FOLDERS].map(|feature| Capability {
        feature,
        version: 1,
    });
    let agent = Arc::new(Mutex::new(Agent::new(guest, "Test", "1", features.into())));
    agent.lock().unwrap().restart();
    let stream = LocalStream::connect(socket).unwrap();
    let mut reader = stream.try_clone().unwrap();
    let reading = Arc::clone(&agent);
    thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(read @ 1..) = reader.read(&mut buffer) {
            reading.lock().unwrap().receive(&buffer[..read]).unwrap();
        }
    });
    let writing = Arc::downgrade(&agent);
    thread::spawn(move || {
        let mut stream = stream;
        while let Some(agent) = writing.upgrade() {
            let output = agent.lock().unwrap().take_output();
            if output.is_empty() {
                thread::sleep(Duration::from_millis(2));
            } else if stream.write_all(&output).is_err() {
                return;
            }
        }
    });
    agent
}

/// Fetches `item` of the host's `offer` and waits for its bytes.
fn fetch(agent: &Connected, guest: &Shared, offer: u32, item: Item) -> Vec<u8> {
    let bytes = Bytes::default();
    let stream = agent
        .lock()
        .unwrap()
        .fetch(offer, item, Box::new(bytes.clone()))
        .unwrap();
    let outcome = wait(|| {
        guest
            .0
            .lock()
            .unwrap()
            .fetched
            .iter()
            .find(|f| f.0 == stream)
            .map(|&(_, outcome)| outcome)
    });
    assert_eq!(outcome, Outcome::Complete);
    bytes.0.lock().unwrap().clone()
}

fn wait<T>(mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..1000 {
        if let Some(value) = check() {
            return value;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out");
}

#[test]
fn folders_cross_the_view_each_way() {
    let root = std::env::temp_dir().join(format!("thufur-drag-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let source = root.join("Folder");
    fs::create_dir_all(source.join("inner")).unwrap();
    let big: Vec<u8> = (0..700_000u32).map(|n| (n * 7) as u8).collect();
    fs::write(source.join("inner/big.bin"), &big).unwrap();
    fs::write(source.join("note.txt"), b"note").unwrap();

    let (events, received) = mpsc::channel();
    let report: thufur_desktop::Report = Arc::new(move |event: Event| {
        if let Event::GuestDrag(token) = event {
            let _ = events.send(token);
        }
    });
    let held = Arc::downgrade(&report);
    let policy = Policy {
        drag: true,
        ..Policy::default()
    };
    let tools = Tools::start(&root.join("g.sock"), policy, Some(report)).unwrap();
    tools.serve_vmport(&root.join("v.sock")).unwrap();
    let guest = Shared::default();
    let agent = connect(&root.join("g.sock"), guest.clone());
    wait(|| tools.agent());
    let mut vmport = LocalStream::connect(root.join("v.sock")).unwrap();

    // The host's folder into the guest.
    let at = Position {
        head: 0,
        x: 10,
        y: 20,
    };
    tools.drag(DragEvent::Enter {
        paths: vec![source.clone()],
        position: at,
    });
    tools.drag(DragEvent::Drop);
    let offer = wait(|| guest.0.lock().unwrap().offers.first().map(|offer| offer.id));
    wait(|| (guest.0.lock().unwrap().drags.len() == 2).then_some(()));
    let listing = fetch(&agent, &guest, offer, Item::Tree);
    let entries = tree::decode(&listing).unwrap();
    let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "Folder",
            "Folder/inner",
            "Folder/inner/big.bin",
            "Folder/note.txt"
        ]
    );
    assert_eq!(fetch(&agent, &guest, offer, Item::File(2)), big);

    // The guest's folder out to the host, once the host asked.
    tools.drag(DragEvent::Query(at));
    let files = vec![
        Entry {
            path: "Out".into(),
            kind: Kind::Directory,
            size: 0,
            modified: None,
        },
        Entry {
            path: "Out/big.bin".into(),
            kind: Kind::File,
            size: big.len() as u64,
            modified: Some(1_700_000_000_000),
        },
    ];
    guest.0.lock().unwrap().files = vec![Vec::new(), big.clone()];
    let offer = agent
        .lock()
        .unwrap()
        .offer(Purpose::Drag, Vec::new(), Some(files))
        .unwrap()
        .unwrap();
    let entered = message::Drag {
        offer,
        head: 0,
        x: 0,
        y: 20,
    };
    agent.lock().unwrap().drag(Drag::Enter(entered));
    let token = received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(
        thufur_desktop::guest_items(token),
        Some(vec![("Out".into(), true)])
    );
    // The guest's drag ends as its button rises, before the host's
    // destination writes it.
    agent.lock().unwrap().drag(Drag::Leave);
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), None);
    let cancelled = root.join("Cancelled");
    let cancel = |_, _| true;
    assert!(thufur_desktop::write_guest_item(token, 0, &cancelled, &cancel).is_err());
    let destination = root.join("Out");
    let go_on = |_, _| false;
    thufur_desktop::write_guest_item(token, 0, &destination, &go_on).unwrap();
    assert_eq!(fs::read(destination.join("big.bin")).unwrap(), big);
    let mut left: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["Folder", "Out", "g.sock", "v.sock"]);

    let connected = Arc::downgrade(&agent);
    drop(agent);
    drop(tools);
    wait(|| (held.strong_count() == 0 && connected.strong_count() == 0).then_some(()));
    assert_eq!(vmport.read(&mut [0]).unwrap(), 0);
    assert!(!root.join("g.sock").exists() && !root.join("v.sock").exists());
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn changes_on_the_host_reach_the_guest() {
    let root = std::env::temp_dir().join(format!("thufur-share-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let share = root.join("Shared");
    fs::create_dir_all(share.join("inner")).unwrap();
    let policy = Policy {
        folders: true,
        ..Policy::default()
    };
    let tools = Tools::start(&root.join("g.sock"), policy, None).unwrap();
    tools.share(vec![folders::Item::new(&share, true).unwrap()]);
    let guest = Shared::default();
    let _agent = connect(&root.join("g.sock"), guest.clone());
    wait(|| tools.agent());

    let reported = |change: &dyn Fn(), folder: &str| {
        guest.0.lock().unwrap().changed.clear();
        wait(|| {
            // The watch may still be starting.
            change();
            let changed = guest.0.lock().unwrap().changed.clone();
            changed.iter().any(|path| path == folder).then_some(())
        });
    };
    reported(
        &|| fs::write(share.join("inner/a"), b"a").unwrap(),
        "Shared/inner",
    );
    fs::create_dir_all(share.join("new/deep")).unwrap();
    reported(
        &|| fs::write(share.join("new/deep/b"), b"b").unwrap(),
        "Shared/new/deep",
    );
    fs::rename(share.join("new"), share.join("moved")).unwrap();
    reported(
        &|| {
            let _ = fs::remove_file(share.join("moved/deep/b"));
        },
        "Shared/moved/deep",
    );
    drop(tools);
    fs::remove_dir_all(&root).unwrap();
}
