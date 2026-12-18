//! ArmVirt reaches the shell on each supported controller and page size.
//! Typing `reset -s` over xHCI after restore exercises both keyboard input
//! and PSCI shutdown, including on the diskless format 1 fixture.
//! Requires `make firmware`.
#![cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
#[path = "../../../tests/paths.rs"]
mod paths;
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::Duration,
};
use thufur_platform::LocalStream;
use thufur_vmm::{
    block::qcow2::{Layout, Qcow2},
    control,
    exec::{
        ArmBackend, ArmTranslator, Stop,
        arm::{ArmVm, Host},
    },
    machine::arm::{Arm, Config},
    memory::{Bytes, GuestAddress, Memory},
};
use thufur_vmm_protocol::{Boot, Envelope, Event, Exit, Firmware, Guest, Platform, Request, Start};

const RAM: u64 = 0x4000_0000;
const MEMORY: u64 = 256 << 20;
/// HID keyboard usages.
const ESCAPE: u8 = 0x29;
const ENTER: u8 = 0x28;
const TIMEOUT: Duration = Duration::from_secs(if cfg!(windows) { 120 } else { 30 });

/// Collects the firmware log.
struct Watch(Arc<Mutex<Vec<u8>>>);

impl Write for Watch {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A process holds one VM at a time, so the tests take turns.
fn one_vm() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The usages that type lowercase `text` with spaces and hyphens.
fn usages(text: &str) -> Vec<u8> {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' => 0x04 + byte - b'a',
            b' ' => 0x2c,
            b'-' => 0x2d,
            _ => panic!("no usage for {byte}"),
        })
        .collect()
}

fn bytes(ram: &Memory, address: u64, len: usize) -> Vec<u8> {
    let mut data = vec![0; len];
    ram.read_slice(&mut data, GuestAddress(address)).unwrap();
    data
}

fn summed(data: &[u8]) -> bool {
    data.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) == 0
}

/// A table at `address` with a valid checksum, by signature.
fn table(ram: &Memory, address: u64) -> (String, Vec<u8>) {
    let len = u32::from_le_bytes(bytes(ram, address + 4, 4).try_into().unwrap());
    let data = bytes(ram, address, len as usize);
    let signature = String::from_utf8_lossy(&data[..4]).into_owned();
    assert!(summed(&data), "{signature} checksum");
    (signature, data)
}

/// The address of the entry point that starts with `anchor` and whose first
/// `len` bytes sum to zero. UEFI publishes entry points through its
/// configuration table, so they need not sit on a 16-byte boundary.
fn anchored(ram: &Memory, anchor: &[u8], len: usize) -> u64 {
    let chunk = 1 << 20;
    (RAM..RAM + MEMORY)
        .step_by(chunk)
        .find_map(|base| {
            let data = bytes(ram, base, chunk);
            (0..chunk).step_by(4).find_map(|offset| {
                let candidate = &data[offset..(offset + len).min(chunk)];
                (candidate.starts_with(anchor) && candidate.len() == len && summed(candidate))
                    .then_some(base + offset as u64)
            })
        })
        .unwrap_or_else(|| panic!("no {}", String::from_utf8_lossy(anchor)))
}

/// Finds the RSDP and returns the signatures the XSDT lists, checking every
/// checksum and the FADT's DSDT pointer.
fn installed(ram: &Memory) -> BTreeSet<String> {
    let rsdp = anchored(ram, b"RSD PTR ", 20);
    let rsdp = bytes(ram, rsdp, 36);
    assert!(summed(&rsdp), "RSDP extended checksum");
    let (signature, xsdt) = table(ram, u64::from_le_bytes(rsdp[24..32].try_into().unwrap()));
    assert_eq!(signature, "XSDT");
    let mut signatures = BTreeSet::new();
    for entry in xsdt[36..].chunks(8) {
        let (signature, data) = table(ram, u64::from_le_bytes(entry.try_into().unwrap()));
        if signature == "FACP" {
            let dsdt = u64::from_le_bytes(data[140..148].try_into().unwrap());
            assert_eq!(table(ram, dsdt).0, "DSDT");
        }
        signatures.insert(signature);
    }
    signatures
}

