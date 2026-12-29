mod common;
use common::{resources, test_directory};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{fs, path::PathBuf};
use thufur_manager::{
    Manager, Request, Resolution,
    config::{Config, Guest, NetworkMode, PortMapping, Protocol, snapshot},
    storage::{self, DiskEntry, DiskSource},
    transfer::Transfer,
};
use thufur_platform::identity;
use uuid::Uuid;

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
            destination: None,
            setup: None,
            floppies: Vec::new(),
            disks: first_disk(DiskSource::Import {
                path: source.clone(),
            }),
            config: Config::preset(Guest::Windows).unwrap(),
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
        })
        .unwrap();
    let disk = manager.views()[0].machine.path.join("Disks/Disk.qcow2");
    let info = std::process::Command::new(&resources.vmm)
        .args(["disk".as_ref(), "info".as_ref(), disk.as_os_str()])
        .output()
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(info["size"], 2_u64 * 1024 * 1024 * 1024);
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
        })
        .unwrap();
    assert!(!data.exists() && !data.with_file_name("Data 2.qcow2").exists());
    assert!(data.with_file_name("Disk.qcow2").is_file());
    let media = root.join("Installation.iso");
    let mut bytes = vec![0; 17 * 2048];
    bytes[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
    fs::write(&media, &bytes).unwrap();
    let mut config = manager.views()[0].machine.config.clone();
    let image = thufur_manager::config::bundle::external_image(&media).unwrap();
    config.storage.media.insert(0, image.clone());
    let update = |config: Config| Request::Update {
        floppies: Vec::new(),
        disks: DiskEntry::keep(&config),
        config,
    };
    manager.request(update(config.clone())).unwrap();
    let machine = manager.views().remove(0).machine;
    assert_eq!(machine.config.storage.media[0], image);
    assert!(!machine.path.join("Images").exists());
    let images = machine.path.join("Images");
    fs::create_dir(&images).unwrap();
    for name in ["Extras.img", "Tools.iso"] {
        fs::write(images.join(name), &bytes).unwrap();
        config.storage.media.push(format!("Images/{name}"));
    }
    storage::write_config(&machine.path, &config).unwrap();
    fs::remove_file(&media).unwrap();
    drop(manager);
    let manager = Manager::open(&library, resources.clone()).unwrap();
    let machine = manager.views().remove(0).machine;
    *config.storage.media.last_mut().unwrap() = images.join("Tools.iso").display().to_string();
    config.hardware.cpus = 1;
    manager.request(update(config)).unwrap();
    let saved = storage::read_config(&machine.path).unwrap();
    assert_eq!(saved.storage.media.last().unwrap(), "Images/Tools.iso");
    fs::write(&media, &bytes).unwrap();
    let copied = manager
        .request(Request::Duplicate {
            destination: Some(root.clone()),
            id,
            name: "Copied".into(),
        })
        .unwrap();
    assert!(root.join("Copied.thufur/Disks/Disk.qcow2").is_file());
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
    let saved = storage::snapshot_command(&resources, "create", &beside, &["Before"]).unwrap();
    let mut changed = storage::read_config(&beside).unwrap();
    changed.hardware.cpus = 2;
    storage::write_config(&beside, &changed).unwrap();
    snapshot::begin_restore(&beside, saved.parse().unwrap()).unwrap();
    let pending = beside.join("Images.new");
    fs::rename(beside.join("Images"), &pending).unwrap();
    let beside: Uuid = serde_json::from_value(open(&beside, None)["id"].clone()).unwrap();
    assert!(!pending.exists());
    assert_ne!(beside, copied);
    let views = manager.views();
    let restored = views
        .iter()
        .find(|v| v.machine.config.id == beside)
        .unwrap();
    assert_eq!(restored.machine.config.hardware.cpus, 1);
    // An offline original makes moves indistinguishable from copies.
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
    config.storage.media = ["Images/Tools.iso", "Disks/Disk.qcow2"]
        .map(String::from)
        .into();
    manager.request(update(config)).unwrap();
    assert!(!machine.path.join("Images/Extras.img").exists());
    assert_eq!(
        fs::read(machine.path.join("Images/Tools.iso")).unwrap(),
        bytes
    );
    assert_eq!(fs::read(&media).unwrap(), bytes);
    assert!(
        manager
            .request(Request::Create {
                destination: None,
                setup: None,
                floppies: Vec::new(),
                disks: first_disk(DiskSource::Import {
                    path: root.join("missing.raw"),
                }),
                config: Config::preset(Guest::Windows).unwrap(),
            })
            .is_err()
    );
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
                destination: None,
                setup: None,
                floppies: Vec::new(),
                disks: first_disk(DiskSource::Import {
                    path: sparse.clone(),
                }),
                config,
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
    let mut diskless = Config::preset(Guest::Windows).unwrap();
    diskless.name = "Diskless".into();
    diskless.storage.media.clear();
    let create = |destination| Request::Create {
        destination: Some(destination),
        setup: None,
        floppies: Vec::new(),
        disks: Vec::new(),
        config: diskless.clone(),
    };
    assert!(manager.request(create(elsewhere.clone())).is_err());
    assert!(manager.request(create(machine.path.join("Disks"))).is_err());
    let existing = gone.join("Copied.thufur");
    let transfer = Transfer::default();
    assert!(storage::copy_package(&machine.path, &existing, &transfer).is_err());
    assert_eq!(transfer.progress().done, 0);
    assert!(existing.join("config.toml").is_file());
    let index = library.join("links.json");
    fs::remove_file(&index).unwrap();
    fs::create_dir(&index).unwrap();
    let error = manager.request(create(gone.clone())).unwrap_err();
    assert!(error.contains("Diskless.thufur"));
    assert!(gone.join("Diskless.thufur/config.toml").is_file());
    assert_eq!(manager.views().len(), 1);
    fs::remove_dir(&index).unwrap();
    fs::rename(gone.join("Diskless.thufur"), gone.join("Recovered.thufur")).unwrap();
    let created = manager.request(create(gone.clone())).unwrap();
    let diskless: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    drop(manager);
    let manager = Manager::open(&library, resources.clone()).unwrap();
    let external = manager.views().into_iter().find(|m| m.linked).unwrap();
    assert_eq!(external.machine.config.id, diskless);
    assert_eq!(
        external.machine.path,
        fs::canonicalize(gone.join("Diskless.thufur")).unwrap()
    );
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

    // An uncommitted update must roll back.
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

    // A committed update must complete even if only some directories were swapped.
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
