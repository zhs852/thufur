pub const TABLES: &str = "etc/acpi/tables";
pub const RSDP: &str = "etc/acpi/rsdp";
pub const LOADER: &str = "etc/table-loader";
pub const OEM: &[u8; 6] = b"THUFUR";
const OEM_TABLE: &[u8; 8] = b"THUFURVM";

pub const ZONE_HIGH: u8 = 1;
pub const ZONE_FSEG: u8 = 2;

/// A table with its header; the loader computes the checksum.
pub fn table(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut data = signature.to_vec();
    data.extend((36 + body.len() as u32).to_le_bytes());
    data.extend([revision, 0]);
    data.extend(OEM);
    data.extend(OEM_TABLE);
    data.extend(1u32.to_le_bytes());
    data.extend(b"TFUR");
    data.extend(1u32.to_le_bytes());
    data.extend(body);
    data
}

pub struct Loader(pub Vec<u8>);

impl Loader {
    fn command(&mut self, kind: u32, fields: &[&[u8]]) {
        let start = self.0.len();
        self.0.extend(kind.to_le_bytes());
        for field in fields {
            self.0.extend(*field);
        }
        self.0.resize(start + 128, 0);
    }

    pub fn allocate(&mut self, file: &str, align: u32, zone: u8) {
        self.command(1, &[&name(file), &align.to_le_bytes(), &[zone]]);
    }

    /// Adds the address of `source` to the `size`-byte field at `offset` in
    /// `destination`.
    pub fn pointer(&mut self, destination: &str, source: &str, offset: usize, size: u8) {
        let offset = offset as u32;
        self.command(
            2,
            &[
                &name(destination),
                &name(source),
                &offset.to_le_bytes(),
                &[size],
            ],
        );
    }

    pub fn checksum(&mut self, file: &str, at: usize, start: usize, len: usize) {
        let fields = [at as u32, start as u32, len as u32].map(u32::to_le_bytes);
        self.command(3, &[&name(file), &fields[0], &fields[1], &fields[2]]);
    }
}

fn name(file: &str) -> [u8; 56] {
    let mut field = [0; 56];
    field[..file.len()].copy_from_slice(file.as_bytes());
    field
}
