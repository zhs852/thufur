#![forbid(unsafe_code)]

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub(super) d3d: u32,
    pub(super) svga: u32,
    pub(super) capability: usize,
}

const fn entry(d3d: u32, svga: u32, capability: usize) -> Format {
    Format {
        d3d,
        svga,
        capability,
    }
}

pub(super) const INDEX16: u32 = 101;
pub(super) const INDEX32: u32 = 102;
pub(super) const VERTEX_DATA: u32 = 100;
pub(super) const BUFFER: u32 = 37;

pub(super) const FORMATS: [Format; 28] = [
    entry(22, 1, 32),  // X8R8G8B8
    entry(21, 2, 33),  // A8R8G8B8
    entry(35, 26, 34), // A2R10G10B10
    entry(24, 4, 35),  // X1R5G5B5
    entry(25, 5, 36),  // A1R5G5B5
    entry(26, 6, 37),  // A4R4G4B4
    entry(23, 3, 38),  // R5G6B5
    entry(81, 13, 39), // L16
    entry(51, 14, 40), // A8L8
    entry(28, 32, 41), // A8
    entry(50, 11, 42), // L8
    entry(60, 20, 53), // V8U8
    entry(63, 28, 54), // Q8W8V8U8
    entry(80, 8, 43),  // D16
    entry(75, 9, 44),  // D24S8
    entry(77, 38, 45), // D24X8
    entry(fourcc(b"DXT1"), 15, 46),
    entry(fourcc(b"DXT2"), 16, 47),
    entry(fourcc(b"DXT3"), 17, 48),
    entry(fourcc(b"DXT4"), 18, 49),
    entry(fourcc(b"DXT5"), 19, 50),
    entry(111, 33, 56), // R16F
    entry(114, 34, 57), // R32F
    entry(112, 35, 58), // G16R16F
    entry(115, 36, 59), // G32R32F
    entry(113, 24, 60), // A16B16G16R16F
    entry(116, 25, 61), // A32B32G32R32F
    entry(36, 41, 67),  // A16B16G16R16
];

pub(super) fn find(d3d: u32) -> Option<Format> {
    FORMATS.iter().copied().find(|format| format.d3d == d3d)
}

pub(super) fn operations(capabilities: &[u32], format: Format) -> u32 {
    capabilities.get(format.capability).copied().unwrap_or(0)
}
