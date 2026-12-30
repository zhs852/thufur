//! PC ACPI tables using ACPI 1.0 forms for Windows XP compatibility.
pub mod q35;

use super::super::acpi::{LOADER, Loader, OEM, RSDP, TABLES, ZONE_FSEG, ZONE_HIGH, table};
use crate::{
    device::system::{battery, hpet, ioapic, piix, power, uart},
    tree::{Describe, Dsdt, Tree},
};
use acpi_tables::{
    Aml, AmlSink,
    aml::{
        AddressSpace, AddressSpaceCacheable, And, Arg, CreateDWordField, Device, EISAName, Field,
        FieldAccessType, FieldEntry, FieldLockRule, FieldUpdateRule, IO, If, Interrupt,
        Memory32Fixed, Method, MethodCall, Name, OpRegion, OpRegionSpace, Or, Package, Path,
        ResourceTemplate, Return, Scope, Store, ZERO,
    },
};

pub const PM_BASE: u32 = 0x600;
const SCI: u16 = 9;
const LOCAL_APIC: u32 = 0xfee0_0000;
const LINKS: [&str; 4] = ["LNKA", "LNKB", "LNKC", "LNKD"];
const ROUTES: [&str; 4] = ["PRQ0", "PRQ1", "PRQ2", "PRQ3"];
const LINK_IRQS: [u32; 3] = [5, 10, 11];
const LEVEL_IRQS: [u8; 4] = [5, 9, 10, 11];

const TPM_LOG: &str = "etc/tpm/log";
const TPM_LOG_SIZE: usize = 0x1_0000;

const ISA: &str = "\\_SB_.PCI0.ISA_";

const DSDT: Dsdt = Dsdt {
    gsi: std::convert::identity,
};

struct Raw(Vec<u8>);

impl Aml for Raw {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        sink.vec(&self.0);
    }
}

/// An extended interrupt descriptor offering `irqs`, level-triggered, active
/// high and shared.
fn choices(irqs: &[u32]) -> Raw {
    let mut bytes = vec![0x89];
    bytes.extend((2 + 4 * irqs.len() as u16).to_le_bytes());
    bytes.extend([0x09, irqs.len() as u8]);
    for irq in irqs {
        bytes.extend(irq.to_le_bytes());
    }
    Raw(bytes)
}

/// A legacy IRQ descriptor for `irq`, edge-triggered.
fn irq(irq: u8) -> Raw {
    let mask = 1u16 << irq;
    let mut bytes = vec![0x22];
    bytes.extend(mask.to_le_bytes());
    Raw(bytes)
}

/// A DMA descriptor of ISA channel `channel` moving `words` as well as bytes.
fn dma(channel: u8, words: bool) -> Raw {
    Raw(vec![0x2a, 1 << channel, u8::from(words)])
}

fn device(name: &str, id: &str, resources: &[&dyn Aml]) -> Vec<u8> {
    let template = ResourceTemplate::new(resources.to_vec());
    let mut bytes = Vec::new();
    Device::new(
        name.into(),
        vec![
            &Name::new("_HID".into(), &EISAName::new(id)),
            &Name::new("_CRS".into(), &template),
        ],
    )
    .to_aml_bytes(&mut bytes);
    bytes
}

fn link(name: &str, route: &str, index: usize) -> Vec<u8> {
    let route = Path::new(&format!("\\_SB_.PCI0.ISA_.{route}"));
    let prs = choices(&LINK_IRQS);
    let current = Interrupt::new(true, false, false, true, 0);
    let (buffer, value, field) = (Path::new("PRR0"), Path::new("PRRV"), Path::new("PRRI"));
    let mut bytes = Vec::new();
    Device::new(
        name.into(),
        vec![
            &Name::new("_HID".into(), &EISAName::new("PNP0C0F")),
            &Name::new("_UID".into(), &(index as u32)),
            &Name::new("_PRS".into(), &ResourceTemplate::new(vec![&prs])),
            &Method::new(
                "_STA".into(),
                0,
                false,
                vec![
                    &If::new(
                        &And::new(&ZERO, &route, &0x80u8),
                        vec![&Return::new(&0x09u8)],
                    ),
                    &Return::new(&0x0bu8),
                ],
            ),
            &Method::new(
                "_DIS".into(),
                0,
                false,
                vec![&Or::new(&route, &route, &0x80u8)],
            ),
            &Method::new(
                "_CRS".into(),
                0,
                true,
                vec![
                    &Name::new("PRR0".into(), &ResourceTemplate::new(vec![&current])),
                    &CreateDWordField::new(&value, &buffer, &5u8),
                    &Store::new(&value, &And::new(&ZERO, &route, &0x0fu8)),
                    &Return::new(&buffer),
                ],
            ),
            &Method::new(
                "_SRS".into(),
                1,
                true,
                vec![
                    &CreateDWordField::new(&field, &Arg(0), &5u8),
                    &Store::new(&route, &field),
                ],
            ),
        ],
    )
    .to_aml_bytes(&mut bytes);
    bytes
}