/// The SMBIOS structure table the firmware installed.
fn smbios(ram: &Memory) -> Vec<u8> {
    let entry = bytes(ram, anchored(ram, b"_SM3_", 0x18), 0x18);
    let len = u32::from_le_bytes(entry[12..16].try_into().unwrap());
    bytes(
        ram,
        u64::from_le_bytes(entry[16..24].try_into().unwrap()),
        len as usize,
    )
}

fn boot<V: ArmVm>(host: Host, root: &Path) {
    let scratch = std::env::temp_dir().join(format!("thufur-vmm-{}", std::process::id()));
    fs::create_dir_all(&scratch).unwrap();
    let template = fs::read(root.join("uefi-arm64-vars.fd")).expect("make firmware");
    let (variables, disk, data, optical) = (
        scratch.join("vars.fd"),
        scratch.join("disk.qcow2"),
        scratch.join("data.qcow2"),
        scratch.join("optical.iso"),
    );
    fs::write(&variables, &template).unwrap();
    for disk in [&disk, &data] {
        let _ = fs::remove_file(disk);
        Qcow2::create(disk, 1 << 20, Layout::default()).unwrap();
    }
    fs::write(&optical, vec![0; 2 << 20]).unwrap();
    let saved = scratch.join("saved");
    let tpm = scratch.join("tpm");
    let _ = fs::remove_file(&tpm);
    let log = Arc::<Mutex<Vec<u8>>>::default();
    let machine = Arm::<V>::new(Config {
        host,
        cpus: 2,
        memory: MEMORY,
        firmware: root.join("uefi-arm64-code.fd"),
        variables: variables.clone(),
        disks: vec![disk.clone(), data.clone()],
        removable: None,
        optical: Some(optical.clone()),
        boot: vec![Boot::Disk(0), Boot::Disk(1), Boot::Optical],
        zone: 0,
        processor: Default::default(),
        tpm: Some(tpm.clone()),
        battery: None,
        tools: None,
        vmport: None,
        devices: Vec::new(),
        secure_boot: false,
        log: Box::new(Watch(Arc::clone(&log))),
        serial: None,
        kernel: None,
        el1_start: false,
    })
    .unwrap();
    let watchdog = machine.stopper();
    thread::spawn(move || {
        thread::sleep(TIMEOUT);
        watchdog.request();
    });
    let press = |keyboard: &thufur_vmm::device::usb::hid::Keyboard, usage| {
        for down in [true, false] {
            keyboard.key(usage, down);
            thread::sleep(Duration::from_millis(20));
        }
    };
    // Skip the startup script's countdown, then take a snapshot at the prompt.
    let (keyboard, typed, control, path) = (
        machine.keyboard(),
        Arc::clone(&log),
        machine.control(),
        saved.clone(),
    );
    let stopper = machine.stopper();
    let saving = thread::spawn(move || {
        let seen = |text: &str| {
            let log = typed.lock().unwrap();
            log.windows(text.len())
                .any(|window| window == text.as_bytes())
        };
        for text in ["UEFI Interactive Shell", "Shell> "] {
            while !seen(text) {
                if stopper.requested() {
                    return Err(thufur_vmm::Error::Guest(format!(
                        "firmware stopped before {text}"
                    )));
                }
                thread::sleep(Duration::from_millis(50));
            }
            if text != "Shell> " {
                press(&keyboard, ESCAPE);
            }
        }
        control.snapshot("prompt".into(), path)?;
        control.quit()
    });
    let stop = machine.run().unwrap();
    let text = || String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert_eq!(stop, Stop::Requested, "{host:?}: {}", text());
    saving.join().unwrap().unwrap();
    let shell = text();
    assert!(
        shell.contains("UEFI Interactive Shell"),
        "{host:?}: {shell}"
    );
    // The firmware finds everything it looks for on this machine; only the
    // boot options on the blank media fail after that.
    let start = shell.split("BdsDxe:").next().unwrap().to_ascii_lowercase();
    for error in ["error", "failed", "could not"] {
        assert!(!start.contains(error), "{host:?}: {error} in {shell}");
    }
    // Boot options exist for the disks and for the drive holding media, the
    // second disk after the optical drive.
    for port in [
        "Sata(0x0,0xFFFF,0x0)",
        "Sata(0x1,0xFFFF,0x0)",
        "Sata(0x2,0xFFFF,0x0)",
    ] {
        assert!(shell.contains(port), "{host:?}: {port} in {shell}");
    }
    assert_ne!(
        fs::read(&variables).unwrap(),
        template,
        "{host:?}: variables unchanged"
    );
    let installed = installed(machine.ram());
    let expected = ["APIC", "FACP", "GTDT", "MCFG"].map(String::from).into();
    assert!(installed.is_superset(&expected), "{host:?}: {installed:?}");
    let smbios = smbios(machine.ram());
    assert!(
        smbios
            .windows(23)
            .any(|name| name == b"Thufur Virtual Machine\0"),
        "{host:?}: SMBIOS system information"
    );
    drop(machine);
    // Every disk returns to the snapshot the saved state goes with.
    for disk in [&disk, &data] {
        let image = Qcow2::open(disk, false).unwrap();
        let snapshots = image.info().unwrap().snapshots;
        assert_eq!(snapshots.len(), 1, "{host:?}: {snapshots:?}");
        image.apply_snapshot("prompt").unwrap();
    }

    // The restored shell takes the command its prompt was waiting for.
    let start = Start {
        machine: thufur_vmm_protocol::Machine {
            guest: Guest::Other,
            platform: Platform::Arm64 {
                secure_boot: false,
                identity: thufur_vmm_protocol::Identity::Thufur,
            },
            cpus: 2,
            memory_mib: (MEMORY >> 20) as u32,
            firmware: Firmware {
                code: root.join("uefi-arm64-code.fd"),
                variables: Some(variables.clone()),
            },
            disks: vec![disk.clone(), data.clone()],
            removable: None,
            optical: Some(optical.clone()),
            floppy: None,
            boot: vec![Boot::Disk(0), Boot::Disk(1), Boot::Optical],
            zone: 0,
            processor: Default::default(),
            tpm: Some(tpm.clone()),
            battery: None,
            devices: Vec::new(),
            tools: None,
            vmport: None,
            boot_device: None,
            kernel: None,
            // The serial port, which transmits into the log without a host side.
            serial: true,
        },
        restore: Some(saved.clone()),
    };
    let (exit, events) = serve_script(start, Host::probe(), &log, |send| {
        send(Request::Pause);
        send(Request::Resume);
        type_line(send, "reset -s");
    });
    assert_eq!(exit, Exit::PowerOff, "{host:?}: {events:?} {}", text());
    // The states alone, without the replies and the tablet's report that the
    // firmware does not read it.
    let states: Vec<_> = events
        .iter()
        .filter(|event| !matches!(event, Event::Done { .. } | Event::AbsolutePointer(_)))
        .collect();
    assert_eq!(
        states,
        [
            &Event::Running,
            &Event::Paused,
            &Event::Running,
            &Event::Exited(Exit::PowerOff)
        ],
        "{host:?}"
    );
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
#[ignore = "needs make firmware"]
fn firmware_reaches_its_shell() {
    let _one = one_vm();
    let root = paths::firmware();
    let host = Host::probe();
    if host.translated {
        return boot::<ArmTranslator>(host, &root);
    }
    boot::<ArmBackend>(host, &root);
    #[cfg(target_os = "macos")]
    if host.kernel_gic || host.granule_4k {
        boot::<ArmBackend>(Host::default(), &root);
    }
}

/// The format 1 machine of an ARM64 board with the devices a Windows machine
/// carries, beside its firmware, at its shell: no disk, 128 MiB of RAM, the
/// TPM, the battery, VMXNET3 on the user network and HDA.
#[cfg(target_os = "macos")]
fn format_1_board(fixture: &Path, root: &Path, restore: Option<std::path::PathBuf>) -> Start {
    Start {
        machine: thufur_vmm_protocol::Machine {
            guest: Guest::Windows,
            platform: Platform::Arm64 {
                secure_boot: false,
                identity: thufur_vmm_protocol::Identity::Thufur,
            },
            cpus: 1,
            memory_mib: 128,
            firmware: Firmware {
                code: root.join("uefi-arm64-code.fd"),
                variables: Some(fixture.join("vars.fd")),
            },
            disks: Vec::new(),
            removable: None,
            optical: None,
            floppy: None,
            boot: Vec::new(),
            zone: 0,
            processor: Default::default(),
            tpm: Some(fixture.join("tpm")),
            battery: Some(thufur_vmm_protocol::Battery {
                online: true,
                ..Default::default()
            }),
            devices: vec![
                thufur_vmm_protocol::Device::Network(
                    thufur_vmm_protocol::NetworkModel::Vmxnet3,
                    thufur_vmm_protocol::Network {
                        mac: [0x52, 0x54, 0, 0x12, 0x34, 0x56],
                        backend: thufur_vmm_protocol::NetworkBackend::User {
                            forwards: Vec::new(),
                        },
                        capture: None,
                    },
                ),
                thufur_vmm_protocol::Device::Sound(
                    thufur_vmm_protocol::SoundModel::Hda,
                    thufur_vmm_protocol::Sound { input: false },
                ),
            ],
            tools: None,
            vmport: Some(thufur_vmm_protocol::Vmport { session: None }),
            boot_device: None,
            kernel: None,
            serial: true,
        },
        restore,
    }
}

/// Serves `start` with the requests `script` sends, 20 ms apart across a
/// socket as they would come from the manager. Returns the exit and events.
fn serve_script(
    start: Start,
    host: Host,
    log: &Arc<Mutex<Vec<u8>>>,
    script: impl FnOnce(&dyn Fn(Request)) + Send + 'static,
) -> (Exit, Vec<Event>) {
    let (requests, received) = LocalStream::pair().unwrap();
    // The watchdog's end keeps the socket open after the script.
    let watchdog = requests.try_clone().unwrap();
    thread::spawn(move || {
        thread::sleep(TIMEOUT);
        let quit = Envelope {
            id: 0,
            request: Request::Quit,
        };
        let _ = thufur_vmm_protocol::send(&watchdog, &quit);
    });
    thread::spawn(move || {
        let id = std::sync::atomic::AtomicU64::new(1);
        script(&|request| {
            let id = id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = thufur_vmm_protocol::send(&requests, &Envelope { id, request });
            thread::sleep(Duration::from_millis(20));
        });
    });
    let (sender, events) = mpsc::channel();
    let sender = Mutex::new(sender);
    let watch = Arc::clone(log);
    let exit = control::serve(
        start,
        host,
        std::iter::from_fn(move || thufur_vmm_protocol::receive(&received).unwrap()),
        Arc::new(move |event| {
            let _ = sender.lock().unwrap().send(event);
        }),
        Arc::new(move || Box::new(Watch(Arc::clone(&watch)))),
        control::Frontend::default(),
    );
    (exit, events.try_iter().collect())
}

/// Types `text` and Enter on the xHCI keyboard.
fn type_line(send: &dyn Fn(Request), text: &str) {
    for usage in usages(text).into_iter().chain([ENTER]) {
        for down in [true, false] {
            send(Request::Key { usage, down });
        }
    }
}

/// The ARM64 board's format 1 machine restores, every device's section read
/// whole, and its shell powers off when told to.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs make firmware"]
fn a_format_1_board_continues() {
    let _one = one_vm();
    let root = paths::firmware();
    let fixture = paths::root().join("tests/formats/1/arm64");
    // The variables and the TPM's state change as the machine runs.
    let scratch = std::env::temp_dir().join(format!("thufur-board-{}", std::process::id()));
    fs::create_dir_all(&scratch).unwrap();
    for name in ["vars.fd", "tpm"] {
        fs::copy(fixture.join(name), scratch.join(name)).unwrap();
    }
    let log = Arc::<Mutex<Vec<u8>>>::default();
    let start = format_1_board(&scratch, &root, Some(fixture.join("run.vmstate")));
    let (exit, events) = serve_script(start, Host::probe(), &log, |send| {
        type_line(send, "reset -s")
    });
    let text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert_eq!(exit, Exit::PowerOff, "{events:?} {text}");
    fs::remove_dir_all(scratch).unwrap();
}
