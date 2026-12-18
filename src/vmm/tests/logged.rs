//! A guest's own stores into two logged memories, as the display's dirty
//! tracking meets them: each store lands and is recorded for its memory alone,
//! a taken page is protected again, and mapping a memory anew at the same
//! address does not leave it writable.
use iced_x86::code_asm::*;
use std::{sync::Arc, thread, time::Duration};
use thufur_vmm::{
    bus::{Bus, Device, Io},
    clock::Clock,
    exec::{
        Access, ArmTranslator, Log, Stop, Stopper, Vcpu, Vm, X86Backend,
        arm::{ArmVm, Config, Granule, Interrupts},
        x86::{self, X86Vm},
    },
    memory::{self, Bytes, GuestAddress, Memory},
};

const RAM: u64 = 0;
const FIRST: u64 = 0x4000;
const SECOND: u64 = 0x8000;
const PROBE: u64 = 0xc000;
const VALUE: u32 = 0x1234_5678;

/// ISB ends each translated block so the probe stops it before the next stage.
const PROGRAM: [u32; 15] = [
    0xd288_0000, // mov x0, #0x4000
    0xd290_0001, // mov x1, #0x8000
    0xd298_0002, // mov x2, #0xc000
    0x528a_cf03, // mov w3, #0x5678
    0x72a2_4683, // movk w3, #0x1234, lsl #16
    0xb900_0003, // str w3, [x0]
    0xb900_0043, // str w3, [x2]
    0xd503_3fdf, // isb
    0xb900_0403, // str w3, [x0, #4]
    0xb900_0023, // str w3, [x1]
    0xb900_0043, // str w3, [x2]
    0xd503_3fdf, // isb
    0xb900_0803, // str w3, [x0, #8]
    0xb900_0043, // str w3, [x2]
    0x1400_0000, // b .
];

struct Probe(Stopper);

impl Device for Probe {
    fn read(&self, _: u64, _: &mut [u8]) {}

    fn write(&self, _: u64, _: &[u8]) {
        self.0.request();
    }
}

fn software_gic() -> Interrupts {
    let gic = thufur_vmm::device::system::gic::Gic::new(1, 32).unwrap();
    Interrupts::Emulated(gic)
}

/// Takes the log's record of its memory's first page.
fn taken<V: Vm>(vm: &V, memory: &Memory, log: &Log) -> u64 {
    let protect = |offset, bytes, writable| vm.protect(memory, offset, bytes, writable);
    log.take(0, log.page(), Some(&protect)).unwrap()[0]
}

#[test]
fn guest_stores_reach_only_their_own_log() {
    arm::<ArmTranslator>(software_gic(), Granule::K4);
}

#[cfg(target_arch = "aarch64")]
#[cfg_attr(windows, ignore = "needs Windows Hypervisor Platform")]
#[test]
fn native_guest_stores_reach_only_their_own_log() {
    #[cfg(target_os = "macos")]
    arm::<thufur_vmm::exec::ArmBackend>(software_gic(), Granule::K16);
    #[cfg(any(windows, target_os = "linux"))]
    arm::<thufur_vmm::exec::ArmBackend>(
        Interrupts::Kernel {
            distributor: 0x0800_0000,
            redistributors: 0x080a_0000,
        },
        Granule::K4,
    );
}

#[test]
fn translated_x86_stores_reach_only_their_own_log() {
    let clock = Arc::new(Clock::paused_at(0));
    let vm = X86Backend::new(
        x86::Config {
            cpus: 1,
            brand: String::new(),
            hz: 2_000_000_000,
            model: x86::Model::X86_64,
            debugger: None,
        },
        None,
        Arc::clone(&clock),
    )
    .unwrap();
    let mut a = CodeAssembler::new(16).unwrap();
    a.mov(eax, VALUE).unwrap();
    for offset in [0, 4, 8] {
        a.mov(dword_ptr((FIRST + offset) as i32), eax).unwrap();
        if offset == 4 {
            // A locked read-modify-write is logged like a plain store.
            a.lock().add(dword_ptr(SECOND as i32), eax).unwrap();
        }
        a.mov(dword_ptr(PROBE as i32), eax).unwrap();
        // The translator checks stop requests at block boundaries.
        let mut next = a.create_label();
        a.jmp(next).unwrap();
        a.set_label(&mut next).unwrap();
    }
    a.hlt().unwrap();
    stores(&*vm, &clock, &a.assemble(RAM).unwrap());
}

fn arm<V: ArmVm>(interrupts: Interrupts, granule: Granule) {
    let clock = Arc::new(Clock::paused_at(0));
    let vm = V::new(
        Config {
            cpus: 1,
            interrupts,
            granule,
            address_bits: 32,
            cycle_mhz: 0,
            pmu_interrupt: 23,
            el2: false,
            el1_start: false,
        },
        Arc::clone(&clock),
    )
    .unwrap();
    let bytes: Vec<u8> = PROGRAM.iter().flat_map(|word| word.to_le_bytes()).collect();
    stores(&vm, &clock, &bytes);
}

fn stores(vm: &impl Vm, clock: &Clock, bytes: &[u8]) {
    let page = vm.page();
    let ram = memory::new(&[(RAM, 0x4000)]).unwrap();
    let first = memory::new(&[(FIRST, page as usize)]).unwrap();
    let second = memory::new(&[(SECOND, page as usize)]).unwrap();
    ram.write_slice(bytes, GuestAddress(RAM)).unwrap();
    vm.map(&ram, Access::ReadWrite).unwrap();
    let (first_log, second_log) = (
        Arc::new(Log::new(page, page)),
        Arc::new(Log::new(page, page)),
    );
    for (memory, log) in [(&first, &first_log), (&second, &second_log)] {
        vm.map_logged(memory, Arc::clone(log)).unwrap();
        let protect = |offset, bytes, writable| vm.protect(memory, offset, bytes, writable);
        log.switch(true, Some(&protect)).unwrap();
    }
    let mmio = Arc::new(Bus::default());
    let stopper = vm.stopper();
    mmio.insert(PROBE, 0x1000, Arc::new(Probe(stopper.clone())))
        .unwrap();
    let mut io = Io::new(&mmio, &Arc::default());
    let mut vcpu = vm.vcpu(0).unwrap();
    vcpu.set_entry(RAM, 0).unwrap();
    // A guest that stops making progress ends the run instead of the test.
    let watchdog = vm.stopper();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        watchdog.request();
    });
    clock.resume();
    let mut stage = || {
        stopper.clear();
        assert_eq!(vcpu.run(&mut io).unwrap(), Stop::Requested);
    };
    let word = |memory: &Memory, address| memory.read_obj::<u32>(GuestAddress(address)).unwrap();

    stage();
    assert_eq!(word(&first, FIRST), VALUE);
    assert_eq!(taken(vm, &first, &first_log), 1);
    assert_eq!(taken(vm, &second, &second_log), 0);

    // The first memory is protected again, and a store to the second leaves
    // its record apart.
    stage();
    assert_eq!(word(&first, FIRST + 4), VALUE);
    assert_eq!(word(&second, SECOND), VALUE);
    assert_eq!(taken(vm, &first, &first_log), 1);
    assert_eq!(taken(vm, &second, &second_log), 1);

    // A BAR off and on again maps the same pages at the same address.
    vm.unmap(&first).unwrap();
    vm.map_logged(&first, Arc::clone(&first_log)).unwrap();
    stage();
    assert_eq!(word(&first, FIRST + 8), VALUE);
    assert_eq!(taken(vm, &first, &first_log), 1);
    assert_eq!(taken(vm, &second, &second_log), 0);
    clock.pause();
}
