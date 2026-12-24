//! SeaBIOS boots both i440FX and Q35. The format 1 fixtures resume while
//! the boot sector waits on the BIOS timer. `make check-vmm` builds the
//! required firmware.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "common/gdb.rs"]
mod gdb;
#[path = "common/log.rs"]
mod log;
#[path = "../../../tests/paths.rs"]
mod paths;
use iced_x86::code_asm::*;
use log::Log;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_vmm::{
    bus::Device,
    control::Board,
    device::system::{
        battery::Status,
        i8042::{I8042, Outputs},
        pic::{Pic, Ports},
    },
    exec::{Stop, x86::Model},
    host::serial::Port,
    irq::Line,
    machine::{
        Boot, Network, NetworkModel, Nic, Pci, SoundModel,
        pc::{Chipset, Config, Machine},
        smbios::Processor,
    },
};
use thufur_vmm_protocol::{Floppy, FloppyDrive};

#[derive(Clone, Default)]
struct Wire(Arc<AtomicBool>, Arc<AtomicU32>);

impl Line for Wire {
    fn set(&self, level: bool) {
        if level && !self.0.swap(level, SeqCst) {
            self.1.fetch_add(1, SeqCst);
        }
        self.0.store(level, SeqCst);
    }
}

impl Wire {
    fn high(&self) -> bool {
        self.0.load(SeqCst)
    }

    fn rises(&self) -> u32 {
        self.1.load(SeqCst)
    }
}

/// Initializes the PICs as a BIOS does, with vectors at `base`.
fn initialize(master: &Ports, slave: &Ports, base: u8) {
    for (chip, base, cascade) in [(master, base, 4), (slave, base + 8, 2)] {
        chip.write(0, &[0x11]);
        chip.write(1, &[base]);
        chip.write(1, &[cascade]);
        chip.write(1, &[1]);
        chip.write(1, &[0]);
    }
}

#[test]
fn coalesced_timer_edges_return_only_where_asked() {
    for (reinject, expected) in [(false, 1), (true, 3)] {
        let output = Wire::default();
        let pic = Pic::new(Box::new(output.clone()), reinject);
        let (master, slave) = (Ports(Arc::clone(&pic), 0), Ports(Arc::clone(&pic), 1));
        initialize(&master, &slave, 0x20);
        for _ in 0..3 {
            pic.set(0, true);
            pic.set(0, false);
        }
        let mut taken = 0;
        while output.high() {
            assert_eq!(pic.acknowledge(), 0x20);
            master.write(0, &[0x20]);
            taken += 1;
        }
        assert_eq!(taken, expected);
    }
}

