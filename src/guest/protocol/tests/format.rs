//! Frozen format 1 wire corpus (`tests/formats/1/guest-protocol.txt`):
//! first-release agents outlast host updates.
#[path = "../../../vmm/protocol/tests/support/corpus.rs"]
mod protocol;

use protocol::{Corpus, variant};
use thufur_guest_protocol::{
    StreamId,
    frame::Decoder,
    message::*,
    tree::{self, Entry, Kind},
};

fn window(id: u64, kind: WindowKind) -> Window {
    Window {
        id,
        head: 0,
        frame: Rect::default(),
        radius: 0,
        kind,
        owner: None,
        title: String::new(),
        maximized: false,
        minimized: false,
        resizable: false,
        topmost: false,
        focused: false,
        surface: None,
    }
}

fn windows() -> Vec<Window> {
    vec![
        Window {
            id: 0x1_0000_0042,
            head: 3,
            frame: Rect {
                x: -8,
                y: 40,
                width: 800,
                height: 600,
            },
            radius: 12,
            kind: WindowKind::Normal,
            owner: Some(0x1_0000_0041),
            title: "Notepad".into(),
            maximized: true,
            minimized: false,
            resizable: true,
            topmost: false,
            focused: true,
            surface: Some(9),
        },
        window(2, WindowKind::Popup),
        window(3, WindowKind::Menu),
        window(4, WindowKind::Tooltip),
        window(5, WindowKind::Overlay),
    ]
}

fn player(playback: Playback, repeat: Repeat) -> Player {
    Player {
        playback: Some(playback),
        repeat: Some(repeat),
        ..Player::default()
    }
}

