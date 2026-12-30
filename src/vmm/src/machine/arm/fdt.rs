//! Device tree for firmware only; guests boot with ACPI, so the tree can
//! expose the PL011 for firmware logs without guests seeing it.
use super::{
    DISTRIBUTOR, ECAM, ECAM_SIZE, HIGH_MMIO_SIZE, MMIO, MMIO_SIZE, PCI_SPI, PIO, PIO_SIZE,
    PMU_INTERRUPT, RAM, REDISTRIBUTORS, UART, high_mmio,
};
use crate::{
    Error, Result,
    device::system::gic,
    tree::{DeviceTree, Tree},
};
use vm_fdt::FdtWriter;

const GIC_PHANDLE: u32 = 1;
const CLOCK_PHANDLE: u32 = 2;
const SPI: u32 = 0;
const PPI: u32 = 1;
const LEVEL_HIGH: u32 = 4;
/// The GIC's maintenance interrupt, for a guest's own hypervisor.
const MAINTENANCE_PPI: u32 = 9;

pub fn build(cpus: u32, memory: u64, el2: bool, tree: &Tree) -> Result<Vec<u8>> {
    write(cpus, memory, el2, tree)
        .map_err(|e| Error::Config(format!("building the device tree: {e}")))
}

fn write(
    cpus: u32,
    memory: u64,
    el2: bool,
    tree: &Tree,
) -> std::result::Result<Vec<u8>, vm_fdt::Error> {
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_string("compatible", "linux,dummy-virt")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("interrupt-parent", GIC_PHANDLE)?;

    let chosen = fdt.begin_node("chosen")?;
    fdt.property_string("stdout-path", &format!("/pl011@{UART:x}"))?;
    fdt.end_node(chosen)?;

    let psci = fdt.begin_node("psci")?;
    fdt.property_string_list(
        "compatible",
        vec!["arm,psci-1.0".into(), "arm,psci-0.2".into()],
    )?;
    fdt.property_string("method", if el2 { "smc" } else { "hvc" })?;
    fdt.end_node(psci)?;

    let node = fdt.begin_node(&format!("memory@{RAM:x}"))?;
    fdt.property_string("device_type", "memory")?;
    fdt.property_array_u64("reg", &[RAM, memory])?;
    fdt.end_node(node)?;

    let node = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    for cpu in 0..cpus {
        let affinity = gic::affinity(cpu);
        let child = fdt.begin_node(&format!("cpu@{affinity:x}"))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "arm,arm-v8")?;
        fdt.property_u32("reg", affinity as u32)?;
        fdt.property_string("enable-method", "psci")?;
        fdt.end_node(child)?;
    }
    fdt.end_node(node)?;

    let node = fdt.begin_node("timer")?;
    fdt.property_string("compatible", "arm,armv8-timer")?;
    let timer: Vec<u32> = super::TIMERS
        .iter()
        .flat_map(|&intid| [PPI, intid - 16, LEVEL_HIGH])
        .collect();
    fdt.property_array_u32("interrupts", &timer)?;
    fdt.property_null("always-on")?;
    fdt.end_node(node)?;

    let node = fdt.begin_node("pmu")?;
    fdt.property_string("compatible", "arm,armv8-pmuv3")?;
    fdt.property_array_u32("interrupts", &[PPI, PMU_INTERRUPT - 16, LEVEL_HIGH])?;
    fdt.end_node(node)?;

    let node = fdt.begin_node(&format!("intc@{DISTRIBUTOR:x}"))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_null("interrupt-controller")?;
    if el2 {
        fdt.property_array_u32("interrupts", &[PPI, MAINTENANCE_PPI, LEVEL_HIGH])?;
    }
    fdt.property_u32("#redistributor-regions", 1)?;
    fdt.property_array_u64(
        "reg",
        &[
            DISTRIBUTOR,
            gic::DISTRIBUTOR_SIZE,
            REDISTRIBUTORS,
            u64::from(cpus) * gic::REDISTRIBUTOR_SIZE,
        ],
    )?;
    fdt.property_phandle(GIC_PHANDLE)?;
    fdt.end_node(node)?;

    let node = fdt.begin_node("apb-pclk")?;
    fdt.property_string("compatible", "fixed-clock")?;
    fdt.property_u32("#clock-cells", 0)?;
    fdt.property_u32("clock-frequency", 24_000_000)?;
    fdt.property_string("clock-output-names", "clk24mhz")?;
    fdt.property_phandle(CLOCK_PHANDLE)?;
    fdt.end_node(node)?;

    let nodes = DeviceTree {
        clock: CLOCK_PHANDLE,
    };
    for description in tree.descriptions() {
        description.device_tree(&mut fdt, &nodes)?;
    }

    let node = fdt.begin_node(&format!("pcie@{MMIO:x}"))?;
    fdt.property_string("compatible", "pci-host-ecam-generic")?;
    fdt.property_string("device_type", "pci")?;
    fdt.property_u32("#address-cells", 3)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("#interrupt-cells", 1)?;
    fdt.property_u32("linux,pci-domain", 0)?;
    fdt.property_array_u32("bus-range", &[0, (ECAM_SIZE >> 20) as u32 - 1])?;
    fdt.property_array_u64("reg", &[ECAM, ECAM_SIZE])?;
    let mut ranges = Vec::new();
    let high = high_mmio(memory);
    for (space, base, size) in [
        (0x0100_0000, 0, PIO_SIZE),
        (0x0200_0000, MMIO, MMIO_SIZE),
        (0x0300_0000, high, HIGH_MMIO_SIZE),
    ] {
        let parent = if space == 0x0100_0000 { PIO } else { base };
        ranges.extend([space, (base >> 32) as u32, base as u32]);
        ranges.extend([(parent >> 32) as u32, parent as u32]);
        ranges.extend([(size >> 32) as u32, size as u32]);
    }
    fdt.property_array_u32("ranges", &ranges)?;
    let mut map = Vec::new();
    for slot in 0..4 {
        for pin in 1..=4 {
            let spi = PCI_SPI + (slot + pin - 1) % 4;
            map.extend([
                slot << 11,
                0,
                0,
                pin,
                GIC_PHANDLE,
                0,
                0,
                SPI,
                spi,
                LEVEL_HIGH,
            ]);
        }
    }
    fdt.property_array_u32("interrupt-map", &map)?;
    fdt.property_array_u32("interrupt-map-mask", &[0x1800, 0, 0, 7])?;
    fdt.property_null("dma-coherent")?;
    fdt.end_node(node)?;

    fdt.end_node(root)?;
    fdt.finish()
}
