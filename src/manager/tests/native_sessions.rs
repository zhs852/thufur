mod common;
use common::{resources, test_directory};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use thufur_manager::{
    MachineView, Manager, Request, UsbAccessory,
    agents::Agents,
    config::{Architecture, Chipset, Config, Firmware, Guest, PortMapping, Protocol},
    session::Status,
    storage::{DiskEntry, DiskSource, ImageSource},
};
use uuid::Uuid;

/// A manager over a fresh library.
fn open_manager() -> (PathBuf, std::sync::Arc<Manager>) {
    let library = test_directory();
    let manager = Manager::open(&library, resources()).unwrap();
    (library, manager)
}

fn session_config(name: &str, chipset: Chipset) -> Config {
    let mut config = Config::preset(Guest::Windows).unwrap();
    config.name = name.into();
    config.hardware.chipset = chipset;
    (config.hardware.architecture, config.boot.firmware) = match chipset {
        Chipset::Virt => (Architecture::Aarch64, Firmware::Uefi),
        Chipset::I440fx | Chipset::Q35 => (Architecture::X86, Firmware::Bios),
    };
    // Restore touches all guest RAM, even when only the firmware has run.
    config.hardware.memory = config.limits().unwrap().0;
    config.audio.enabled = false;
    // These machines run on their own, without anyone at the keyboard, so
    // they do not pause themselves while the test watches them.
    config.power.pause_after_idle_minutes = Some(0);
    config
}

fn create(manager: &Manager, config: Config) -> Uuid {
    let result = manager
        .request(Request::Create {
            setup: None,
            floppies: Vec::new(),
            disks: vec![DiskEntry {
                name: "Disks/Disk.qcow2".into(),
                disk: Some(DiskSource::New { size_mib: 1 << 10 }),
            }],
            config,
            images: Vec::new(),
        })
        .unwrap();
    serde_json::from_value(result["id"].clone()).unwrap()
}

fn view(manager: &Manager, id: Uuid) -> MachineView {
    manager
        .views()
        .into_iter()
        .find(|view| view.machine.config.id == id)
        .unwrap()
}

