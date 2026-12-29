mod common;
use common::{resources, test_directory};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{fs, path::PathBuf};
use thufur_manager::{
    Manager, Request, Resolution,
    config::{Config, Guest, NetworkMode, PortMapping, Protocol},
    storage::{self, DiskEntry, DiskSource, ImageSource},
    transfer::Transfer,
};
use thufur_platform::identity;
use uuid::Uuid;

/// A new machine's first disk, made by `disk`.
fn first_disk(disk: DiskSource) -> Vec<DiskEntry> {
    vec![DiskEntry {
        name: "Disks/Disk.qcow2".into(),
        disk: Some(disk),
    }]
}

#[test]
#[ignore = "requires make build-macos-cli"]
fn commits_owned_packages_and_preserves_failed_imports() {
    let resources = resources();
    let root = test_directory();
    let library = root.join("Machines");
    fs::create_dir_all(&root).unwrap();
    let source = root.join("source.raw");
    let bytes = vec![0x45; 1024 * 1024];
    fs::write(&source, &bytes).unwrap();
    let manager = Manager::open(&library, resources.clone()).unwrap();
    assert!(Manager::open(&library, resources.clone()).is_err());
    let created = manager
        .request(Request::Create {
            setup: None,
            floppies: Vec::new(),
            disks: first_disk(DiskSource::Import {
                path: source.clone(),
            }),
            config: Config::preset(Guest::Windows).unwrap(),
            images: Vec::new(),
        })
        .unwrap();
    let id = serde_json::from_value(created["id"].clone()).unwrap();
    assert_eq!(fs::read(&source).unwrap(), bytes);
    let machine = &manager.views()[0].machine;
    assert_eq!(machine.path.file_name().unwrap(), "Windows.thufur");
    assert!(machine.path.join("Disks/Disk.qcow2").is_file());
    assert!(machine.path.join("config.toml").is_file());
    let saved = thufur_manager::storage::read_config(&machine.path).unwrap();
    assert_eq!(saved.id, id);
    assert_eq!(saved.network.port_mappings.len(), 0);
    let mut config = machine.config.clone();
    config.name = "Renamed VM".into();
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: DiskEntry::keep(&config),
            config,
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        manager.views()[0].machine.path.file_name().unwrap(),
        "Renamed VM.thufur"
    );
    let machine = manager.views().remove(0).machine;
    let original_disk = fs::read(machine.path.join("Disks/Disk.qcow2")).unwrap();
    let mut config = machine.config.clone();
    config.name = "Failed replacement".into();
    assert!(
        manager
            .request(Request::Update {
                floppies: Vec::new(),
                disks: first_disk(DiskSource::Import {
                    path: root.join("missing.raw"),
                }),
                config,
                images: Vec::new(),
            })
            .is_err()
    );
    assert_eq!(
        fs::read(machine.path.join("Disks/Disk.qcow2")).unwrap(),
        original_disk
    );
    assert_eq!(manager.views()[0].machine.config.name, "Renamed VM");
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: first_disk(DiskSource::New { size_mib: 2 << 10 }),
            config: machine.config,
            images: Vec::new(),
        })
        .unwrap();
    let disk = manager.views()[0].machine.path.join("Disks/Disk.qcow2");
    let info = std::process::Command::new(&resources.vmm)
        .args(["disk".as_ref(), "info".as_ref(), disk.as_os_str()])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info["size"], 2_u64 * 1024 * 1024 * 1024);
    // A disk is made, linked rather than copied while another joins it
    // ahead of the first, and both are removed.
    let mut config = manager.views()[0].machine.config.clone();
    let with_new = |config: &Config, entry: &str| {
        let mut disks = DiskEntry::keep(config);
        let made = disks.iter_mut().find(|disk| disk.name == entry).unwrap();
        made.disk = Some(DiskSource::New { size_mib: 1 << 10 });
        disks
    };
    config.storage.media.push("Disks/Data.qcow2".into());
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: with_new(&config, "Disks/Data.qcow2"),
            config: config.clone(),
            images: Vec::new(),
        })
        .unwrap();
    let data = manager.views()[0].machine.path.join("Disks/Data.qcow2");
    let original = identity(&data).unwrap();
    config.storage.media.insert(0, "Disks/Data 2.qcow2".into());
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: with_new(&config, "Disks/Data 2.qcow2"),
            config: config.clone(),
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(identity(&data), Some(original));
    assert!(data.with_file_name("Data 2.qcow2").is_file());
    config
        .storage
        .media
        .retain(|entry| !entry.starts_with("Disks/Data"));
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: DiskEntry::keep(&config),
            config,
            images: Vec::new(),
        })
        .unwrap();
    assert!(!data.exists() && !data.with_file_name("Data 2.qcow2").exists());
    assert!(data.with_file_name("Disk.qcow2").is_file());
    let media = root.join("Installation.iso");
    let mut bytes = vec![0; 17 * 2048];
    bytes[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
    fs::write(&media, &bytes).unwrap();
    let mut config = manager.views()[0].machine.config.clone();
    let names = ["Installation.iso", "Extras.img", "Tools.iso"];
    config.storage.media = [
        "Images/Installation.iso",
        "Disks/Disk.qcow2",
        "Images/Extras.img",
        "Images/Tools.iso",
    ]
    .map(String::from)
    .into();
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: DiskEntry::keep(&config),
            config,
            images: names
                .iter()
                .map(|name| ImageSource {
                    name: (*name).into(),
                    path: Some(media.clone()),
                })
                .collect(),
        })
        .unwrap();
    let machine = manager.views().remove(0).machine;
    assert_eq!(
        machine.config.storage.optical_images().collect::<Vec<_>>(),
        names
    );
    for name in names {
        assert_eq!(
            fs::read(machine.path.join("Images").join(name)).unwrap(),
            bytes
        );
    }
    // A copy goes into the library as a machine of its own; moved to a
    // folder, it stays in the library, opened where it is.
    let copied = manager
        .request(Request::Duplicate {
            id,
            name: "Copied".into(),
        })
        .unwrap();
    let copied: Uuid = serde_json::from_value(copied["id"].clone()).unwrap();
    assert_ne!(copied, id);
    let elsewhere = root.join("Elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let moved = manager
        .request(Request::Move {
            id: copied,
            destination: Some(elsewhere.clone()),
        })
        .unwrap();
    assert_eq!(moved["linked"], true);
    let linked = fs::canonicalize(&elsewhere).unwrap().join("Copied.thufur");
    assert_eq!(fs::read(linked.join("Images/Tools.iso")).unwrap(), bytes);
    // Opened again, it is the same machine; a copy of it made beside it is
    // another, as is plain from the original still being there.
    let open = |path: &std::path::Path, resolution| {
        manager
            .request(Request::Open {
                path: path.into(),
                resolution,
            })
            .unwrap()
    };
    assert_eq!(open(&linked, None)["id"], copied.to_string());
    let beside = linked.with_file_name("Beside.thufur");
    storage::copy_package(&linked, &beside, &Transfer::default()).unwrap();
    let beside: Uuid = serde_json::from_value(open(&beside, None)["id"].clone()).unwrap();
    assert_ne!(beside, copied);
    // The library keeps them while their folder is gone, as on a disk that
    // is not connected; a package with the identity of one is then the user's
    // to call a move or a copy.
    let gone = root.join("Gone");
    fs::rename(&elsewhere, &gone).unwrap();
    let list = manager.request(Request::List).unwrap();
    assert_eq!(list["machines"].as_array().unwrap().len(), 1);
    assert_eq!(list["unavailable"].as_array().unwrap().len(), 2);
    let found = fs::canonicalize(&gone).unwrap().join("Copied.thufur");
    assert!(open(&found, None)["conflict"].is_object());
    assert_eq!(
        open(&found, Some(Resolution::Replace))["id"],
        copied.to_string()
    );
    for linked in [copied, beside] {
        manager.request(Request::Unlink { id: linked }).unwrap();
    }
    assert!(gone.join("Copied.thufur/config.toml").is_file());
    assert_eq!(manager.views().len(), 1);
    let mut config = machine.config;
    config.storage.media = ["Images/Tools.iso", "Disks/Disk.qcow2", "Images/Extras.img"]
        .map(String::from)
        .into();
    manager
        .request(Request::Update {
            floppies: Vec::new(),
            disks: DiskEntry::keep(&config),
            images: ImageSource::keep(config.storage.optical_images()),
            config,
        })
        .unwrap();
    assert!(!machine.path.join("Images/Installation.iso").exists());
    assert_eq!(
        fs::read(machine.path.join("Images/Tools.iso")).unwrap(),
        bytes
    );
    assert_eq!(fs::read(&media).unwrap(), bytes);
    assert!(
        manager
            .request(Request::Create {
                setup: None,
                floppies: Vec::new(),
                disks: first_disk(DiskSource::Import {
                    path: root.join("missing.raw"),
                }),
                config: Config::preset(Guest::Windows).unwrap(),
                images: Vec::new()
            })
            .is_err()
    );
    // An import the user stops fails as cancelled and leaves nothing.
    let sparse = root.join("sparse.raw");
    let size = 64 << 30;
    thufur_platform::create_sparse(&sparse)
        .unwrap()
        .set_len(size)
        .unwrap();
    let config = Config::preset(Guest::Windows).unwrap();
    let transfer = config.id;
    let stopped = std::thread::scope(|scope| {
        let import = scope.spawn(|| {
            manager.request(Request::Create {
                setup: None,
                floppies: Vec::new(),
                disks: first_disk(DiskSource::Import {
                    path: sparse.clone(),
                }),
                config,
                images: Vec::new(),
            })
        });
        let done = || {
            let list = manager.request(Request::List).unwrap();
            list["transfers"][transfer.to_string()]["done"].as_u64()
        };
        while !import.is_finished() && done().is_none_or(|done| done == 0) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(done().unwrap() < size);
        manager.request(Request::Cancel { id: transfer }).unwrap();
        import.join().unwrap()
    });
    assert_eq!(stopped.unwrap_err(), thufur_manager::transfer::CANCELLED);
    assert!(manager.request(Request::List).unwrap()["transfers"][transfer.to_string()].is_null());
    assert_eq!(
        fs::read_dir(&library)
            .unwrap()
            .filter(|entry| entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".import-"))
            .count(),
        0
    );
    // A machine needs no disk, as a live system does not.
    let mut diskless = Config::preset(Guest::Windows).unwrap();
    diskless.name = "Diskless".into();
    diskless.storage.media.clear();
    let created = manager
        .request(Request::Create {
            setup: None,
            floppies: Vec::new(),
            disks: Vec::new(),
            config: diskless,
            images: Vec::new(),
        })
        .unwrap();
    let diskless: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    manager.request(Request::Delete { id: diskless }).unwrap();
    drop(manager);
    let manager = Manager::open(&library, resources).unwrap();
    assert_eq!(manager.views().len(), 1);
    assert_eq!(manager.views()[0].machine.config.name, "Renamed VM");
    manager.request(Request::Delete { id }).unwrap();
    assert!(manager.views().is_empty());
    drop(manager);
    fs::remove_dir_all(root).unwrap();
}

