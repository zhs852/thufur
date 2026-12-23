//! The control protocol's format 1 bytes, in
//! `tests/formats/1/control-protocol.txt`. `Start` carries the whole machine
//! and grows most, so its first machine sets every field.
#[path = "support/corpus.rs"]
mod protocol;

use protocol::{Corpus, variant, variants};
use serde::{Serialize, de::DeserializeOwned};
use std::fmt::Debug;
use thufur_vmm_protocol::*;

fn framed<T: Serialize>(message: &T) -> Vec<u8> {
    let mut bytes = Vec::new();
    send(&mut bytes, message).unwrap();
    bytes
}

/// A value's place among its enum's variants on the wire.
fn index<T: Serialize>(value: &T) -> u8 {
    postcard::to_stdvec(value).unwrap()[0]
}

fn path(text: &str) -> std::path::PathBuf {
    text.into()
}

fn arm64(identity: Identity, secure_boot: bool) -> Start {
    Start {
        machine: Machine {
            guest: Guest::Windows,
            platform: Platform::Arm64 {
                secure_boot,
                identity,
            },
            cpus: 6,
            memory_mib: 8192,
            firmware: Firmware {
                code: path("/r/uefi-code.fd"),
                variables: Some(path("/b/vars.fd")),
            },
            disks: vec![path("/b/Disks/A.qcow2"), path("/b/Disks/B.img")],
            removable: Some(Some(path("/b/Answer.img"))),
            optical: Some(path("/b/Setup.iso")),
            floppy: Some(Floppy {
                drive: FloppyDrive::Hd35,
                image: Some(path("/b/Floppy.img")),
            }),
            boot: vec![Boot::Optical, Boot::Disk(1), Boot::Floppy],
            zone: -25_200,
            processor: Processor {
                name: "Apple M4".into(),
                mhz: 4_400,
            },
            tpm: Some(path("/b/tpm")),
            battery: Some(Battery {
                present: true,
                online: false,
                charging: true,
                critical: false,
                percent: 87,
            }),
            devices: vec![
                Device::Display(Display {
                    graphics_memory_mib: 1024,
                    backend: path("/a/metal.dylib"),
                    auto_resize: true,
                    service: Some("display.service".into()),
                }),
                Device::Network(
                    NetworkModel::Vmxnet3,
                    Network {
                        mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
                        backend: NetworkBackend::User {
                            forwards: vec![
                                Forward {
                                    protocol: Protocol::Tcp,
                                    host: 2222,
                                    guest: 22,
                                },
                                Forward {
                                    protocol: Protocol::Udp,
                                    host: 5353,
                                    guest: 53,
                                },
                            ],
                        },
                        capture: Some(path("/t/a.pcap")),
                    },
                ),
                Device::Network(
                    NetworkModel::Rtl8139,
                    Network {
                        mac: [0x52, 0x54, 0x00, 0xab, 0xcd, 0xef],
                        backend: NetworkBackend::Bridge {
                            socket: path("/t/bridge"),
                            peer: path("/t/peer"),
                            mac: [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
                        },
                        capture: None,
                    },
                ),
                Device::Sound(SoundModel::Hda, Sound { input: true }),
            ],
            tools: Some(path("/r/g")),
            vmport: Some(Vmport {
                session: Some(path("/r/v")),
            }),
            boot_device: Some("Partition 2".into()),
            serial: true,
            kernel: Some(Kernel {
                image: path("/k/Image"),
                initrd: Some(path("/k/initrd")),
                cmdline: "console=ttyAMA0".into(),
            }),
        },
        restore: Some(path("/b/State/run.vmstate")),
    }
}

/// A machine of another board, each of its fields its own.
fn other(guest: Guest, platform: Platform, drive: FloppyDrive) -> Start {
    Start {
        machine: Machine {
            guest,
            platform,
            cpus: 1,
            memory_mib: 64,
            firmware: Firmware {
                code: path("/r/bios.bin"),
                variables: None,
            },
            disks: Vec::new(),
            removable: Some(None),
            optical: None,
            floppy: Some(Floppy { drive, image: None }),
            boot: vec![Boot::Floppy],
            zone: 3_600,
            processor: Processor::default(),
            tpm: None,
            battery: None,
            devices: vec![
                Device::Network(
                    NetworkModel::Pcnet,
                    Network {
                        mac: [0x52, 0x54, 0x00, 0x01, 0x02, 0x03],
                        backend: NetworkBackend::User {
                            forwards: Vec::new(),
                        },
                        capture: None,
                    },
                ),
                Device::Sound(SoundModel::Ac97, Sound { input: false }),
                Device::Sound(SoundModel::Es1371, Sound { input: true }),
            ],
            tools: None,
            vmport: Some(Vmport { session: None }),
            boot_device: None,
            serial: false,
            kernel: None,
        },
        restore: None,
    }
}

fn starts() -> Vec<(&'static str, Start)> {
    vec![
        ("Start.arm64", arm64(Identity::Vmware, true)),
        ("Start.arm64-thufur", arm64(Identity::Thufur, false)),
        (
            "Start.q35",
            other(
                Guest::Other,
                Platform::Pc {
                    chipset: Chipset::Q35,
                    cpu: X86Cpu::X86_64,
                    firmware: X86Firmware::Ovmf { secure_boot: true },
                    gdb: Some("tcp:127.0.0.1:1234".into()),
                },
                FloppyDrive::Ed35,
            ),
        ),
        (
            "Start.i440fx",
            other(
                Guest::BlackBerry10,
                Platform::Pc {
                    chipset: Chipset::I440fx,
                    cpu: X86Cpu::P6,
                    firmware: X86Firmware::SeaBios,
                    gdb: None,
                },
                FloppyDrive::Dd525,
            ),
        ),
        (
            "Start.flat",
            other(
                Guest::Other,
                Platform::Flat {
                    gdb: Some("unix:/t/gdb".into()),
                },
                FloppyDrive::Hd525,
            ),
        ),
        ("Start.linux", linux()),
        ("Start.windows-native", windows_native()),
    ]
}

fn q35() -> Platform {
    Platform::Pc {
        chipset: Chipset::Q35,
        cpu: X86Cpu::X86_64,
        firmware: X86Firmware::Ovmf { secure_boot: false },
        gdb: None,
    }
}

fn windows_native() -> Start {
    let mut start = other(Guest::Windows, q35(), FloppyDrive::Hd35);
    start.machine.devices = vec![Device::NativeDisplay(Display {
        graphics_memory_mib: 512,
        backend: path("/r/display.so"),
        auto_resize: true,
        service: None,
    })];
    start
}

/// A Linux machine, which mounts the shared folder's device.
fn linux() -> Start {
    let mut start = other(Guest::Other, q35(), FloppyDrive::Hd35);
    let folder = SharedFolder {
        session: Some(path("/r/f")),
    };
    start.machine.devices.push(Device::SharedFolder(folder));
    start
}

fn requests() -> Vec<Request> {
    vec![
        Request::PowerButton,
        Request::Pause,
        Request::Resume,
        Request::Reset,
        Request::Quit,
        Request::Save(path("/b/State/run.vmstate")),
        Request::Snapshot {
            name: "before".into(),
            state: path("/b/Snapshots/before.vmstate"),
        },
        Request::Key {
            usage: 0x04,
            down: true,
        },
        Request::Pointer {
            x: 16_000,
            y: 32_767,
            buttons: 0b101,
        },
        Request::Motion {
            dx: -300,
            dy: 70_000,
            buttons: 0b010,
        },
        Request::Scroll {
            vertical: -3,
            horizontal: 2,
        },
        Request::Battery(Battery {
            present: true,
            online: true,
            charging: false,
            critical: true,
            percent: 4,
        }),
        Request::Screenshot {
            path: path("/t/shot.png"),
            head: 2,
        },
        Request::Optical(Some(path("/b/Other.iso"))),
        Request::Floppy(None),
        Request::UsbAttach {
            id: 0x1_0000_0007,
            accessory: vec![0xde, 0xad, 0xbe, 0xef],
        },
        Request::UsbDetach(0x1_0000_0007),
        Request::Viewport {
            head: 1,
            width: 2560,
            height: 1600,
            refresh_mhz: 120_000,
        },
        Request::HostPointer(true),
        Request::DesktopPaced(false),
        Request::NetworkCable(true),
        Request::Reclaim(Some(6 << 30)),
        Request::Wheel {
            vertical: -300,
            horizontal: 7,
        },
        Request::SnapshotDisks {
            name: "after".into(),
            copies: vec![(path("/b/vars.fd"), path("/b/Snapshots/vars.fd"))],
        },
    ]
}

fn events() -> Vec<Event> {
    let report = |source, severity, count| {
        Event::Report(Report {
            source,
            severity,
            message: "Command batch failed".into(),
            detail: Some("draw 7\nshader 3".into()),
            count,
        })
    };
    vec![
        Event::Done {
            id: 300,
            result: Ok(()),
        },
        Event::Done {
            id: 301,
            result: Err(STOPPED.into()),
        },
        Event::Running,
        Event::Paused,
        Event::Reset,
        Event::NativeDisplay(true),
        Event::AbsolutePointer(false),
        Event::OpticalEjected,
        Event::RemovableEjected,
        Event::UsbRemoved(0x1_0000_0008),
        Event::Notice("Insert the next disc.".into()),
        report(Source::Vmm, Severity::Warning, 1),
        report(Source::Graphics, Severity::Error, 2),
        report(Source::Backend, Severity::Error, 3),
        Event::Exited(Exit::PowerOff),
        Event::Exited(Exit::Quit),
        Event::Exited(Exit::Failed("no firmware".into())),
        Event::Asleep(true),
    ]
}

fn relays() -> Vec<Relay> {
    vec![
        Relay::Opened {
            channel: 3,
            commands: true,
        },
        Relay::Closed { channel: 4 },
        Relay::Request {
            channel: 5,
            text: b"info-get guestinfo.ip".to_vec(),
        },
        Relay::Result {
            channel: 6,
            text: b"OK ".to_vec(),
        },
        Relay::Reply {
            channel: 7,
            text: b"1 10.0.2.15".to_vec(),
        },
        Relay::Command {
            channel: 8,
            text: b"reset".to_vec(),
        },
    ]
}

fn file_requests() -> Vec<FileRequest> {
    let at = |text: &str| text.to_owned();
    vec![
        FileRequest::Stat(at("Shared/a.txt")),
        FileRequest::List {
            path: at("Shared"),
            from: 1024,
        },
        FileRequest::Read {
            path: at("Shared/a.txt"),
            offset: 1 << 33,
            length: 4096,
        },
        FileRequest::Write {
            path: at("Shared/a.txt"),
            offset: 7,
            bytes: b"guest".to_vec(),
        },
        FileRequest::Create {
            path: at("Shared/b"),
            exclusive: true,
        },
        FileRequest::Resize {
            path: at("Shared/b"),
            size: 3 << 30,
        },
        FileRequest::Touch {
            path: at("Shared/b"),
            modified: 1_765_000_000_123_456_789,
        },
        FileRequest::MakeDirectory(at("Shared/d")),
        FileRequest::Remove(at("Shared/b")),
        FileRequest::RemoveDirectory(at("Shared/d")),
        FileRequest::Rename {
            from: at("Shared/a.txt"),
            to: at("Shared/c.txt"),
            replace: true,
        },
        FileRequest::Usage(at("Shared")),
        FileRequest::Sync(at("Shared/c.txt")),
    ]
}

fn file_replies() -> Vec<Result<FileReply, FileError>> {
    let entry = FileEntry {
        name: "a.txt".into(),
        directory: false,
        size: 5,
        modified: 1_765_000_000_000_000_001,
        mode: 0o644,
    };
    vec![
        Ok(FileReply::Done),
        Ok(FileReply::Entry(entry.clone())),
        Ok(FileReply::Entries {
            entries: vec![entry],
            more: true,
        }),
        Ok(FileReply::Bytes(b"host".to_vec())),
        Ok(FileReply::Usage(FileUsage {
            blocks: 1 << 28,
            free: 1 << 20,
            available: 1 << 19,
            block_size: 4096,
        })),
        Err(FileError::NotEmpty),
    ]
}

/// Every variant of `T` appears among `values`.
fn covers<T: Serialize + DeserializeOwned + Debug>(values: &[T]) {
    for (place, name) in variants::<T>().iter().enumerate() {
        assert!(
            values
                .iter()
                .any(|value| usize::from(index(value)) == place),
            "{name} has no message in the corpus: add one",
        );
    }
}

/// Adds `value` as a framed message under `label`.
fn add<T>(corpus: &mut Corpus, label: &str, value: T)
where
    T: Serialize + DeserializeOwned + Debug + PartialEq + 'static,
{
    let named = label.to_owned();
    corpus.message(label, &framed(&value), move |bytes| {
        let decoded: T = receive(bytes).unwrap().unwrap();
        assert_eq!(decoded, value, "{named} decodes to another value");
    });
}

#[test]
fn the_format_1_control_protocol_keeps_its_bytes() {
    let (requests, events, relays) = (requests(), events(), relays());
    covers(&requests);
    covers(&events);
    covers(&relays);
    let (file_requests, file_replies) = (file_requests(), file_replies());
    covers(&file_requests);
    let replies: Vec<FileReply> = file_replies.iter().flatten().cloned().collect();
    covers(&replies);

    let mut corpus = Corpus::default();
    add(&mut corpus, "Version", VERSION);
    for (label, start) in starts() {
        add(&mut corpus, label, start);
    }
    for (id, request) in (1..).zip(requests) {
        let label = format!("Request.{}", variant(&request));
        let envelope = Envelope {
            id: id * 1_000_003,
            request,
        };
        add(&mut corpus, &label, envelope);
    }
    for event in events {
        add(&mut corpus, &format!("Event.{}", variant(&event)), event);
    }
    for relay in relays {
        add(&mut corpus, &format!("Relay.{}", variant(&relay)), relay);
    }
    for (id, request) in (1..).zip(file_requests) {
        let label = format!("FileRelay.Request.{}", variant(&request));
        add(&mut corpus, &label, FileRelay::Request { id, request });
    }
    for (id, answer) in (1..).zip(file_replies) {
        let label = match &answer {
            Ok(reply) => format!("FileRelay.Answer.{}", variant(reply)),
            Err(_) => "FileRelay.Answer.Err".to_owned(),
        };
        add(&mut corpus, &label, FileRelay::Answer { id, answer });
    }
    corpus.variants::<Request>("Request");
    corpus.variants::<Event>("Event");
    corpus.variants::<Exit>("Exit");
    corpus.variants::<Relay>("Relay");
    corpus.variants::<Source>("Source");
    corpus.variants::<Severity>("Severity");
    corpus.variants::<Guest>("Guest");
    corpus.variants::<Platform>("Platform");
    corpus.variants::<Identity>("Identity");
    corpus.variants::<Chipset>("Chipset");
    corpus.variants::<X86Cpu>("X86Cpu");
    corpus.variants::<X86Firmware>("X86Firmware");
    corpus.variants::<FloppyDrive>("FloppyDrive");
    corpus.variants::<Boot>("Boot");
    corpus.variants::<Device>("Device");
    corpus.variants::<NetworkModel>("NetworkModel");
    corpus.variants::<SoundModel>("SoundModel");
    corpus.variants::<NetworkBackend>("NetworkBackend");
    corpus.variants::<Protocol>("Protocol");
    corpus.variants::<FileRelay>("FileRelay");
    corpus.variants::<FileRequest>("FileRequest");
    corpus.variants::<FileReply>("FileReply");
    corpus.variants::<FileError>("FileError");
    corpus.verify("control-protocol.txt");
}