fn wait_until(
    manager: &Manager,
    id: Uuid,
    timeout: Duration,
    ready: impl Fn(&MachineView) -> bool,
) -> MachineView {
    let deadline = Instant::now() + timeout;
    loop {
        let view = view(manager, id);
        assert!(view.state.error.is_none(), "{:?}", view.state.error);
        if ready(&view) {
            return view;
        }
        assert!(
            Instant::now() < deadline,
            "Timed out waiting for {id}, status {:?}",
            view.state.status
        );
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait(manager: &Manager, id: Uuid, status: Status) -> MachineView {
    wait_until(manager, id, Duration::from_secs(20), |view| {
        view.state.status == status
    })
}

fn save_and_restore(manager: &Manager, id: Uuid, display: bool) {
    manager.request(Request::SaveState { id }).unwrap();
    let saved = wait_until(manager, id, Duration::from_secs(60), |view| {
        view.state.save_ready
    });
    let package = saved.machine.path;
    assert_eq!(package.join("State/preview.pending.png").is_file(), display);
    let generation = saved.state.save_generation;
    manager
        .request(Request::CommitState { id, generation })
        .unwrap();
    wait(manager, id, Status::Saved);
    manager.request(Request::Restore { id }).unwrap();
    wait(manager, id, Status::Running);
    assert!(!package.join("State/run.vmstate").exists());
    manager.request(Request::ForceStop { id }).unwrap();
    wait(manager, id, Status::Stopped);
}

/// Returns the stopped machine to its snapshot "Running" and starts it.
fn restore_snapshot(manager: &Manager, id: Uuid) {
    let snapshots = || manager.request(Request::Snapshots { id }).unwrap();
    let taken = snapshots();
    assert_eq!(taken[0]["name"], "Running");
    assert!(PathBuf::from(taken[0]["preview"].as_str().unwrap()).is_file());
    let snapshot = serde_json::from_value(taken[0]["id"].clone()).unwrap();

    let machine = view(manager, id).machine;
    let mut config = machine.config.clone();
    config.hardware.memory += 256;
    let update = |disk| {
        manager.request(Request::Update {
            config: config.clone(),
            images: Vec::new(),
            floppies: Vec::new(),
            disks: vec![DiskEntry {
                name: "Disks/Disk.qcow2".into(),
                disk,
            }],
        })
    };
    let refused = update(Some(DiskSource::New { size_mib: 1 << 10 })).unwrap_err();
    assert!(refused.contains("“Running”"), "{refused}");
    update(Some(DiskSource::Resize { size_mib: 2 << 10 })).unwrap();

    let name = "--Before".into();
    let created = manager
        .request(Request::CreateSnapshot { id, name })
        .unwrap();
    manager
        .request(Request::RestoreSnapshot { id, snapshot })
        .unwrap();
    let restored = view(manager, id).machine.config;
    assert_eq!(restored.hardware.memory, machine.config.hardware.memory);
    assert_eq!(snapshots()[0]["name"], "--Before");
    assert_eq!(snapshots()[0]["id"], created["id"]);
    manager.request(Request::Start { id }).unwrap();
    wait(manager, id, Status::Running);

    // Deleted while the machine runs, it leaves the disks at the next start.
    manager
        .request(Request::DeleteSnapshot { id, snapshot })
        .unwrap();
    assert_eq!(snapshots().as_array().unwrap().len(), 1);
    manager.request(Request::ForceStop { id }).unwrap();
    wait(manager, id, Status::Stopped);
    manager.request(Request::Start { id }).unwrap();
    wait(manager, id, Status::Running);
    assert!(!thufur_config::snapshot::pending(&machine.path).unwrap());
    manager.request(Request::ForceStop { id }).unwrap();
    wait(manager, id, Status::Stopped);
}

#[test]
#[ignore = "requires make build-macos-cli"]
fn two_native_sessions_run_and_save_independently() {
    let (library, manager) = open_manager();
    let mut ids = Vec::new();
    for index in 0..2 {
        let mut config = session_config(&format!("Native test {index}"), Chipset::Q35);
        config.graphics.enabled = index == 0;
        config.network.enabled = true;
        config.network.port_mappings = vec![PortMapping {
            protocol: Protocol::Tcp,
            host_port: std::net::TcpListener::bind(("127.0.0.1", 0))
                .unwrap()
                .local_addr()
                .unwrap()
                .port(),
            guest_port: 80,
        }];
        ids.push(create(&manager, config));
    }
    for &id in &ids {
        manager.request(Request::Start { id }).unwrap();
    }
    for &id in &ids {
        wait(&manager, id, Status::Running);
    }
    let views = manager.views();
    assert_ne!(views[0].state.pid, views[1].state.pid);
    assert_ne!(
        views[0].state.ports[0].host_port,
        views[1].state.ports[0].host_port
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let frame = loop {
        if let Some(frame) = manager.frame(ids[0], 0) {
            break frame;
        }
        assert!(
            Instant::now() < deadline,
            "Native display produced no frame"
        );
        thread::sleep(Duration::from_millis(25));
    };
    let head = &frame.frames[0];
    assert!(head.width() > 0 && head.height() > 0);
    assert_eq!(
        head.pixels().len(),
        (head.stride() * head.height()) as usize
    );
    manager.request(Request::SaveState { id: ids[0] }).unwrap();
    wait(&manager, ids[0], Status::Saving);
    let saved = wait_until(&manager, ids[0], Duration::from_secs(20), |view| {
        view.state.save_ready
    });
    manager
        .request(Request::CancelState {
            id: ids[0],
            generation: saved.state.save_generation,
            error: String::new(),
        })
        .unwrap();
    wait(&manager, ids[0], Status::Running);
    manager.request(Request::ForceStop { id: ids[0] }).unwrap();
    wait(&manager, ids[0], Status::Stopped);
    wait(&manager, ids[1], Status::Running);
    drop(frame);
    manager.request(Request::Start { id: ids[0] }).unwrap();
    wait(&manager, ids[0], Status::Running);
    for &id in &ids {
        manager.request(Request::ForceStop { id }).unwrap();
        wait(&manager, id, Status::Stopped);
    }
    manager.shutdown();
    drop(manager);
    fs::remove_dir_all(library).unwrap();
}

#[test]
#[ignore = "requires make build-macos-cli"]
fn guest_power_off_stops_a_q35_session() {
    let directory = test_directory();
    fs::create_dir_all(&directory).unwrap();
    let source = directory.join("poweroff.raw");
    let mut disk = vec![0u8; 1024 * 1024];
    // SeaBIOS real mode: wait about two seconds, then write S5 to PM1a.
    let code = [
        0xfa, 0x31, 0xc0, 0x8e, 0xd0, 0xbc, 0x00, 0x7c, 0xfb, 0xb4, 0x86, 0xb9, 0x20, 0x00, 0xba,
        0x00, 0x00, 0xcd, 0x15, 0xb8, 0x00, 0x20, 0xba, 0x04, 0x06, 0xef, 0xf4, 0xeb, 0xfd,
    ];
    disk[..code.len()].copy_from_slice(&code);
    disk[510..512].copy_from_slice(&[0x55, 0xaa]);
    fs::write(&source, &disk).unwrap();
    let floppy = directory.join("Blank.img");
    fs::write(&floppy, vec![0; 1_474_560]).unwrap();
    let manager = Manager::open(&directory.join("Machines"), resources()).unwrap();
    let mut config = session_config("Power-off test", Chipset::Q35);
    config.storage.media.push("Floppies/Blank.img".into());
    let created = manager
        .request(Request::Create {
            setup: None,
            floppies: vec![ImageSource {
                name: "Blank.img".into(),
                path: Some(floppy.clone()),
            }],
            disks: vec![DiskEntry {
                name: "Disks/Disk.qcow2".into(),
                disk: Some(DiskSource::Import {
                    path: source.clone(),
                }),
            }],
            config,
            images: Vec::new(),
        })
        .unwrap();
    let id = serde_json::from_value(created["id"].clone()).unwrap();
    manager.request(Request::Start { id }).unwrap();
    wait(&manager, id, Status::Running);
    // A window taking focus is no error on a machine without Thufur Tools.
    manager
        .request(Request::Focus { id, focused: true })
        .unwrap();
    // The floppy drive, below the optical drive, holds the machine's floppy
    // disk, empties, and takes a disk from outside the machine that it can
    // read.
    let drives = manager.request(Request::Peripherals { id }).unwrap();
    let inside = drives["floppies"][0].as_str().unwrap().to_owned();
    assert_eq!(drives["disks"][1]["device"], "optical");
    assert_eq!(drives["disks"][2]["device"], "floppy");
    assert_eq!(drives["disks"][2]["image"], inside.as_str());
    let change = |image: Option<PathBuf>| {
        manager.request(Request::ChangeMedia {
            id,
            device: "floppy".into(),
            image,
        })
    };
    assert!(change(Some(source.clone())).is_err());
    let emptied = change(None).unwrap();
    assert!(emptied["disks"][2]["image"].is_null());
    let outside = change(Some(floppy.clone())).unwrap();
    assert_eq!(outside["floppies"].as_array().unwrap().len(), 2);
    change(Some(inside.into())).unwrap();
    // Shut Down presses the power button, which this guest ignores: the
    // machine keeps running, not stopping, until it powers off itself.
    manager.request(Request::Stop { id }).unwrap();
    thread::sleep(Duration::from_millis(300));
    wait(&manager, id, Status::Running);
    let view = wait(&manager, id, Status::Stopped);
    assert!(view.state.pid.is_none());
    // The machine's log holds the refused media change alone: neither the
    // firmware's output nor the requests that crossed the machine's stop.
    let mut records = Vec::new();
    let sessions = manager.request(Request::Logs { id: Some(id) }).unwrap();
    for session in sessions.as_array().unwrap() {
        let session = serde_json::from_value(session["id"].clone()).unwrap();
        let log = manager
            .request(Request::ReadLog {
                id: Some(id),
                session,
            })
            .unwrap();
        for line in log["text"].as_str().unwrap().lines() {
            records.push(serde_json::from_str::<Value>(line).unwrap());
        }
    }
    assert_eq!(records.len(), 1, "{records:#?}");
    assert_eq!(records[0]["source"], "manager");
    assert_eq!(records[0]["request"]["operation"], "change_media");
    manager.shutdown();
    drop(manager);
    fs::remove_dir_all(directory).unwrap();
}

#[test]
#[ignore = "requires make firmware build-macos-cli"]
fn arm64_session_saves_and_restores_on_the_vmm() {
    let (library, manager) = open_manager();
    let id = create(&manager, session_config("VMM test", Chipset::Virt));
    // An agent finds the machine in the library through `thufur mcp` and the
    // app's socket, and runs it in the app.
    let socket = std::env::temp_dir().join(format!("thufur-agents-{}.sock", std::process::id()));
    let mut agents = Agents::default();
    agents.set(&manager, Some(socket.clone())).unwrap();
    let mut client = Command::new(resources().vmm)
        .arg("mcp")
        .env("THUFUR_AGENTS", &socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let mut output = BufReader::new(client.stdout.take().unwrap());
    let mut send = |method: &str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(input, "{request}").unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].take()
    };
    let hello = send(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "thufur-test", "title": "Thufur Test", "version": "1"}}),
    );
    assert_eq!(hello["serverInfo"]["name"], "thufur");
    let path = view(&manager, id).machine.path;
    let mut call = |name: &str, mut arguments: Value| {
        arguments["path"] = json!(path);
        send("tools/call", json!({"name": name, "arguments": arguments}))
    };
    let list = call("list", json!({}));
    let text = list["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("In the app:\n") && text.ends_with("(stopped)"),
        "{list}"
    );
    assert_eq!(
        agents.status(&manager)["connected"][0]["machines"],
        json!([])
    );
    assert_eq!(call("run", json!({"show": true}))["isError"], false);
    let status = agents.status(&manager);
    assert_eq!(status["connected"][0]["machines"], json!([id]));
    assert_eq!(status["started"][0]["machine"], json!(id));
    assert_eq!(status["started"][0]["name"], "Thufur Test");
    assert_eq!(status["started"][0]["show"], true);
    wait(&manager, id, Status::Running);
    let deadline = Instant::now() + Duration::from_secs(20);
    while manager.frame(id, 0).is_none() {
        assert!(Instant::now() < deadline, "The firmware drew no frame");
        thread::sleep(Duration::from_millis(25));
    }
    let drives = manager.request(Request::Peripherals { id }).unwrap();
    assert_eq!(drives["disks"][1]["device"], "optical");
    assert_eq!(call("run", json!({}))["isError"], true);
    let shot = call("screenshot", json!({}));
    assert_eq!(shot["content"][0]["mimeType"], "image/png", "{shot}");
    // The app's agents list the USB devices the user gave the app and give
    // only those.
    let device = UsbAccessory {
        id: 42,
        name: "ESP32".into(),
        vendor: 0x303a,
        product: 0x1001,
        speed: "full".into(),
        accessory: vec![1, 2],
    };
    manager
        .request(Request::UsbDevices {
            devices: vec![device],
        })
        .unwrap();
    assert_eq!(
        call("usb_devices", json!({}))["content"][0]["text"],
        "42 303a:1001 ESP32 (full speed, on no machine)"
    );
    assert_eq!(
        call("usb_attach", json!({"device": 7}))["content"][0]["text"],
        "The user has not given the app that USB device."
    );
    let gestures = [
        ("drag", json!({"x": 10, "y": 10, "to_x": 200, "to_y": 100})),
        ("scroll", json!({"x": 100, "y": 100, "direction": "down"})),
    ];
    for (name, arguments) in gestures {
        assert_eq!(call(name, arguments)["isError"], false);
    }
    let taken = call("snapshot", json!({"name": "Running"}));
    assert_eq!(taken["isError"], false, "{taken}");
    let taken = taken["content"][0]["text"].as_str().unwrap();
    assert!(Uuid::parse_str(taken).is_ok(), "{taken}");
    assert_eq!(call("screenshot", json!({}))["isError"], false);
    let connected = agents.status(&manager);
    assert_eq!(connected["connected"][0]["name"], "Thufur Test");
    let connection = serde_json::from_value(connected["connected"][0]["id"].clone()).unwrap();

    let mut other = thufur_mcp::socket::connect(&socket).unwrap();
    other
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "other-client", "version": "1"}}});
    writeln!(other, "{hello}").unwrap();
    let mut other = BufReader::new(other);
    let mut line = String::new();
    assert_ne!(other.read_line(&mut line).unwrap(), 0);
    // The first agent holds the machine until it disconnects.
    let mut other_call = |name: &str| {
        let request = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": name, "arguments": {"path": path}}});
        writeln!(other.get_mut(), "{request}").unwrap();
        line.clear();
        other.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].take()
    };
    let refused = other_call("screenshot");
    assert_eq!(refused["isError"], true);
    assert_eq!(
        refused["content"][0]["text"],
        "Thufur Test is using this machine in the app."
    );
    let list = other_call("list");
    assert!(
        list["content"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("(running, used by Thufur Test)"),
        "{list}"
    );
    assert_eq!(
        agents.status(&manager)["connected"][1]["machines"],
        json!([])
    );
    agents.disconnect(connection);
    assert_eq!(call("screenshot", json!({}))["isError"], true);
    assert_eq!(other_call("screenshot")["isError"], false);
    let connected = agents.status(&manager);
    assert_eq!(connected["connected"].as_array().unwrap().len(), 1);
    assert_eq!(connected["connected"][0]["name"], "other-client");
    assert_eq!(connected["connected"][0]["machines"], json!([id]));
    // The run the first client started outlasts its connection.
    assert_eq!(connected["started"][0]["name"], "Thufur Test");
    drop(other_call);
    agents.set(&manager, None).unwrap();
    assert!(!socket.exists());
    assert_eq!(agents.status(&manager)["connected"], json!([]));
    assert_eq!(other.read_line(&mut line).unwrap(), 0);
    drop(call);
    client.kill().unwrap();
    client.wait().unwrap();
    drop(agents);
    save_and_restore(&manager, id, true);
    restore_snapshot(&manager, id);
    manager.shutdown();
    drop(manager);
    fs::remove_dir_all(library).unwrap();
}

#[test]
#[ignore = "requires make firmware build-macos-cli"]
fn pc_session_saves_and_restores_on_the_vmm() {
    let (library, manager) = open_manager();
    for display in [true, false] {
        let mut config = session_config(&format!("PC test {display}"), Chipset::I440fx);
        config.graphics.enabled = display;
        let id = create(&manager, config);
        manager.request(Request::Start { id }).unwrap();
        wait(&manager, id, Status::Running);
        let deadline = Instant::now() + Duration::from_secs(20);
        while display && manager.frame(id, 0).is_none() {
            assert!(Instant::now() < deadline, "The BIOS drew no frame");
            thread::sleep(Duration::from_millis(25));
        }
        save_and_restore(&manager, id, display);
    }
    manager.shutdown();
    drop(manager);
    fs::remove_dir_all(library).unwrap();
}