fn sci_link() -> Vec<u8> {
    let resource = choices(&[SCI.into()]);
    let mut bytes = Vec::new();
    Device::new(
        "LNKS".into(),
        vec![
            &Name::new("_HID".into(), &EISAName::new("PNP0C0F")),
            &Name::new("_UID".into(), &4u32),
            &Name::new("_STA".into(), &0x0bu8),
            &Name::new("_PRS".into(), &ResourceTemplate::new(vec![&resource])),
            &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&resource])),
            &Method::new("_SRS".into(), 1, false, vec![]),
            &Method::new("_DIS".into(), 0, false, vec![]),
        ],
    )
    .to_aml_bytes(&mut bytes);
    bytes
}

fn isa_devices() -> Vec<u8> {
    let rtc = device("RTC_", "PNP0B00", &[&IO::new(0x70, 0x70, 1, 2), &irq(8)]);
    let keyboard = device(
        "KBD_",
        "PNP0303",
        &[
            &IO::new(0x60, 0x60, 1, 1),
            &IO::new(0x64, 0x64, 1, 1),
            &irq(1),
        ],
    );
    let mouse = device("MOU_", "PNP0F13", &[&irq(12)]);
    let timer = device("TMR_", "PNP0100", &[&IO::new(0x40, 0x40, 1, 4)]);
    let controller = device(
        "PIC_",
        "PNP0000",
        &[
            &IO::new(0x20, 0x20, 1, 2),
            &IO::new(0xa0, 0xa0, 1, 2),
            &IO::new(0x4d0, 0x4d0, 1, 2),
            &irq(2),
        ],
    );
    [rtc, keyboard, mouse, timer, controller].concat()
}

fn routing(region: &str, register: u8, names: &[&str], children: &mut Vec<u8>) {
    let size = names.len() as u8;
    let space = OpRegion::new(region.into(), OpRegionSpace::PCIConfig, &register, &size);
    let fields = Field::new(
        region.into(),
        FieldAccessType::Any,
        FieldLockRule::NoLock,
        FieldUpdateRule::Preserve,
        names
            .iter()
            .map(|route| {
                let name: [u8; 4] = route.as_bytes().try_into().unwrap();
                FieldEntry::Named(name, 8)
            })
            .collect(),
    );
    space.to_aml_bytes(children);
    fields.to_aml_bytes(children);
}

pub struct Com1;

impl Describe for Com1 {
    fn dsdt(&self, aml: &mut Vec<u8>, _: &Dsdt) {
        let (base, irq) = (uart::COM1 as u16, irq(uart::COM1_IRQ));
        let ports = IO::new(base, base, 1, uart::SIZE as u8);
        let port = device("COM1", "PNP0501", &[&ports, &irq]);
        Scope::new(ISA.into(), vec![&Raw(port)]).to_aml_bytes(aml);
    }
}

pub struct Floppy;

impl Describe for Floppy {
    fn dsdt(&self, aml: &mut Vec<u8>, _: &Dsdt) {
        let controller = device(
            "FDC0",
            "PNP0700",
            &[
                &IO::new(0x3f0, 0x3f0, 1, 6),
                &IO::new(0x3f7, 0x3f7, 1, 1),
                &irq(6),
                &dma(2, false),
            ],
        );
        let channels = device(
            "DMAC",
            "PNP0200",
            &[
                &IO::new(0x00, 0x00, 1, 0x10),
                &IO::new(0x80, 0x80, 1, 0x10),
                &IO::new(0xc0, 0xc0, 1, 0x20),
                &dma(4, true),
            ],
        );
        let devices = Raw([controller, channels].concat());
        Scope::new(ISA.into(), vec![&devices]).to_aml_bytes(aml);
    }
}

