const ANCHOR: &str = "etc/smbios/smbios-anchor";
const TABLES: &str = "etc/smbios/smbios-tables";
const MANUFACTURER: &str = "Thufur";
/// The system manufacturer by which systemd and VMware Tools know VMware.
const VMWARE: &str = "VMware, Inc.";
/// A serial number naming VMware, by which Linux on a PC, whose processor
/// does not say it is a hypervisor's, takes the machine as VMware's once
/// its backdoor answers: its display driver then keeps the guest RPC, and
/// with it the virtual vblanks the RPC enables. Linux on ARM64 keeps the RPC
/// without it, so other machines leave the serial number out.
const VMWARE_SERIAL: &str = "VMware-Thufur";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    Thufur,
    Vmware,
    VmwarePc,
}

const SYSTEM: u16 = 0x0100;
const BASEBOARD: u16 = 0x0200;
const CHASSIS: u16 = 0x0300;
const PROCESSOR: u16 = 0x0400;
const MEMORY_ARRAY: u16 = 0x1000;
const MEMORY_DEVICE: u16 = 0x1100;
const MEMORY_MAPPING: u16 = 0x1300;
const BOOT: u16 = 0x2000;
const END: u16 = 0x7f00;
const NONE: u16 = 0xffff;
const NOT_PROVIDED: u16 = 0xfffe;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    Arm64,
    X86 { long_mode: bool },
}

#[derive(Clone, Debug, Default)]
pub struct Processor {
    pub name: String,
    /// The maximum speed in MHz; zero if unknown.
    pub mhz: u16,
}

struct Structure {
    data: Vec<u8>,
    strings: Vec<u8>,
    count: u8,
}

impl Structure {
    fn new(kind: u8, handle: u16) -> Self {
        let mut data = vec![kind, 0];
        data.extend(handle.to_le_bytes());
        Self {
            data,
            strings: Vec::new(),
            count: 0,
        }
    }

    fn byte(&mut self, value: u8) -> &mut Self {
        self.data.push(value);
        self
    }

    fn word(&mut self, value: u16) -> &mut Self {
        self.data.extend(value.to_le_bytes());
        self
    }

    fn dword(&mut self, value: u32) -> &mut Self {
        self.data.extend(value.to_le_bytes());
        self
    }

    fn qword(&mut self, value: u64) -> &mut Self {
        self.data.extend(value.to_le_bytes());
        self
    }

    fn string(&mut self, value: &str) -> &mut Self {
        if value.is_empty() || value.contains('\0') {
            return self.byte(0);
        }
        self.strings.extend(value.as_bytes());
        self.strings.push(0);
        self.count += 1;
        let number = self.count;
        self.byte(number)
    }

    fn finish(&mut self, table: &mut Vec<u8>) {
        self.data[1] = self.data.len() as u8;
        table.extend(&self.data);
        table.extend(&self.strings);
        // The set ends with an extra NUL, or two without strings.
        table.extend(if self.count == 0 { &[0, 0][..] } else { &[0] });
    }
}

fn system(table: &mut Vec<u8>, identity: Identity) {
    Structure::new(1, SYSTEM)
        .string(match identity {
            Identity::Thufur => MANUFACTURER,
            Identity::Vmware | Identity::VmwarePc => VMWARE,
        })
        .string("Thufur Virtual Machine")
        .string("")
        .string(match identity {
            Identity::VmwarePc => VMWARE_SERIAL,
            Identity::Thufur | Identity::Vmware => "",
        })
        .qword(0)
        .qword(0)
        // Woken by the power switch.
        .byte(0x06)
        .string("")
        .string("")
        .finish(table);
}

fn baseboard(table: &mut Vec<u8>) {
    Structure::new(2, BASEBOARD)
        .string(MANUFACTURER)
        .string("Thufur Virtual Motherboard")
        .string("")
        .string("")
        .string("")
        // The hosting board.
        .byte(0x01)
        .string("")
        .word(CHASSIS)
        // A motherboard containing nothing listed.
        .byte(0x0a)
        .byte(0)
        .finish(table);
}

fn chassis(table: &mut Vec<u8>) {
    Structure::new(3, CHASSIS)
        .string(MANUFACTURER)
        // Other.
        .byte(0x01)
        .string("")
        .string("")
        .string("")
        // Boot-up, power supply and thermal state safe, security unknown.
        .byte(0x03)
        .byte(0x03)
        .byte(0x03)
        .byte(0x02)
        .dword(0)
        // Height, power cords and contained elements unspecified.
        .byte(0)
        .byte(0)
        .byte(0)
        .byte(0)
        .string("")
        .finish(table);
}

fn processor(table: &mut Vec<u8>, processor: &Processor, architecture: Architecture, cpus: u32) {
    let count = cpus.min(0xff) as u8;
    // The family, ARMv8 only in the second family field, and whether it is
    // 64-bit capable.
    let (family, family2, wide) = match architecture {
        Architecture::Arm64 => (0xfe, 0x0101, true),
        Architecture::X86 { long_mode } => (0x01, 0x0001, long_mode),
    };
    // Multi-core with more than one.
    let characteristics = if wide { 0x04 } else { 0 } | if cpus > 1 { 0x08 } else { 0 };
    Structure::new(4, PROCESSOR)
        .string("CPU 0")
        // A central processor.
        .byte(0x03)
        .byte(family)
        .string(MANUFACTURER)
        .qword(0)
        .string(&processor.name)
        .byte(0)
        .word(0)
        .word(processor.mhz)
        .word(processor.mhz)
        // Populated and enabled.
        .byte(0x41)
        // Upgrade other.
        .byte(0x01)
        .word(NONE)
        .word(NONE)
        .word(NONE)
        .string("")
        .string("")
        .string("")
        .byte(count)
        .byte(count)
        .byte(count)
        .word(characteristics)
        .word(family2)
        .word(cpus as u16)
        .word(cpus as u16)
        .word(cpus as u16)
        .finish(table);
}

