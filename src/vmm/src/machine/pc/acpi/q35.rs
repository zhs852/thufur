use super::{Hpet, PM_BASE, Raw, SCI, assemble, described, isa_devices, link, routing};
use crate::{
    device::system::{ich9, ioapic, power},
    machine::acpi::table,
    tree::Tree,
};
use acpi_tables::{
    Aml,
    aml::{
        AddressSpace, AddressSpaceCacheable, Arg, Device, EISAName, IO, If, Memory32Fixed, Method,
        Name, Package, Path, ResourceTemplate, Return, Scope, Store,
    },
};

const LINKS: [&str; ich9::LINES] = [
    "LNKA", "LNKB", "LNKC", "LNKD", "LNKE", "LNKF", "LNKG", "LNKH",
];
const ROUTES: [&str; ich9::LINES] = [
    "PRQA", "PRQB", "PRQC", "PRQD", "PRQE", "PRQF", "PRQG", "PRQH",
];
const LPC_ADDRESS: u32 = 0x001f_0000;
const RESET_REGISTER: u64 = 0xcf9;
const RESET_VALUE: u8 = 0x0f;
/// OVMF's 64-bit PCI window, from the first multiple of its size above RAM.
const HIGH_WINDOW: u64 = 32 << 30;
const WINDOW_TOP: u64 = 0xfebf_ffff;

fn dsdt(low_memory: u64, end_of_ram: u64, ecam: u64, tree: &Tree) -> Vec<u8> {
    let names: Vec<Path> = LINKS.iter().map(|name| Path::new(name)).collect();
    let addresses: Vec<u32> = (0..32).map(|slot| slot << 16 | 0xffff).collect();
    let pins = [0u8, 1, 2, 3];
    let gsis: Vec<u32> = (0..ich9::LINES)
        .map(|line| (ich9::FIRST_PIN + line) as u32)
        .collect();
    let routes = |link: bool| -> Vec<Package<'_>> {
        (1..32u8)
            .flat_map(|slot| (0..4u8).map(move |pin| (slot, pin)))
            .map(|(slot, pin)| {
                let line = ich9::pirq(slot, pin);
                let address = &addresses[usize::from(slot)];
                let pin = &pins[usize::from(pin)];
                match link {
                    true => Package::new(vec![address as &dyn Aml, pin, &names[line], &0u8]),
                    false => Package::new(vec![address as &dyn Aml, pin, &0u8, &gsis[line]]),
                }
            })
            .collect()
    };
    let (pic_routes, apic_routes) = (routes(true), routes(false));
    let package = |routes: &'_ [Package<'_>]| -> Vec<u8> {
        let items: Vec<&dyn Aml> = routes.iter().map(|route| route as &dyn Aml).collect();
        let mut bytes = Vec::new();
        Package::new(items).to_aml_bytes(&mut bytes);
        bytes
    };
    let (pic_routes, apic_routes) = (Raw(package(&pic_routes)), Raw(package(&apic_routes)));
    let picf = Path::new("PICF");
    let (prtp, prta) = (Path::new("PRTP"), Path::new("PRTA"));

    let buses = AddressSpace::new_bus_number(0u16, 0xffu16);
    let config = IO::new(0xcf8, 0xcf8, 1, 8);
    let low_ports = AddressSpace::new_io(0u16, 0x0cf7u16, None);
    let high_ports = AddressSpace::new_io(0x0d00u16, 0xffffu16, None);
    let memory = |first: u64, last: u64| {
        AddressSpace::new_memory(
            AddressSpaceCacheable::NotCacheable,
            true,
            first as u32,
            last as u32,
            None,
        )
    };
    let legacy = AddressSpace::new_memory(
        AddressSpaceCacheable::Cacheable,
        true,
        0xa_0000u32,
        0xb_ffffu32,
        None,
    );
    let below = memory(low_memory, ecam - 1);
    let above = memory(ecam + ich9::ECAM_SIZE, WINDOW_TOP.min(ioapic::BASE - 1));
    let high_base = end_of_ram.next_multiple_of(HIGH_WINDOW);
    let high = AddressSpace::new_memory(
        AddressSpaceCacheable::NotCacheable,
        true,
        high_base,
        high_base + HIGH_WINDOW - 1,
        None,
    );
    let resources = ResourceTemplate::new(vec![
        &buses,
        &config,
        &low_ports,
        &high_ports,
        &legacy,
        &below,
        &above,
        &high,
    ]);
    let isa = {
        let mut children = Vec::new();
        routing("PRQ0", 0x60, &ROUTES[..4], &mut children);
        routing("PRQ1", 0x68, &ROUTES[4..], &mut children);
        children.extend(isa_devices());
        Raw(children)
    };
    // What the chipset decodes and no _CRS above reserves.
    let configuration = Memory32Fixed::new(false, ecam as u32, ich9::ECAM_SIZE as u32);
    let pm_ports = IO::new(PM_BASE as u16, PM_BASE as u16, 1, 0x80);
    let reserved = ResourceTemplate::new(vec![&configuration, &pm_ports]);
    let links = Raw((0..ich9::LINES)
        .flat_map(|index| link(LINKS[index], ROUTES[index], index))
        .collect());
    let mut body = Vec::new();
    Name::new("_S5_".into(), &Package::new(vec![&0u8, &0u8, &0u8, &0u8])).to_aml_bytes(&mut body);
    Name::new("PICF".into(), &0u8).to_aml_bytes(&mut body);
    Method::new("_PIC".into(), 1, false, vec![&Store::new(&picf, &Arg(0))]).to_aml_bytes(&mut body);
    Scope::new(
        "\\_SB_".into(),
        vec![
            &Device::new(
                "PCI0".into(),
                vec![
                    &Name::new("_HID".into(), &EISAName::new("PNP0A08")),
                    &Name::new("_CID".into(), &EISAName::new("PNP0A03")),
                    &Name::new("_ADR".into(), &0u8),
                    // Windows keys every PCI device by this path, so existing
                    // guests keep their drivers only with its value.
                    &Name::new("_UID".into(), &0u8),
                    &Name::new("_CRS".into(), &resources),
                    &Name::new("PRTP".into(), &pic_routes),
                    &Name::new("PRTA".into(), &apic_routes),
                    &Method::new(
                        "_PRT".into(),
                        0,
                        false,
                        vec![
                            &If::new(&picf, vec![&Return::new(&prta)]),
                            &Return::new(&prtp),
                        ],
                    ),
                    &Device::new(
                        "ISA_".into(),
                        vec![&Name::new("_ADR".into(), &LPC_ADDRESS), &isa],
                    ),
                    &Device::new(
                        "RES0".into(),
                        vec![
                            &Name::new("_HID".into(), &EISAName::new("PNP0C02")),
                            &Name::new("_CRS".into(), &reserved),
                        ],
                    ),
                ],
            ),
            &Hpet,
            &links,
        ],
    )
    .to_aml_bytes(&mut body);
    described(tree, &mut body);
    table(b"DSDT", 2, &body)
}