pub struct Battery(pub u16);

impl Describe for Battery {
    fn dsdt(&self, aml: &mut Vec<u8>, _: &Dsdt) {
        // On the ISA bus, for the root bus's window holds its ports: Windows
        // XP refuses them to a device beside the PCI bus.
        let registers = battery::Acpi::Ports(self.0);
        Scope::new(ISA.into(), vec![&registers]).to_aml_bytes(aml);
        let notify = MethodCall::new(format!("{ISA}.BAT0.BNOT").as_str().into(), vec![]);
        let name = format!("_E{:02X}", power::GPE_BATTERY);
        Scope::new(
            "\\_GPE".into(),
            vec![&Method::new(name.as_str().into(), 0, false, vec![&notify])],
        )
        .to_aml_bytes(aml);
    }
}

struct Hpet;

impl Aml for Hpet {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let window = Memory32Fixed::new(false, hpet::BASE as u32, hpet::SIZE as u32);
        Device::new(
            "HPET".into(),
            vec![
                &Name::new("_HID".into(), &EISAName::new("PNP0103")),
                &Name::new("_UID".into(), &0u8),
                &Name::new("_CRS".into(), &ResourceTemplate::new(vec![&window])),
            ],
        )
        .to_aml_bytes(sink);
    }
}

fn described(tree: &Tree, body: &mut Vec<u8>) {
    for description in tree.descriptions() {
        description.dsdt(body, &DSDT);
    }
}

fn dsdt(low_memory: u64, tree: &Tree) -> Vec<u8> {
    let names: Vec<Path> = LINKS.iter().map(|name| Path::new(name)).collect();
    let mut prt = Vec::new();
    for slot in 1..32u32 {
        for pin in 0..4u32 {
            prt.push((slot << 16 | 0xffff, pin, (slot + 3 + pin) as usize % 4));
        }
    }
    let sci = Path::new("LNKS");
    let routes: Vec<_> = prt
        .iter()
        .map(|(address, pin, line)| {
            // The PM function's INTA is the SCI.
            let target: &dyn Aml = if *address >> 16 == 1 && *pin == 0 {
                &sci
            } else {
                &names[*line]
            };
            Package::new(vec![address as &dyn Aml, pin, target, &0u8])
        })
        .collect();
    let routes: Vec<&dyn Aml> = routes.iter().map(|route| route as &dyn Aml).collect();
    let buses = AddressSpace::new_bus_number(0u16, 0xffu16);
    let config = IO::new(0xcf8, 0xcf8, 1, 8);
    let low_ports = AddressSpace::new_io(0u16, 0x0cf7u16, None);
    let high_ports = AddressSpace::new_io(0x0d00u16, 0xffffu16, None);
    let legacy = AddressSpace::new_memory(
        AddressSpaceCacheable::Cacheable,
        true,
        0xa_0000u32,
        0xb_ffffu32,
        None,
    );
    let window = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        low_memory as u32,
        ioapic::BASE as u32 - 1,
        None,
    );
    let resources = ResourceTemplate::new(vec![
        &buses,
        &config,
        &low_ports,
        &high_ports,
        &legacy,
        &window,
    ]);
    let isa = {
        let mut children = Vec::new();
        routing("P40C", 0x60, &ROUTES, &mut children);
        children.extend(isa_devices());
        Raw(children)
    };
    let links: Vec<u8> = (0..4)
        .flat_map(|index| link(LINKS[index], ROUTES[index], index))
        .chain(sci_link())
        .collect();
    let links = Raw(links);
    let mut body = Vec::new();
    Name::new("_S5_".into(), &Package::new(vec![&0u8, &0u8, &0u8, &0u8])).to_aml_bytes(&mut body);
    Method::new("_PIC".into(), 1, false, vec![]).to_aml_bytes(&mut body);
    Scope::new(
        "\\_SB_".into(),
        vec![
            &Device::new(
                "PCI0".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0A03")),
                    &Name::new("_ADR".into(), &0u8),
                    &Name::new("_UID".into(), &1u8),
                    &Name::new("_CRS".into(), &resources),
                    &Name::new("_PRT".into(), &Package::new(routes)),
                    &Device::new(
                        "ISA_".into(),
                        vec![&Name::new("_ADR".into(), &0x0001_0000u32), &isa],
                    ),
                ],
            ),
            &Hpet,
            &links,
        ],
    )
    .to_aml_bytes(&mut body);
    described(tree, &mut body);
    table(b"DSDT", 1, &body)
}

