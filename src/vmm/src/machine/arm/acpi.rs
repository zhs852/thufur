use super::super::acpi::{LOADER, Loader, OEM, RSDP, TABLES, ZONE_HIGH, table};
use super::{
    DISTRIBUTOR, ECAM, ECAM_SIZE, HIGH_MMIO_SIZE, MMIO, MMIO_SIZE, PCI_SPI, PIO, PIO_SIZE,
    PMU_INTERRUPT, REDISTRIBUTORS, gsi,
};
use crate::{
    device::system::gic,
    tree::{Dsdt, Tree},
};
use acpi_tables::{
    Aml,
    aml::{
        AddressSpace, AddressSpaceCacheable, Device, EISAName, Memory32Fixed, Name, Package,
        ResourceTemplate, Scope,
    },
};

const HW_REDUCED: u32 = 1 << 20;
const PSCI: u16 = 0b01;
const PSCI_HVC: u16 = 0b11;
/// The GIC's maintenance interrupt, for a guest's own hypervisor.
const MAINTENANCE: u32 = 25;

fn dsdt(cpus: u32, tree: &Tree, high: u64) -> Vec<u8> {
    let mut prt = Vec::new();
    for slot in 0..32u32 {
        for pin in 0..4u32 {
            prt.push((slot << 16 | 0xffff, pin, gsi(PCI_SPI + (slot + pin) % 4)));
        }
    }
    let routes: Vec<_> = prt
        .iter()
        .map(|(address, pin, gsi)| Package::new(vec![address as &dyn Aml, pin, &0u8, gsi]))
        .collect();
    let routes: Vec<&dyn Aml> = routes.iter().map(|route| route as &dyn Aml).collect();
    let last_bus = (ECAM_SIZE >> 20) as u16 - 1;
    let buses = AddressSpace::new_bus_number(0u16, last_bus);
    let ports = AddressSpace::new_io(0u32, PIO_SIZE as u32 - 1, Some(PIO as u32));
    let memory = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        MMIO as u32,
        (MMIO + MMIO_SIZE - 1) as u32,
        None,
    );
    let high = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        high,
        high + HIGH_MMIO_SIZE - 1,
        None,
    );
    let resources = ResourceTemplate::new(vec![&buses, &ports, &memory, &high]);
    let window = Memory32Fixed::new(false, ECAM as u32, ECAM_SIZE as u32);
    let ecam = ResourceTemplate::new(vec![&window]);
    let mut body = Vec::new();
    // Temporaries live to the end of the statement, which serializes them.
    Scope::new(
        "\\_SB_".into(),
        vec![&Device::new(
            "PCI0".into(),
            vec![
                &Name::new("_HID".into(), &EISAName::new("PNP0A08")),
                &Name::new("_CID".into(), &EISAName::new("PNP0A03")),
                &Name::new("_SEG".into(), &0u8),
                &Name::new("_BBN".into(), &0u8),
                &Name::new("_UID".into(), &0u8),
                &Name::new("_CCA".into(), &1u8),
                &Name::new("_CRS".into(), &resources),
                &Name::new("_PRT".into(), &Package::new(routes)),
                &Device::new(
                    "RES0".into(),
                    vec![
                        &Name::new("_HID".into(), &EISAName::new("PNP0C02")),
                        &Name::new("_CRS".into(), &ecam),
                    ],
                ),
            ],
        )],
    )
    .to_aml_bytes(&mut body);
    // Linux registers a processor's device from its ACPI0007 object alone,
    // matched to the MADT by processor UID: without one the processor runs
    // but has no sysfs node, and whatever counts those finds none.
    for cpu in 0..cpus {
        Scope::new(
            "\\_SB_".into(),
            vec![&Device::new(
                format!("C{cpu:03X}").as_str().into(),
                vec![
                    &Name::new("_HID".into(), &"ACPI0007"),
                    &Name::new("_UID".into(), &cpu),
                ],
            )],
        )
        .to_aml_bytes(&mut body);
    }
    for description in tree.descriptions() {
        description.dsdt(&mut body, &Dsdt { gsi });
    }
    table(b"DSDT", 2, &body)
}

fn fadt(el2: bool) -> Vec<u8> {
    let mut body = vec![0; 276 - 36];
    let at = |offset: usize| offset - 36;
    body[at(112)..at(116)].copy_from_slice(&HW_REDUCED.to_le_bytes());
    let boot = if el2 { PSCI } else { PSCI_HVC };
    body[at(129)..at(131)].copy_from_slice(&boot.to_le_bytes());
    // ACPI 6.3.
    body[at(131)] = 3;
    table(b"FACP", 6, &body)
}

fn madt(cpus: u32, el2: bool) -> Vec<u8> {
    let mut body = vec![0; 8];
    // The distributor, GICv3.
    body.extend([0xc, 24, 0, 0]);
    body.extend(0u32.to_le_bytes());
    body.extend(DISTRIBUTOR.to_le_bytes());
    body.extend(0u32.to_le_bytes());
    body.extend([3, 0, 0, 0]);
    for cpu in 0..cpus {
        let mut gicc = vec![0xb, 80, 0, 0];
        gicc.extend(cpu.to_le_bytes());
        gicc.extend(cpu.to_le_bytes());
        // Enabled, with a level-triggered PMU interrupt.
        gicc.extend(1u32.to_le_bytes());
        gicc.extend(0u32.to_le_bytes());
        gicc.extend(PMU_INTERRUPT.to_le_bytes());
        gicc.resize(56, 0);
        gicc.extend(if el2 { MAINTENANCE } else { 0 }.to_le_bytes());
        gicc.resize(68, 0);
        gicc.extend(gic::affinity(cpu).to_le_bytes());
        gicc.resize(80, 0);
        body.extend(gicc);
    }
    // One redistributor range for every vCPU.
    body.extend([0xe, 16, 0, 0]);
    body.extend(REDISTRIBUTORS.to_le_bytes());
    body.extend((cpus * gic::REDISTRIBUTOR_SIZE as u32).to_le_bytes());
    table(b"APIC", 5, &body)
}