/// A bridged network takes no port mappings, and only it names an interface.
#[test]
fn bridged_network_is_validated() {
    let mut config = Config::preset(Guest::Windows).unwrap();
    config.network.interface = Some("en0".into());
    assert!(config.validate().is_err());
    config.network.mode = NetworkMode::Bridged;
    config.validate().unwrap();
    config.network.interface = Some("en0\n".into());
    assert!(config.validate().is_err());
    config.network.interface = None;
    config.network.port_mappings = vec![PortMapping {
        protocol: Protocol::Tcp,
        host_port: 2222,
        guest_port: 22,
    }];
    assert!(config.validate().is_err());
}

/// Pausing when idle is off at 0 or waits up to a day of minutes, and a
/// machine that leaves it unset follows the agents.
#[test]
fn idle_pause_is_bounded() {
    let mut config = Config::preset(Guest::Windows).unwrap();
    assert_eq!(
        config.power.pause_minutes(false),
        thufur_manager::config::IDLE_PAUSE_DEFAULT_MINUTES
    );
    assert_eq!(config.power.pause_minutes(true), 0);
    config.power.pause_after_idle_minutes = Some(thufur_manager::config::IDLE_PAUSE_MAX_MINUTES);
    config.validate().unwrap();
    assert_eq!(
        config.power.pause_minutes(true),
        thufur_manager::config::IDLE_PAUSE_MAX_MINUTES
    );
    config.power.pause_after_idle_minutes =
        Some(thufur_manager::config::IDLE_PAUSE_MAX_MINUTES + 1);
    assert!(config.validate().is_err());
}