fn facs() -> Vec<u8> {
    let mut data = b"FACS".to_vec();
    data.extend(64u32.to_le_bytes());
    data.resize(64, 0);
    data
}

fn fadt() -> Vec<u8> {
    let mut body = vec![0; 116 - 36];
    let at = |offset: usize| offset - 36;
    let mut put = |offset: usize, value: &[u8]| {
        body[at(offset)..at(offset) + value.len()].copy_from_slice(value);
    };
    put(46, &SCI.to_le_bytes());
    put(48, &(power::APM as u32).to_le_bytes());
    put(52, &[0xf1, 0xf0]);
    put(56, &PM_BASE.to_le_bytes());
    put(64, &(PM_BASE + 4).to_le_bytes());
    put(76, &(PM_BASE + 8).to_le_bytes());
    put(80, &(piix::GPE as u32).to_le_bytes());
    put(88, &[4, 2, 0, 4, piix::GPE_SIZE as u8]);
    // No C2 or C3.
    put(96, &[0xe9, 0x03, 0xe9, 0x03]);
    // The RTC's century.
    put(108, &[0x32]);
    // WBINVD, C1 on every processor, a control-method sleep button.
    put(112, &(1u32 | 1 << 2 | 1 << 5).to_le_bytes());
    table(b"FACP", 1, &body)
}

fn madt(cpus: u32) -> Vec<u8> {
    let mut body = LOCAL_APIC.to_le_bytes().to_vec();
    // PCAT compatible: the PICs exist.
    body.extend(1u32.to_le_bytes());
    for cpu in 0..cpus {
        body.extend([0, 8, cpu as u8, cpu as u8]);
        body.extend(1u32.to_le_bytes());
    }
    body.extend([1, 12, 0, 0]);
    body.extend((ioapic::BASE as u32).to_le_bytes());
    body.extend(0u32.to_le_bytes());
    // IRQ 0 reaches pin 2.
    body.extend([2, 10, 0, 0]);
    body.extend(2u32.to_le_bytes());
    body.extend(0u16.to_le_bytes());
    for irq in LEVEL_IRQS {
        body.extend([2, 10, 0, irq]);
        body.extend(u32::from(irq).to_le_bytes());
        // Active high, level-triggered.
        body.extend(0x000du16.to_le_bytes());
    }
    // LINT1 of every processor is NMI.
    body.extend([4, 6, 0xff, 0, 0, 1]);
    table(b"APIC", 1, &body)
}

fn hpet_table() -> Vec<u8> {
    let mut body = 0x8086_a201u32.to_le_bytes().to_vec();
    body.extend([0, 0, 0, 0]);
    body.extend(hpet::BASE.to_le_bytes());
    body.extend([0, 0, 0, 0]);
    table(b"HPET", 1, &body)
}

fn tpm2() -> Vec<u8> {
    let mut body = Vec::new();
    // Client platform, no control area, the MMIO (TIS) start method and its
    // empty parameters.
    body.extend(0u32.to_le_bytes());
    body.extend(0u64.to_le_bytes());
    body.extend(6u32.to_le_bytes());
    body.extend([0; 12]);
    body.extend((TPM_LOG_SIZE as u32).to_le_bytes());
    body.extend(0u64.to_le_bytes());
    table(b"TPM2", 4, &body)
}