#[derive(Clone, Default)]
struct Gates(Arc<Mutex<Vec<&'static str>>>);

impl Outputs for Gates {
    fn a20(&self, enabled: bool) {
        self.0
            .lock()
            .unwrap()
            .push(if enabled { "on" } else { "off" });
    }

    fn reset(&self) {
        self.0.lock().unwrap().push("reset");
    }
}

fn read(keyboard: &I8042) -> u8 {
    let mut byte = [0];
    keyboard.read(0, &mut byte);
    byte[0]
}

#[test]
fn the_keyboard_controller_translates_and_gates() {
    let (line, mouse, gates) = (Wire::default(), Wire::default(), Gates::default());
    let keyboard = I8042::new(
        Box::new(line.clone()),
        Box::new(mouse),
        Box::new(gates.clone()),
    );
    // Translation on: A's make and break, then an extended key's.
    keyboard.write(1, &[0x60]);
    keyboard.write(0, &[0x41]);
    keyboard.key(0x04, true);
    keyboard.key(0x04, false);
    keyboard.key(0x52, true);
    let rises = line.rises();
    assert_eq!(read(&keyboard), 0x1e);
    assert_eq!(read(&keyboard), 0x9e);
    assert_eq!(read(&keyboard), 0xe0);
    assert_eq!(read(&keyboard), 0x48);
    assert_eq!(line.rises(), rises + 3, "each byte has its own edge");
    // Translation off: scan set 2's break prefix.
    keyboard.write(1, &[0x60]);
    keyboard.write(0, &[0x01]);
    keyboard.key(0x04, false);
    assert_eq!(read(&keyboard), 0xf0);
    assert_eq!(read(&keyboard), 0x1c);
    // A controller answer, and the output port's lines.
    keyboard.write(1, &[0xaa]);
    assert_eq!(read(&keyboard), 0x55);
    keyboard.write(1, &[0xdd]);
    keyboard.write(1, &[0xfe]);
    assert_eq!(*gates.0.lock().unwrap(), ["off", "reset"]);
    // The mouse reports only once enabled, with Y upward, in packets that
    // move at most 255.
    let mouse_write = |value: u8| {
        keyboard.write(1, &[0xd4]);
        keyboard.write(0, &[value]);
        assert_eq!(read(&keyboard), 0xfa);
    };
    keyboard.mouse(1, 1, 0, 0);
    mouse_write(0xf4);
    keyboard.mouse(300, -2, 0, 1);
    let packets: Vec<u8> = (0..6).map(|_| read(&keyboard)).collect();
    assert_eq!(packets, [0x09, 255, 2, 0x09, 45, 0]);
    // Sample rates 200, 100 and 80 turn on the wheel, toward the user.
    for rate in [200, 100, 80] {
        mouse_write(0xf3);
        mouse_write(rate);
    }
    mouse_write(0xf2);
    assert_eq!(read(&keyboard), 3);
    keyboard.mouse(-1, 0, 1, 0);
    let packet: Vec<u8> = (0..4).map(|_| read(&keyboard)).collect();
    assert_eq!(packet, [0x18, 0xff, 0, 0xff]);
    // Turns short of a detent add up to one.
    keyboard.scroll(-70);
    keyboard.scroll(-70);
    let packet: Vec<u8> = (0..4).map(|_| read(&keyboard)).collect();
    assert_eq!(packet, [0x08, 0, 0, 1]);
}

const BOOTED: &[u8] = b"THUFUR FLOPPY BOOTED\n\0";
const FAILED: &[u8] = b"THUFUR BOOT FAILED\n\0";
/// The second sector, which the boot sector reads from the floppy disk,
/// and the third, which it reads from the hard disk.
const FLOPPY_READ: &[u8] = b"THUFUR FLOPPY READ\n\0";
const DISK_READ: &[u8] = b"THUFUR DISK READ\n\0";
/// The BIOS timer's ticks, at 18.2 Hz, that the boot sector waits.
const TICKS: u16 = 36;

/// A 1.44 MB image whose boot sector writes "THUFUR FLOPPY BOOTED" to the
/// BIOS's debug port, waits `TICKS` timer ticks, writes the second sector
/// of the floppy disk and then the third of the first hard disk, read
/// through the BIOS, and powers off through the ACPI registers at the
/// address SeaBIOS gives both chipsets.
fn boot_image(model: Model) -> Vec<u8> {
    const ORIGIN: u16 = 0x7c00;
    const TEXT: u16 = 0x180;
    const BUFFER: u16 = 0x8000;
    const BIOS_TICKS: u64 = 0x46c;
    let mut a = CodeAssembler::new(16).unwrap();
    let (mut wait, mut pending, mut print, mut next, mut done, mut failed, mut halt) = (
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
        a.create_label(),
    );
    a.cli().unwrap();
    a.xor(ax, ax).unwrap();
    a.mov(ds, ax).unwrap();
    a.mov(es, ax).unwrap();
    a.mov(ss, ax).unwrap();
    a.mov(sp, u32::from(ORIGIN)).unwrap();
    a.sti().unwrap();
    a.mov(si, u32::from(ORIGIN + TEXT)).unwrap();
    a.call(print).unwrap();
    a.mov(bx, word_ptr(BIOS_TICKS)).unwrap();
    a.set_label(&mut wait).unwrap();
    a.hlt().unwrap();
    a.mov(ax, word_ptr(BIOS_TICKS)).unwrap();
    a.sub(ax, bx).unwrap();
    a.cmp(ax, u32::from(TICKS)).unwrap();
    a.jb(wait).unwrap();
    // Halt with the timer's interrupt already pending at the PIC.
    a.cli().unwrap();
    a.mov(al, 0x0a).unwrap();
    a.out(0x20, al).unwrap();
    a.set_label(&mut pending).unwrap();
    a.in_(al, 0x20).unwrap();
    a.test(al, 1).unwrap();
    a.jz(pending).unwrap();
    a.sti().unwrap();
    a.hlt().unwrap();
    // Check the guest's long-mode bit after resume, particularly on a
    // 64-bit host running the P6.
    a.mov(eax, 0x8000_0001u32).unwrap();
    a.cpuid().unwrap();
    a.bt(edx, 29).unwrap();
    match model {
        Model::P6 => a.jc(failed),
        Model::X86_64 => a.jnc(failed),
    }
    .unwrap();
    // INT 13h's read of one sector by CHS: the floppy's second, then the
    // hard disk's third.
    for (sector, drive) in [(2, 0), (3, 0x80)] {
        a.mov(ax, 0x0201).unwrap();
        a.mov(cx, sector).unwrap();
        a.mov(dx, drive).unwrap();
        a.mov(bx, u32::from(BUFFER)).unwrap();
        a.int(0x13).unwrap();
        a.jc(failed).unwrap();
        a.mov(si, u32::from(BUFFER)).unwrap();
        a.call(print).unwrap();
    }
    // S5 in PM1a_CNT.
    a.mov(dx, 0x604).unwrap();
    a.mov(ax, 0x2000).unwrap();
    a.out(dx, ax).unwrap();
    a.jmp(halt).unwrap();
    a.set_label(&mut failed).unwrap();
    a.mov(si, u32::from(ORIGIN + TEXT) + BOOTED.len() as u32)
        .unwrap();
    a.call(print).unwrap();
    a.set_label(&mut halt).unwrap();
    a.cli().unwrap();
    a.hlt().unwrap();
    a.jmp(halt).unwrap();
    a.set_label(&mut print).unwrap();
    a.mov(dx, 0x402).unwrap();
    a.set_label(&mut next).unwrap();
    a.lodsb().unwrap();
    a.test(al, al).unwrap();
    a.jz(done).unwrap();
    a.out(dx, al).unwrap();
    a.jmp(next).unwrap();
    a.set_label(&mut done).unwrap();
    a.ret().unwrap();
    let code = a.assemble(ORIGIN.into()).unwrap();
    assert!(code.len() <= TEXT.into());

    let mut image = vec![0; 1_474_560];
    let mut put = |at: usize, bytes: &[u8]| image[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &code);
    put(TEXT.into(), &[BOOTED, FAILED].concat());
    put(510, &[0x55, 0xaa]);
    put(512, FLOPPY_READ);
    put(1024, DISK_READ);
    image
}

fn boot_floppy() -> PathBuf {
    let path = std::env::temp_dir().join(format!("thufur-floppy-{}.img", std::process::id()));
    fs::write(&path, boot_image(Model::X86_64)).unwrap();
    path
}

/// A SeaBIOS machine of two vCPUs and 64 MiB on `chipset`, with `floppy`
/// in drive A: and booted first.
fn config(chipset: Chipset, model: Model, floppy: Option<PathBuf>, log: &Log) -> Config {
    let boot = match floppy {
        Some(_) => vec![Boot::Floppy, Boot::Optical],
        None => Vec::new(),
    };
    Config {
        model,
        chipset,
        cpus: 2,
        memory: 64 << 20,
        firmware: paths::firmware().join("bios-x86.bin"),
        variables: None,
        secure_boot: false,
        disks: Vec::new(),
        removable: None,
        optical: None,
        floppy: floppy.map(|image| Floppy {
            drive: FloppyDrive::Hd35,
            image: Some(image),
        }),
        boot,
        zone: 0,
        processor: Processor::default(),
        devices: Vec::new(),
        tpm: None,
        battery: None,
        blackberry: false,
        boot_device: None,
        kernel: None,
        vmport: None,
        tools: None,
        notice: Arc::new(|_| {}),
        gdb: None,
        log: Box::new(log.clone()),
        serial: None,
    }
}

/// What SeaBIOS logs up to its boot devices on `chipset`, with `floppy`
/// in drive A: and booted first.
fn seabios_log(chipset: Chipset, model: Model, floppy: Option<PathBuf>) -> String {
    let log = Log::default();
    let machine =
        Machine::new(config(chipset, model, floppy, &log)).expect("the BIOS needs make firmware");
    let control = machine.control();
    let watched = log.clone();
    let quit = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let text = String::from_utf8_lossy(&watched.bytes()).into_owned();
            let ended = ["No bootable device", "THUFUR FLOPPY BOOTED"]
                .iter()
                .any(|end| text.contains(end));
            if ended || Instant::now() > deadline {
                control.quit().unwrap();
                return text;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    machine.run().unwrap();
    quit.join().unwrap()
}

#[test]
#[ignore = "needs make firmware"]
fn seabios_reaches_its_boot_devices() {
    let text = seabios_log(Chipset::I440fx, Model::P6, None);
    for line in [
        "PCI: init bdf=00:01.1 id=8086:7010",
        "PCI: init bdf=00:01.3 id=8086:7113",
        "PCI: init bdf=00:06.0 id=8086:7020",
        "Using pmtimer, ioport 0x608",
        "Found 2 cpu(s)",
        "table(50434146)",
        "DVD/CD [ata1-0: Thufur DVD-ROM",
        "No bootable device",
    ] {
        assert!(text.contains(line), "{line} is not in\n{text}");
    }
}

/// Q35 with a floppy disk in drive A:, which the bootorder file puts first
/// and SeaBIOS reads through the controller and DMA channel 2.
#[test]
#[ignore = "needs make firmware"]
fn seabios_finds_the_q35_chipset_and_boots_a_floppy() {
    let image = boot_floppy();
    let text = seabios_log(Chipset::Q35, Model::X86_64, Some(image.clone()));
    std::fs::remove_file(image).unwrap();
    for line in [
        "PCI: init bdf=00:1f.0 id=8086:2918",
        "PCI: init bdf=00:1f.2 id=8086:2922",
        "PCI: init bdf=00:1d.7 id=8086:293a",
        "PCI: init bdf=00:04.0 id=1b36:000d",
        "XHCI init: regs",
        "Using pmtimer, ioport 0x608",
        "Found 2 cpu(s)",
        "DVD/CD [AHCI/2: Thufur DVD-ROM",
        "1: /pci@i0cf8/isa@1f/fdc@03f0/floppy@0",
        "Booting from Floppy...",
        "THUFUR FLOPPY BOOTED",
    ] {
        assert!(text.contains(line), "{line} is not in\n{text}");
    }
}

/// The format 1 machine of `chipset`, whose images and TPM state are in
/// `scratch`. Between them the two carry every section a PC has apart
/// from the display's and OVMF's flash, which the ARM64 board's carries:
/// i440FX has the P6, PIIX IDE, PCnet, the RTL8139,
/// AC'97, the ES1371, the serial port and the battery; Q35 has two x86-64
/// vCPUs, AHCI, the xHCI, VMXNET3, HDA, the TPM and the Thufur Tools
/// carrier; both have the floppy drive and its DMA.
fn format_1_config(chipset: Chipset, scratch: &Path, log: &Log) -> Config {
    let floppy = Some(scratch.join("floppy.img"));
    let nic = |last| Nic {
        mac: [0x52, 0x54, 0, 0x12, 0x34, last],
        network: Network::User(Default::default()),
        capture: None,
    };
    let base = match chipset {
        Chipset::I440fx => Config {
            cpus: 1,
            devices: vec![
                Pci::Network(NetworkModel::Pcnet, nic(0x56)),
                Pci::Network(NetworkModel::Rtl8139, nic(0x57)),
                Pci::Sound(SoundModel::Ac97, None),
                Pci::Sound(SoundModel::Es1371, None),
            ],
            serial: Some(Port::new(Box::new(io::sink()))),
            battery: Some(Status {
                present: true,
                online: true,
                charging: false,
                critical: false,
                percent: 100,
            }),
            ..config(chipset, Model::P6, floppy, log)
        },
        Chipset::Q35 => Config {
            devices: vec![
                Pci::Network(NetworkModel::Vmxnet3, nic(0x56)),
                Pci::Sound(SoundModel::Hda, None),
            ],
            tpm: Some(scratch.join("tpm")),
            tools: Some(scratch.join("tools")),
            ..config(chipset, Model::X86_64, floppy, log)
        },
    };
    Config {
        // The least RAM a PC takes, which SeaBIOS boots in.
        memory: 2 << 20,
        disks: vec![scratch.join("disk.img")],
        ..base
    }
}

fn boot_disks(scratch: &Path, model: Model) {
    let image = boot_image(model);
    for disk in ["floppy.img", "disk.img"] {
        fs::write(scratch.join(disk), &image).unwrap();
    }
}

fn wait_for(log: &Log, text: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !String::from_utf8_lossy(&log.bytes()).contains(text) {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

fn save_during_boot(machine: impl Board, log: &Log, scratch: &Path) {
    let (control, watched, saved) = (machine.control(), log.clone(), scratch.join("saved"));
    let saving = thread::spawn(move || {
        let booted = wait_for(&watched, "THUFUR FLOPPY BOOTED");
        let result = booted.then(|| control.save(saved));
        control.quit().unwrap();
        result
    });
    let stop = machine.run().unwrap();
    let text = String::from_utf8_lossy(&log.bytes()).into_owned();
    assert_eq!(stop, Stop::Requested, "{text}");
    saving.join().unwrap().expect(&text).unwrap();
}

/// Boots the format 1 machine of `chipset` and saves it into `fixture`
/// while its boot sector waits, at zstd's level 19.
fn write_format_1(chipset: Chipset, scratch: &Path, fixture: &Path) {
    let log = Log::default();
    let machine = Machine::new(format_1_config(chipset, scratch, &log)).unwrap();
    save_during_boot(machine, &log, scratch);
    fs::create_dir_all(fixture).unwrap();
    let state = zstd::stream::decode_all(fs::File::open(scratch.join("saved")).unwrap()).unwrap();
    let mut stream =
        zstd::stream::Encoder::new(fs::File::create(fixture.join("run.vmstate")).unwrap(), 19)
            .unwrap();
    stream.include_checksum(true).unwrap();
    stream.write_all(&state).unwrap();
    stream.finish().unwrap();
    if chipset == Chipset::Q35 {
        fs::copy(scratch.join("tpm"), fixture.join("tpm")).unwrap();
    }
}

/// Restores the format 1 machine of `chipset` from `tests/formats/1/name`,
/// every device's section read whole, in the middle of its boot sector's
/// wait: the timer goes on ticking, the floppy and hard disk read through
/// the restored controllers, and the guest powers off. Before the first
/// release, `THUFUR_WRITE_FIXTURES` saves the machine anew first.
fn format_1_continues(chipset: Chipset, name: &str) {
    let fixture = paths::root().join("tests/formats/1").join(name);
    let scratch = std::env::temp_dir().join(format!("thufur-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).unwrap();
    let log = Log::default();
    let config = format_1_config(chipset, &scratch, &log);
    boot_disks(&scratch, config.model);
    if std::env::var_os("THUFUR_WRITE_FIXTURES").is_some() {
        write_format_1(chipset, &scratch, &fixture);
    }
    // The TPM's state changes as the machine runs.
    if chipset == Chipset::Q35 {
        fs::copy(fixture.join("tpm"), scratch.join("tpm")).unwrap();
    }
    let machine = Machine::new(config).unwrap();
    continue_boot(machine, &log, &fixture.join("run.vmstate"));
    fs::remove_dir_all(scratch).unwrap();
}

fn continue_boot(machine: impl Board, log: &Log, saved: &Path) {
    machine.restore(saved).unwrap();
    let control = machine.control();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(30));
        let _ = control.quit();
    });
    let stop = machine.run().unwrap();
    let text = String::from_utf8_lossy(&log.bytes()).into_owned();
    assert_eq!(stop, Stop::PowerOff, "{text}");
    assert_eq!(text, "THUFUR FLOPPY READ\nTHUFUR DISK READ\n");
}

#[cfg(all(any(target_os = "linux", windows), target_arch = "x86_64"))]
#[test]
#[ignore = "needs make firmware and hardware virtualization"]
fn native_pc_resumes_both_cpus_and_its_interrupt_controllers() {
    use thufur_vmm::{exec::X86Accelerator, machine::pc::Pc};
    let scratch = std::env::temp_dir().join(format!("thufur-native-pc-{}", std::process::id()));
    for chipset in [Chipset::I440fx, Chipset::Q35] {
        fs::create_dir(&scratch).unwrap();
        let config = |log| Config {
            cpus: 2,
            ..format_1_config(chipset, &scratch, log)
        };
        let log = Log::default();
        let initial = config(&log);
        boot_disks(&scratch, initial.model);
        save_during_boot(Pc::<X86Accelerator>::new(initial).unwrap(), &log, &scratch);
        assert!(String::from_utf8_lossy(&log.bytes()).contains("Found 2 cpu(s)"));
        if chipset == Chipset::I440fx {
            let mut changed = config(&log);
            changed.model = Model::X86_64;
            let other = Pc::<X86Accelerator>::new(changed).unwrap();
            assert!(matches!(
                other.restore(&scratch.join("saved")),
                Err(thufur_vmm::Error::State(reason)) if reason.contains("different native CPU")
            ));
        }
        let log = Log::default();
        let machine = Pc::<X86Accelerator>::new(config(&log)).unwrap();
        continue_boot(machine, &log, &scratch.join("saved"));
        fs::remove_dir_all(&scratch).unwrap();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "needs make firmware and KVM"]
fn native_pc_debugs_a_boot_sector_on_two_cpus() {
    use thufur_vmm::{exec::X86Accelerator, machine::pc::Pc};
    const GATE: u64 = 0x7d80;
    let mut a = CodeAssembler::new(16).unwrap();
    let (mut wait, mut hardware, mut software) =
        (a.create_label(), a.create_label(), a.create_label());
    a.xor(ax, ax).unwrap();
    a.mov(ds, ax).unwrap();
    a.fninit().unwrap();
    a.fld1().unwrap();
    a.mov(dx, 0x402).unwrap();
    for byte in BOOTED {
        a.mov(al, u32::from(*byte)).unwrap();
        a.out(dx, al).unwrap();
    }
    // Wait on the BIOS timer until the debugger opens the gate.
    a.sti().unwrap();
    a.set_label(&mut wait).unwrap();
    a.hlt().unwrap();
    a.cmp(byte_ptr(GATE), 0).unwrap();
    a.je(wait).unwrap();
    a.cli().unwrap();
    a.int3().unwrap();
    a.set_label(&mut hardware).unwrap();
    a.inc(ax).unwrap();
    a.inc(ax).unwrap();
    a.set_label(&mut software).unwrap();
    a.mov(dx, 0x604).unwrap();
    a.mov(ax, 0x2000).unwrap();
    a.out(dx, ax).unwrap();
    let mut handler = a.create_label();
    a.set_label(&mut handler).unwrap();
    a.inc(byte_ptr(GATE)).unwrap();
    a.iret().unwrap();
    let code = a
        .assemble_options(
            0x7c00,
            iced_x86::BlockEncoderOptions::RETURN_NEW_INSTRUCTION_OFFSETS,
        )
        .unwrap();
    let handler = code.label_ip(&handler).unwrap() as u32;
    let hw = code.label_ip(&hardware).unwrap();
    let sw = code.label_ip(&software).unwrap();
    let mut image = vec![0; 1_474_560];
    image[..code.inner.code_buffer.len()].copy_from_slice(&code.inner.code_buffer);
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let scratch = std::env::temp_dir().join(format!("thufur-native-gdb-{}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    let floppy = scratch.join("floppy.img");
    fs::write(&floppy, image).unwrap();
    let port = 40000 + (std::process::id() % 20000) as u16;
    let log = Log::default();
    let pc = |gdb| {
        Pc::<X86Accelerator>::new(Config {
            memory: 2 << 20,
            gdb,
            ..config(Chipset::Q35, Model::X86_64, Some(floppy.clone()), &log)
        })
        .unwrap()
    };
    save_during_boot(pc(None), &log, &scratch);
    let machine = pc(Some(format!("tcp:127.0.0.1:{port}")));
    machine.restore(&scratch.join("saved")).unwrap();
    let control = machine.control();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(60));
        let _ = control.quit();
    });
    thread::scope(|scope| {
        let running = scope.spawn(|| machine.run().unwrap());
        let mut client = gdb::Client::connect(port);
        assert_eq!(client.ask("qfThreadInfo"), "m1,2");
        assert_eq!(client.ask("Hg2"), "OK");
        let other = client.rip();
        assert_eq!(client.ask("Hg1"), "OK");
        assert_eq!(client.ask("Z0,fffffff0,1"), "E01");
        assert_eq!(client.ask(&format!("Z1,{hw:x},1")), "OK");
        assert_eq!(client.ask(&format!("Z0,{sw:x},1")), "OK");
        // Vector 3 must still receive the guest's own INT3.
        assert_eq!(
            client.ask(&format!("Mc,4:{:08x}", handler.swap_bytes())),
            "OK"
        );
        assert_eq!(client.ask(&format!("M{GATE:x},1:01")), "OK");
        assert_eq!(client.ask("c"), "T05thread:1;");
        assert_eq!(client.rip(), hw);
        assert_eq!(client.ask(&format!("m{GATE:x},1")), "02");
        client.check_registers();
        assert_eq!(client.ask("vCont;s:1"), "T05thread:1;");
        assert_eq!(client.rip(), hw + 1);
        assert_eq!(client.ask("Hg2"), "OK");
        assert_eq!(client.rip(), other);
        assert_eq!(client.ask("Hg1"), "OK");
        assert_eq!(client.ask("c"), "T05thread:1;");
        assert_eq!(client.rip(), sw);
        assert_eq!(client.ask(&format!("m{sw:x},3")), "ba0406");
        // Keep the current breakpoint installed across a continue.
        assert_eq!(client.ask(&format!("Z0,{:x},1", sw + 3)), "OK");
        assert_eq!(client.ask("c"), "T05thread:1;");
        assert_eq!(client.rip(), sw + 3);
        assert_eq!(client.ask("D"), "OK");
        assert_eq!(running.join().unwrap(), Stop::PowerOff);
    });
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
#[ignore = "needs make firmware"]
fn a_format_1_i440fx_machine_continues() {
    format_1_continues(Chipset::I440fx, "i440fx");
}

#[test]
#[ignore = "needs make firmware"]
fn a_format_1_q35_machine_continues() {
    format_1_continues(Chipset::Q35, "q35");
}
