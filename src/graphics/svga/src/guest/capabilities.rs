#![forbid(unsafe_code)]
use op::{AUTOGEN_MIPMAP as AUTOGEN, SRGB_READ, SRGB_WRITE, VERTEX_TEXTURE};

/// A format record's operations (`SVGA3DFORMAT_OP_*`).
pub mod op {
    pub const TEXTURE: u32 = 1;
    pub const VOLUME_TEXTURE: u32 = 1 << 1;
    pub const CUBE_TEXTURE: u32 = 1 << 2;
    pub const OFFSCREEN_RENDER_TARGET: u32 = 1 << 3;
    pub const SAME_FORMAT_RENDER_TARGET: u32 = 1 << 4;
    pub const DEPTH_STENCIL: u32 = 1 << 6;
    pub const DEPTH_STENCIL_WITH_ANY_COLOR: u32 = 1 << 7;
    pub const SAME_FORMAT_UP_TO_ALPHA_RENDER_TARGET: u32 = 1 << 8;
    pub const SRGB_READ: u32 = 1 << 15;
    pub const BUMP_MAP: u32 = 1 << 16;
    pub const NO_FILTER: u32 = 1 << 18;
    pub const SRGB_WRITE: u32 = 1 << 20;
    pub const NO_ALPHA_BLEND: u32 = 1 << 21;
    pub const AUTOGEN_MIPMAP: u32 = 1 << 22;
    pub const VERTEX_TEXTURE: u32 = 1 << 23;
}

pub const FORMATS: [(u32, u32); 38] = [
    (32, 1),
    (33, 2),
    (34, 26),
    (35, 4),
    (36, 5),
    (37, 6),
    (38, 3),
    (39, 13),
    (40, 14),
    (41, 32),
    (42, 11),
    (43, 8),
    (44, 9),
    (45, 38),
    (46, 15),
    (47, 16),
    (48, 17),
    (49, 18),
    (50, 19),
    (51, 22),
    (52, 31),
    (53, 20),
    (54, 28),
    (55, 29),
    (56, 33),
    (57, 34),
    (58, 35),
    (59, 36),
    (60, 24),
    (61, 25),
    (65, 39),
    (66, 40),
    (67, 41),
    (79, 118),
    (80, 119),
    (81, 120),
    (82, 108),
    (83, 111),
];

const SAMPLED: u32 = AUTOGEN | VERTEX_TEXTURE;

pub struct Capabilities {
    pub words: [u32; 176],
}

impl Capabilities {
    fn add(&mut self, id: u32, value: u32) {
        let count = self.words[0] as usize;
        self.words[count..count + 2].copy_from_slice(&[id, value]);
        self.words[0] += 2;
    }
}

/// Pairs must be emitted in ascending capability index order.
pub fn capabilities(targets: u32, contexts: u32, buffers: u32, volume: u32) -> Capabilities {
    let mut result = Capabilities { words: [0; 176] };
    result.words[..4].copy_from_slice(&[4, 0x100, 0, 1]);
    let operations = (1..=26).fold(0, |bits, op| {
        bits | if thufur_shader::combiner::operation(op).channels != 0 {
            1 << (op - 1)
        } else {
            0
        }
    });
    let executables = thufur_shader::bytecode::EXECUTABLES as u32;
    let depth = 0xc1 | VERTEX_TEXTURE;
    let video = 0x6000;
    for (cap, value) in [
        (1, 8), // MAX_LIGHTS
        (2, 8),
        (3, 6), // MAX_CLIP_PLANES
        (4, 7), // VERTEX_SHADER_VERSION: VS3
        (5, 1),
        (6, 13), // FRAGMENT_SHADER_VERSION: PS3
        (7, 1),
        (8, targets),
        (9, 1),  // S23E8_TEXTURES
        (10, 1), // S10E5_TEXTURES
        (11, 4), // MAX_FIXED_VERTEXBLEND
        // XPDM also consumes the Boolean independently of the format record.
        (12, 1),
        (13, 1),
        (14, 1), // D24X8_BUFFER_FORMAT
        (15, 1),
        (16, 1),
        (17, 64f32.to_bits()), // MAX_POINT_SIZE: points clamp like lines
        (18, 16),              // texture units
        (19, crate::mips::DIMENSION),
        (20, crate::mips::DIMENSION),
        (21, volume),
        (24, 16),
        (25, 65535),
        (27, executables),
        (28, executables),
        (29, 32),
        (30, 32),
        (31, operations),
        (32, 0x18ec1f | SAMPLED),             // X8R8G8B8: scanout
        (33, 0x18e11f | SAMPLED),             // A8R8G8B8
        (41, 0x10601f | SAMPLED | SRGB_READ), // ALPHA8
        // LUMINANCE8 samples only through the byte-texture path.
        (42, 0x6007 | SAMPLED),
        (63, 4), // MAX_VERTEX_TEXTURE_UNITS
        (64, targets),
        (68, video),
        (69, video),
        (70, 0), // MULTISAMPLE_NONMASKABLESAMPLES
        (71, 0), // The device intersects actual format/device sample counts.
        (72, 0), // The device enables alpha-to-coverage only with MSAA support.
        (73, 0), // Transparency supersampling has the same native gate.
        (74, 1),
        (75, video),
        (77, contexts),
        (78, buffers),
        (79, depth),
        (80, depth),
        (81, depth),
        (82, 7 | SAMPLED),     // ATI1 / BC4
        (83, 7 | SAMPLED),     // ATI2 / BC5
        (87, 1),               // LINE_AA
        (88, 1),               // LINE_STIPPLE
        (89, 64f32.to_bits()), // MAX_LINE_WIDTH
        (90, 64f32.to_bits()), // MAX_AA_LINE_WIDTH
        (91, video),
        (93, 0), // TS_COLOR_KEY: texture color keys reject
    ] {
        result.add(cap, value);
    }
    // The surface formats: packed color, luminance, depth, compressed, signed
    // and float.
    for cap in (34..=40).chain(43..=61).chain(65..=67) {
        let packed = matches!(cap, 34..=38 | 66 | 67);
        let luminance = matches!(cap, 39 | 40);
        let value = match cap {
            43 => 0xc1,
            44 | 45 => 0x41,
            39 | 40 => 0x6007 | AUTOGEN,
            46..=50 => 0x8007 | AUTOGEN,
            51..=55 | 65 => 0x10007 | AUTOGEN,
            // Packed color and float also render and blit.
            _ => 0x601f | AUTOGEN,
        };
        let read = if packed || luminance { SRGB_READ } else { 0 };
        let write = if packed { SRGB_WRITE } else { 0 };
        result.add(cap, value | VERTEX_TEXTURE | read | write);
    }
    let count = result.words[0] as usize;
    result.words[2..count]
        .as_chunks_mut::<2>()
        .0
        .sort_unstable_by_key(|row| row[0]);
    result
}