fn memory(table: &mut Vec<u8>, ranges: &[(u64, u64)]) {
    let total: u64 = ranges.iter().map(|&(_, size)| size).sum();
    let kib = total.div_ceil(1024);
    let (capacity, extended) = if kib < 0x8000_0000 {
        (kib as u32, 0)
    } else {
        (0x8000_0000, total)
    };
    Structure::new(16, MEMORY_ARRAY)
        // Other location, system memory, multi-bit ECC.
        .byte(0x01)
        .byte(0x03)
        .byte(0x06)
        .dword(capacity)
        .word(NOT_PROVIDED)
        .word(ranges.len() as u16)
        .qword(extended)
        .finish(table);
    for (index, &(start, size)) in ranges.iter().enumerate() {
        let mib = size.div_ceil(1 << 20);
        let (size_field, extended) = if mib < 0x7fff {
            (mib as u16, 0)
        } else {
            (0x7fff, mib as u32)
        };
        let device = MEMORY_DEVICE + index as u16;
        Structure::new(17, device)
            .word(MEMORY_ARRAY)
            .word(NOT_PROVIDED)
            // Total and data width unknown.
            .word(NONE)
            .word(NONE)
            .word(size_field)
            // A DIMM in no set.
            .byte(0x09)
            .byte(0)
            .string(&format!("DIMM {index}"))
            .string("")
            // RAM of other detail at unknown speed.
            .byte(0x07)
            .word(0x02)
            .word(0)
            .string(MANUFACTURER)
            .string("")
            .string("")
            .string("")
            .byte(0)
            .dword(extended)
            .word(0)
            .word(0)
            .word(0)
            .word(0)
            .finish(table);
        let end = start + size - 1;
        let (first, last) = (start / 1024, end / 1024);
        let (first, last, extended) = if last < u64::from(u32::MAX) {
            (first as u32, last as u32, (0, 0))
        } else {
            (u32::MAX, u32::MAX, (start, end))
        };
        Structure::new(19, MEMORY_MAPPING + index as u16)
            .dword(first)
            .dword(last)
            .word(MEMORY_ARRAY)
            // One device per row.
            .byte(1)
            .qword(extended.0)
            .qword(extended.1)
            .finish(table);
    }
}

pub fn files(
    host: &Processor,
    architecture: Architecture,
    cpus: u32,
    ranges: &[(u64, u64)],
    identity: Identity,
) -> Vec<(String, Vec<u8>)> {
    let mut table = Vec::new();
    system(&mut table, identity);
    baseboard(&mut table);
    chassis(&mut table);
    processor(&mut table, host, architecture, cpus);
    memory(&mut table, ranges);
    // Booted without errors.
    Structure::new(32, BOOT)
        .dword(0)
        .word(0)
        .byte(0)
        .finish(&mut table);
    Structure::new(127, END).finish(&mut table);

    let mut anchor = b"_SM3_".to_vec();
    // Checksum, length, version 3.0, document revision and entry point
    // revision 1; the firmware places the table and fills in its address.
    anchor.extend([0, 0x18, 3, 0, 0, 1, 0]);
    anchor.extend((table.len() as u32).to_le_bytes());
    anchor.extend(0u64.to_le_bytes());
    anchor[5] = 0u8.wrapping_sub(anchor.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)));
    vec![(ANCHOR.into(), anchor), (TABLES.into(), table)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn structure(
        architecture: Architecture,
        identity: Identity,
        kind: u8,
    ) -> (Vec<u8>, Vec<String>) {
        let files = files(
            &Processor::default(),
            architecture,
            1,
            &[(0, 1 << 30)],
            identity,
        );
        let mut table = &files[1].1[..];
        loop {
            let length = usize::from(table[1]);
            let strings = &table[length..];
            let end = strings.windows(2).position(|pair| pair == [0, 0]).unwrap();
            if table[0] == kind {
                let strings = strings[..end]
                    .split(|&b| b == 0)
                    .filter(|string| !string.is_empty())
                    .map(|string| String::from_utf8(string.to_vec()).unwrap())
                    .collect();
                return (table[..length].to_vec(), strings);
            }
            table = &strings[end + 2..];
        }
    }

    fn system(identity: Identity) -> Vec<String> {
        structure(Architecture::Arm64, identity, 1).1
    }

    #[test]
    fn vmware_tools_machines_name_vmware() {
        assert_eq!(
            system(Identity::Thufur),
            [MANUFACTURER, "Thufur Virtual Machine"]
        );
        assert_eq!(system(Identity::Vmware), [VMWARE, "Thufur Virtual Machine"]);
        assert_eq!(
            system(Identity::VmwarePc),
            [VMWARE, "Thufur Virtual Machine", VMWARE_SERIAL]
        );
    }
}