/// A package the app left in the middle of an update or a save comes back to
/// one state: an update that had not committed is undone, one that had is
/// completed, and an uncommitted saved state goes.
#[test]
fn interrupted_packages_recover() {
    let root = std::env::temp_dir().join(format!("thufur-recover-{}", Uuid::new_v4()));
    let write = |path: PathBuf, text: &str| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let names = |path: PathBuf| {
        let mut names: Vec<String> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };

    // Stopped while staging: the old configuration and disks stay.
    let staging = root.join("Staging.thufur");
    write(staging.join("config.toml"), "old");
    write(staging.join("config.toml.new"), "new");
    write(staging.join("Disks/Disk.qcow2"), "old");
    write(staging.join("Disks.new/Disk.qcow2"), "new");
    storage::recover(&staging, &resources()).unwrap();
    assert_eq!(names(staging.clone()), ["Disks", "config.toml"]);
    assert_eq!(
        fs::read_to_string(staging.join("config.toml")).unwrap(),
        "old"
    );
    assert_eq!(
        fs::read_to_string(staging.join("Disks/Disk.qcow2")).unwrap(),
        "old"
    );

    // Stopped after committing: each swap completes wherever it stopped,
    // with what the update kept still linked, and an unsaved state goes.
    let committed = root.join("Committed.thufur");
    write(committed.join("config.toml"), "new");
    write(committed.join("Disks.previous/Removed.qcow2"), "removed");
    write(committed.join("Disks.previous/Kept.qcow2"), "kept");
    write(committed.join("Disks.new/Added.qcow2"), "added");
    fs::hard_link(
        committed.join("Disks.previous/Kept.qcow2"),
        committed.join("Disks.new/Kept.qcow2"),
    )
    .unwrap();
    write(committed.join("Images/New.iso"), "new");
    write(committed.join("Images.previous/Old.iso"), "old");
    write(committed.join("Floppies/Old.img"), "old");
    write(committed.join("Floppies.new/New.img"), "new");
    for name in ["pending.vmstate", "preview.pending.png", "hardware.json"] {
        write(committed.join("State").join(name), "");
    }
    storage::recover(&committed, &resources()).unwrap();
    assert_eq!(
        names(committed.clone()),
        ["Disks", "Floppies", "Images", "State", "config.toml"]
    );
    assert_eq!(
        names(committed.join("Disks")),
        ["Added.qcow2", "Kept.qcow2"]
    );
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(committed.join("Disks/Kept.qcow2"))
            .unwrap()
            .nlink(),
        1
    );
    assert_eq!(names(committed.join("Images")), ["New.iso"]);
    assert_eq!(names(committed.join("Floppies")), ["New.img"]);
    assert!(names(committed.join("State")).is_empty());

    // A committed saved state keeps what goes with it.
    let saved = root.join("Saved.thufur");
    for name in ["run.vmstate", "hardware.json", "preview.png"] {
        write(saved.join("State").join(name), "");
    }
    storage::recover(&saved, &resources()).unwrap();
    assert_eq!(
        names(saved.join("State")),
        ["hardware.json", "preview.png", "run.vmstate"]
    );
    fs::remove_dir_all(root).unwrap();
}