/// An I/O generic address of `bits` at `address`.
fn gas(bits: u8, address: u64) -> [u8; 12] {
    let mut bytes = [0; 12];
    bytes[0] = 1;
    bytes[1] = bits;
    bytes[4..].copy_from_slice(&address.to_le_bytes());
    bytes
}

fn fadt() -> Vec<u8> {
    const GPE: u32 = PM_BASE + 0x20;
    let mut body = vec![0; 244 - 36];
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
    put(80, &GPE.to_le_bytes());
    put(88, &[4, 2, 0, 4, ich9::GPE_SIZE as u8]);
    // No C2 or C3.
    put(96, &[0xff, 0x0f, 0xff, 0x0f]);
    // The RTC's century, then a keyboard controller.
    put(108, &[0x32, 2, 0]);
    // WBINVD, C1 on every processor, a control-method sleep button and the
    // reset register.
    put(112, &(1u32 | 1 << 2 | 1 << 5 | 1 << 10).to_le_bytes());
    put(116, &gas(8, RESET_REGISTER));
    put(128, &[RESET_VALUE]);
    put(148, &gas(32, PM_BASE.into()));
    put(172, &gas(16, u64::from(PM_BASE) + 4));
    put(208, &gas(32, u64::from(PM_BASE) + 8));
    put(220, &gas(8 * ich9::GPE_SIZE as u8, GPE.into()));
    table(b"FACP", 3, &body)
}

fn mcfg(ecam: u64) -> Vec<u8> {
    let mut body = vec![0; 8];
    body.extend(ecam.to_le_bytes());
    // Segment 0, its buses, then a reserved field.
    body.extend([0, 0, 0, 0xff, 0, 0, 0, 0]);
    table(b"MCFG", 1, &body)
}

pub fn files(
    cpus: u32,
    low_memory: u64,
    end_of_ram: u64,
    ecam: u64,
    tpm: bool,
    tree: &Tree,
) -> Vec<(String, Vec<u8>)> {
    let dsdt = dsdt(low_memory, end_of_ram, ecam, tree);
    assemble(cpus, dsdt, fadt(), Some(mcfg(ecam)), tpm)
}