fn messages() -> Vec<Message> {
    let position = Position {
        head: 2,
        x: 640,
        y: 12,
    };
    let applications = vec![
        Application {
            id: 3,
            name: "Paint".into(),
        },
        Application {
            id: 4,
            name: "Edge".into(),
        },
    ];
    let mut all = vec![
        Message::Hello(Hello {
            major: 1,
            name: "Windows".into(),
            version: "0.1.0".into(),
            capabilities: vec![
                Capability {
                    feature: Feature::CLIPBOARD,
                    version: 2,
                },
                Capability {
                    feature: Feature::TRAY,
                    version: 3,
                },
            ],
        }),
        Message::Allowed(vec![Capability {
            feature: Feature::FOLDERS,
            version: 4,
        }]),
        Message::Unsupported(0x1234),
        Message::ProtocolError("a second Hello".into()),
        Message::Credit {
            stream: StreamId(5),
            bytes: 131_072,
        },
        Message::Cancel(StreamId(7)),
        Message::Offer(Offer {
            id: 7,
            purpose: Purpose::Clipboard,
            representations: vec![
                Representation {
                    media_type: TEXT.into(),
                    size: Some(5),
                },
                Representation {
                    media_type: PNG.into(),
                    size: None,
                },
            ],
            tree: None,
        }),
        Message::Offer(Offer {
            id: 8,
            purpose: Purpose::Drag,
            representations: Vec::new(),
            tree: Some(Tree {
                entries: 3,
                bytes: 1 << 40,
            }),
        }),
        Message::Offer(Offer {
            id: 9,
            purpose: Purpose::Artwork,
            representations: vec![Representation {
                media_type: "image/jpeg".into(),
                size: Some(70_000),
            }],
            tree: None,
        }),
        Message::Fetch(Fetch {
            stream: StreamId(10),
            offer: 7,
            item: Item::Representation(1),
        }),
        Message::Fetch(Fetch {
            stream: StreamId(12),
            offer: 8,
            item: Item::Tree,
        }),
        Message::Fetch(Fetch {
            stream: StreamId(14),
            offer: 8,
            item: Item::File(2),
        }),
        Message::DragEnter(Drag {
            offer: 8,
            head: 1,
            x: 10,
            y: 20,
        }),
        Message::DragMove(position),
        Message::DragDrop,
        Message::DragLeave,
        Message::DragQuery(Position {
            head: 0,
            x: 1919,
            y: 3,
        }),
        Message::Share(vec![
            Shared {
                name: "Projects".into(),
                directory: true,
                writable: false,
            },
            Shared {
                name: "notes.txt".into(),
                directory: false,
                writable: true,
            },
        ]),
        Message::Changed(vec![String::new(), "Projects/src".into()]),
        Message::FolderRead(FolderRead {
            stream: StreamId(15),
            path: "Projects/a.txt".into(),
            range: Some((4096, 512)),
        }),
        Message::FolderWrite(FolderWrite {
            id: 21,
            stream: StreamId(17),
            path: "Projects/b.txt".into(),
            size: 9,
            modified: Some(1_700_000_000_123),
            base: Some(1_600_000_000_456),
        }),
        Message::FolderChange {
            id: 22,
            change: FolderChange::MakeDirectory("Projects/new".into()),
        },
        Message::FolderChange {
            id: 23,
            change: FolderChange::Rename {
                from: "Projects/old".into(),
                to: "Projects/moved".into(),
            },
        },
        Message::FolderChange {
            id: 24,
            change: FolderChange::Delete("Projects/gone".into()),
        },
        Message::FolderChange {
            id: 26,
            change: FolderChange::Replace {
                from: "Projects/.a.tmp".into(),
                to: "Projects/a.txt".into(),
            },
        },
        Message::FolderAnswer {
            id: 21,
            answer: FolderAnswer::Done(Some(1_700_000_000_789)),
        },
        Message::FolderAnswer {
            id: 25,
            answer: FolderAnswer::Conflict("Projects/b (Guest conflict).txt".into()),
        },
        Message::Media(Some(Player {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            playback: Some(Playback::Playing),
            rate: Some(1250),
            shuffle: Some(true),
            repeat: Some(Repeat::One),
            commands: commands::PLAY | commands::SEEK,
            duration_us: Some(215_000_000),
            position_us: Some((61_000_000, 35_000)),
            artwork: Some(9),
        })),
        Message::Media(Some(player(Playback::Paused, Repeat::Off))),
        Message::Media(Some(player(Playback::Stopped, Repeat::All))),
        Message::Media(None),
        Message::MediaCommand(MediaCommand::Seek(30_000_000)),
        Message::MediaCommand(MediaCommand::Shuffle(true)),
        Message::MediaCommand(MediaCommand::Repeat(Repeat::All)),
        Message::Seamless(true),
        Message::Windows(Some(windows())),
        Message::Windows(None),
        Message::WindowControl {
            id: 0x1_0000_0042,
            control: WindowControl::Frame(Rect {
                x: -3,
                y: 5,
                width: 7,
                height: 11,
            }),
        },
        Message::PointerHeld(Some(Hold {
            head: 1,
            frame: Rect {
                x: 100,
                y: -200,
                width: 300,
                height: 400,
            },
        })),
        Message::PointerHeld(None),
        Message::PointerPosition(position),
        Message::Applications(applications.clone()),
        Message::ApplicationIcon {
            id: 3,
            png: vec![0x89, b'P', b'N', b'G'],
        },
        Message::Launch(4),
        Message::Power(Power::Off),
        Message::Power(Power::Restart),
        Message::FirmwareRestart(FirmwareSetting::SecureBoot(true)),
        Message::FirmwareRestart(FirmwareSetting::ThufurDisplay { secure_boot: false }),
        Message::WindowIcon {
            id: 0x1_0000_0042,
            png: vec![0x89, b'P', b'N', b'G', 1],
        },
        Message::TrayIcons(vec![TrayIcon {
            id: 6,
            tip: "Steam\nOnline".into(),
            promoted: true,
        }]),
        Message::TrayImage {
            id: 6,
            png: vec![0x89, b'P', b'N', b'G', 2],
        },
        Message::TrayDismiss,
        Message::Notification {
            id: 7,
            content: Some(Notification {
                title: "Subject".into(),
                body: "Hello".into(),
            }),
        },
        Message::Notification {
            id: 7,
            content: None,
        },
        Message::Query {
            id: 30,
            query: Query::Capture(0x1_0000_0042),
        },
        Message::Answer {
            id: 31,
            answer: Answer::Windows(Some(vec![window(7, WindowKind::Normal)])),
        },
        Message::Answer {
            id: 32,
            answer: Answer::Applications(applications),
        },
        Message::Answer {
            id: 33,
            answer: Answer::Captured(Some(8)),
        },
        Message::Network(Network {
            host_name: "DESKTOP-1".into(),
            addresses: vec!["192.168.64.5".into(), "fd00::5".into()],
        }),
        Message::Run {
            id: 40,
            run: Run {
                program: "uname".into(),
                arguments: vec!["-a".into(), "-r".into()],
                directory: Some("/tmp".into()),
                output: StreamId(20),
                errors: StreamId(22),
            },
        },
        Message::Exited {
            id: 40,
            exit: Exit::Code(-2),
        },
        Message::Exited {
            id: 41,
            exit: Exit::Signal(9),
        },
        Message::Exited {
            id: 42,
            exit: Exit::Failed("not found".into()),
        },
        Message::Kill(43),
        Message::PutFile {
            id: 44,
            put: PutFile {
                path: "notes/a.txt".into(),
                size: 5,
                stream: StreamId(24),
            },
        },
        Message::GetFile {
            id: 45,
            get: GetFile {
                path: "/etc/os-release".into(),
                stream: StreamId(26),
            },
        },
        Message::Filed {
            id: 45,
            result: FileResult::Done(301),
        },
        Message::Filed {
            id: 46,
            result: FileResult::Failed("denied".into()),
        },
    ];
    for outcome in [
        Outcome::Complete,
        Outcome::Cancelled,
        Outcome::Failed,
        Outcome::Unavailable,
    ] {
        all.push(Message::Close {
            stream: StreamId(3),
            outcome,
        });
    }
    for answer in [
        FolderAnswer::NotFound,
        FolderAnswer::Exists,
        FolderAnswer::ReadOnly,
        FolderAnswer::Failed,
    ] {
        all.push(Message::FolderAnswer { id: 26, answer });
    }
    for command in [
        MediaCommand::Play,
        MediaCommand::Pause,
        MediaCommand::Toggle,
        MediaCommand::Stop,
        MediaCommand::Next,
        MediaCommand::Previous,
    ] {
        all.push(Message::MediaCommand(command));
    }
    for control in [
        WindowControl::Activate,
        WindowControl::Minimize,
        WindowControl::Close,
    ] {
        all.push(Message::WindowControl { id: 5, control });
    }
    for shape in [
        PointerShape::Arrow,
        PointerShape::Text,
        PointerShape::Hand,
        PointerShape::Cross,
        PointerShape::Wait,
        PointerShape::NotAllowed,
        PointerShape::Move,
        PointerShape::ResizeVertical,
        PointerShape::ResizeHorizontal,
        PointerShape::ResizeDown,
        PointerShape::ResizeUp,
        PointerShape::Hidden,
    ] {
        all.push(Message::Pointer(shape));
    }
    for click in [TrayClick::Left, TrayClick::Right, TrayClick::Double] {
        all.push(Message::TrayClick {
            id: 6,
            click,
            at: position,
        });
    }
    for query in [Query::Windows, Query::Applications, Query::EndCapture] {
        all.push(Message::Query { id: 34, query });
    }
    all
}