fn gtdt() -> Vec<u8> {
    // Level-triggered, active high, always on.
    const FLAGS: u32 = 1 << 2;
    let mut body = u64::MAX.to_le_bytes().to_vec();
    body.extend(0u32.to_le_bytes());
    for gsi in super::TIMERS {
        body.extend(gsi.to_le_bytes());
        body.extend(FLAGS.to_le_bytes());
    }
    body.extend(u64::MAX.to_le_bytes());
    body.extend([0u32, 0].map(u32::to_le_bytes).concat());
    table(b"GTDT", 2, &body)
}

fn mcfg() -> Vec<u8> {
    let mut body = vec![0; 8];
    body.extend(ECAM.to_le_bytes());
    body.extend([0, 0, 0, (ECAM_SIZE >> 20) as u8 - 1, 0, 0, 0, 0]);
    table(b"MCFG", 1, &body)
}

fn tpm2() -> Vec<u8> {
    let mut body = Vec::new();
    // Client platform, no control area, the MMIO (TIS) start method and its
    // empty parameters, and no log area.
    body.extend(0u32.to_le_bytes());
    body.extend(0u64.to_le_bytes());
    body.extend(6u32.to_le_bytes());
    body.extend([0; 12]);
    body.extend(0u32.to_le_bytes());
    body.extend(0u64.to_le_bytes());
    table(b"TPM2", 4, &body)
}

fn spcr(base: u64, interrupt: u32) -> Vec<u8> {
    // An ARM PL011, then its registers as a generic address in memory, 32
    // bits wide and accessed as dwords.
    let mut body = vec![3, 0, 0, 0];
    body.extend([0, 32, 0, 3]);
    body.extend(base.to_le_bytes());
    // An ARM GIC interrupt, with no PC interrupt beside it.
    body.extend([1 << 3, 0]);
    body.extend(interrupt.to_le_bytes());
    // The baud rate as the firmware left it, no parity, one stop bit, no
    // flow control, a VT-UTF8 terminal, and no PCI device behind it.
    body.extend([0, 0, 1, 0, 3, 0]);
    body.extend([0xff, 0xff, 0xff, 0xff, 0, 0, 0]);
    body.extend(0u32.to_le_bytes());
    body.push(0);
    body.extend(0u32.to_le_bytes());
    table(b"SPCR", 2, &body)
}

fn place(table: Vec<u8>, blob: &mut Vec<u8>) -> usize {
    let offset = blob.len();
    blob.extend(table);
    offset
}

pub fn files(
    cpus: u32,
    el2: bool,
    tpm: bool,
    serial: Option<(u64, u32)>,
    tree: &Tree,
    high: u64,
) -> Vec<(String, Vec<u8>)> {
    let mut blob = Vec::new();
    let mut loader = Loader(Vec::new());
    loader.allocate(RSDP, 16, ZONE_HIGH);
    loader.allocate(TABLES, 64, ZONE_HIGH);
    let dsdt = place(dsdt(cpus, tree, high), &mut blob);
    let fadt = place(fadt(el2), &mut blob);
    let others: Vec<usize> = [madt(cpus, el2), gtdt(), mcfg()]
        .into_iter()
        .chain(tpm.then(tpm2))
        .chain(serial.map(|(base, interrupt)| spcr(base, interrupt)))
        .map(|table| place(table, &mut blob))
        .collect();
    let mut entries = vec![fadt];
    entries.extend(others);
    let xsdt = blob.len();
    let mut body = Vec::new();
    for &entry in &entries {
        body.extend((entry as u64).to_le_bytes());
    }
    blob.extend(table(b"XSDT", 1, &body));

    // X_DSDT, then every XSDT entry, relative to the tables until placed.
    blob[fadt + 140..fadt + 148].copy_from_slice(&(dsdt as u64).to_le_bytes());
    loader.pointer(TABLES, TABLES, fadt + 140, 8);
    for index in 0..entries.len() {
        loader.pointer(TABLES, TABLES, xsdt + 36 + 8 * index, 8);
    }
    let mut starts: Vec<usize> = vec![dsdt, fadt];
    starts.extend(&entries[1..]);
    starts.push(xsdt);
    for start in starts {
        let len = u32::from_le_bytes(blob[start + 4..start + 8].try_into().unwrap()) as usize;
        loader.checksum(TABLES, start + 9, start, len);
    }

    let mut rsdp = b"RSD PTR ".to_vec();
    rsdp.push(0);
    rsdp.extend(OEM);
    rsdp.push(2);
    rsdp.extend(0u32.to_le_bytes());
    rsdp.extend(36u32.to_le_bytes());
    rsdp.extend((xsdt as u64).to_le_bytes());
    rsdp.extend([0; 4]);
    loader.pointer(RSDP, TABLES, 24, 8);
    loader.checksum(RSDP, 8, 0, 20);
    loader.checksum(RSDP, 32, 0, 36);
    vec![
        (RSDP.into(), rsdp),
        (TABLES.into(), blob),
        (LOADER.into(), loader.0),
    ]
}