/// The processors, as ACPI 1.0 `Processor` objects with no P_BLK, so C1
/// only. Windows before Vista installs the idle handler that halts a
/// processor through the driver these load; without them XP's idle loop
/// spins for good.
fn ssdt(cpus: u32) -> Vec<u8> {
    let processors = (0..cpus)
        .flat_map(|cpu| {
            // ExtOpPrefix, ProcessorOp and the package's length.
            let mut op = vec![0x5b, 0x83, 11];
            op.extend(format!("CP{cpu:02X}").bytes());
            op.push(cpu as u8);
            op.extend([0; 5]);
            op
        })
        .collect();
    let mut body = Vec::new();
    Scope::new("\\_PR_".into(), vec![&Raw(processors)]).to_aml_bytes(&mut body);
    table(b"SSDT", 1, &body)
}

fn place(table: Vec<u8>, blob: &mut Vec<u8>) -> usize {
    // The FACS asks for 64 bytes' alignment.
    blob.resize(blob.len().next_multiple_of(64), 0);
    let offset = blob.len();
    blob.extend(table);
    offset
}

pub fn files(cpus: u32, low_memory: u64, tpm: bool, tree: &Tree) -> Vec<(String, Vec<u8>)> {
    let dsdt = dsdt(low_memory, tree);
    assemble(cpus, dsdt, fadt(), None, tpm)
}

fn assemble(
    cpus: u32,
    dsdt: Vec<u8>,
    fadt: Vec<u8>,
    extra: Option<Vec<u8>>,
    with_tpm: bool,
) -> Vec<(String, Vec<u8>)> {
    let mut blob = Vec::new();
    let mut loader = Loader(Vec::new());
    loader.allocate(RSDP, 16, ZONE_FSEG);
    loader.allocate(TABLES, 64, ZONE_HIGH);
    let facs = place(facs(), &mut blob);
    let dsdt = place(dsdt, &mut blob);
    let fadt = place(fadt, &mut blob);
    let mut entries = vec![
        fadt,
        place(madt(cpus), &mut blob),
        place(hpet_table(), &mut blob),
        place(ssdt(cpus), &mut blob),
    ];
    entries.extend(extra.map(|table| place(table, &mut blob)));
    let tpm = with_tpm.then(|| place(tpm2(), &mut blob));
    entries.extend(tpm);
    let mut body = Vec::new();
    for &entry in &entries {
        body.extend((entry as u32).to_le_bytes());
    }
    let rsdt = place(table(b"RSDT", 1, &body), &mut blob);

    // The FADT's FACS and DSDT, then every RSDT entry, relative to the
    // tables until placed.
    blob[fadt + 36..fadt + 40].copy_from_slice(&(facs as u32).to_le_bytes());
    blob[fadt + 40..fadt + 44].copy_from_slice(&(dsdt as u32).to_le_bytes());
    loader.pointer(TABLES, TABLES, fadt + 36, 4);
    loader.pointer(TABLES, TABLES, fadt + 40, 4);
    for index in 0..entries.len() {
        loader.pointer(TABLES, TABLES, rsdt + 36 + 4 * index, 4);
    }
    if let Some(tpm) = tpm {
        loader.allocate(TPM_LOG, 1, ZONE_HIGH);
        // The log area's address, the table's last field.
        loader.pointer(TABLES, TPM_LOG, tpm + 68, 8);
    }
    let mut starts: Vec<usize> = vec![dsdt];
    starts.extend(&entries);
    starts.push(rsdt);
    for start in starts {
        let len = u32::from_le_bytes(blob[start + 4..start + 8].try_into().unwrap()) as usize;
        loader.checksum(TABLES, start + 9, start, len);
    }

    let mut rsdp = b"RSD PTR ".to_vec();
    rsdp.push(0);
    rsdp.extend(OEM);
    rsdp.push(0);
    rsdp.extend((rsdt as u32).to_le_bytes());
    loader.pointer(RSDP, TABLES, 16, 4);
    loader.checksum(RSDP, 8, 0, 20);
    let mut files = vec![
        (RSDP.into(), rsdp),
        (TABLES.into(), blob),
        (LOADER.into(), loader.0),
    ];
    if tpm.is_some() {
        files.push((TPM_LOG.into(), vec![0; TPM_LOG_SIZE]));
    }
    files
}