fn listing() -> Vec<Entry> {
    vec![
        Entry {
            path: "Out".into(),
            kind: Kind::Directory,
            size: 0,
            modified: Some(1_700_000_000_000),
        },
        Entry {
            path: "Out/big.bin".into(),
            kind: Kind::File,
            size: 700_000,
            modified: None,
        },
    ]
}

fn kind(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[8], bytes[9]])
}

#[test]
fn the_format_1_guest_protocol_keeps_its_bytes() {
    let mut corpus = Corpus::default();
    let mut kinds = Vec::new();
    for message in messages() {
        let mut bytes = Vec::new();
        message.encode(&mut bytes).unwrap();
        kinds.push(kind(&bytes));
        let label = variant(&message);
        corpus.message(&label.clone(), &bytes, move |bytes| {
            let mut decoder = Decoder::default();
            decoder.push(bytes);
            let frame = decoder.next_frame().unwrap().unwrap();
            assert_eq!(frame.stream, StreamId::CONTROL);
            assert_eq!(decoder.pending(), 0);
            let decoded = Message::decode(&frame.payload);
            assert_eq!(decoded, Ok(Decoded::Message(message.clone())), "{label}");
        });
    }
    for known in 0..=u16::MAX {
        let decoded = Message::decode(&known.to_le_bytes());
        if !matches!(decoded, Ok(Decoded::Unknown(_))) {
            assert!(
                kinds.contains(&known),
                "kind {known} has no message in the corpus: add one"
            );
        }
    }
    let entries = listing();
    corpus.message("Listing", &tree::encode(&entries).unwrap(), move |bytes| {
        assert_eq!(tree::decode(bytes).unwrap(), entries);
    });
    corpus.variants::<Purpose>("Purpose");
    corpus.variants::<Item>("Item");
    corpus.variants::<Outcome>("Outcome");
    corpus.variants::<Exit>("Exit");
    corpus.variants::<FileResult>("FileResult");
    corpus.variants::<FolderChange>("FolderChange");
    corpus.variants::<FolderAnswer>("FolderAnswer");
    corpus.variants::<Playback>("Playback");
    corpus.variants::<Repeat>("Repeat");
    corpus.variants::<MediaCommand>("MediaCommand");
    corpus.variants::<Power>("Power");
    corpus.variants::<FirmwareSetting>("FirmwareSetting");
    corpus.variants::<WindowKind>("WindowKind");
    corpus.variants::<WindowControl>("WindowControl");
    corpus.variants::<TrayClick>("TrayClick");
    corpus.variants::<Query>("Query");
    corpus.variants::<Answer>("Answer");
    corpus.variants::<PointerShape>("PointerShape");
    corpus.variants::<Kind>("Kind");
    corpus.verify("guest-protocol.txt");
}
