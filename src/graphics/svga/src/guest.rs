#![forbid(unsafe_code)]
use crate::vertex::GuestState;
use zerocopy::FromZeros;
pub mod capabilities;
mod clear;
pub use clear::{UavClear, uav_clear};
mod dx;
mod resources;
pub use dx::{
    BlendInput as DXBlendInput, BlendPlan as DXBlendPlan, Object as DXObject, blend as dx_blend,
    object as dx_object,
};
pub use resources::{
    BufferTransfer, ImageBoxes, SurfaceCommand, SurfaceDefinition, buffer_transfer, buffer_view,
    image_boxes, indexed_buffer_view, indirect_arguments, surface_command, surface_definition,
};
pub use resources::{device_storage_format, view_compatible};
use std::ffi::CStr;
pub use thufur_driver_protocol::allocation::resource::typeless_format;
pub use thufur_shader::dx::Counter;

pub const CONTEXT_BYTES: usize = 16384;

pub(crate) const STATE_ERROR_WORDS: usize = 13;

pub(crate) const POINT_STATES: [u32; 8] = [11, 12, 19, 20, 21, 22, 23, 24];

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct LineState {
    pub width: u32,
    pub pattern: u32,
    pub antialias: u32,
}
impl Default for LineState {
    fn default() -> Self {
        Self {
            width: 1f32.to_bits(),
            pattern: 0,
            antialias: 0,
        }
    }
}
impl LineState {
    pub fn valid(self) -> bool {
        let width = f32::from_bits(self.width);
        width.is_finite()
            && width > 0.
            && self.antialias <= 1
            && (self.pattern == 0 || (1..=256).contains(&(self.pattern & 65535)))
    }
    pub fn expanded(self) -> bool {
        self.antialias != 0
            || self.width != 1f32.to_bits()
            || self.pattern != 0 && self.pattern >> 16 != 65535
    }
}

#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct PointState {
    pub values: [u32; 8],
}

impl Default for PointState {
    fn default() -> Self {
        Self {
            values: [
                0,
                0,
                1f32.to_bits(),
                1f32.to_bits(),
                64f32.to_bits(),
                1f32.to_bits(),
                0,
                0,
            ],
        }
    }
}

pub(crate) fn point_state_index(id: u32) -> Option<usize> {
    POINT_STATES.iter().position(|&value| value == id)
}

pub(crate) fn point_state_value_valid(id: u32, value: u32) -> bool {
    match id {
        11 | 12 => value <= 1,
        19..=24 => {
            let number = f32::from_bits(value);
            number.is_finite() && (id == 19 || number >= 0.)
        }
        _ => false,
    }
}

impl PointState {
    pub fn valid(&self) -> bool {
        POINT_STATES
            .iter()
            .zip(self.values)
            .all(|(&id, value)| point_state_value_valid(id, value))
            && f32::from_bits(self.values[3]) <= f32::from_bits(self.values[4])
    }
}

pub fn state_keys(command: u32, words: &[u32]) -> Option<[u64; STATE_ERROR_WORDS]> {
    const TRANSFORM: usize = 18;
    const TARGET: usize = TRANSFORM + 15;
    const LIGHT: usize = TARGET + 10;
    const LIGHT_ENABLE: usize = LIGHT + 8;
    const CLIP: usize = LIGHT_ENABLE + 8;
    const RENDER: usize = CLIP + 6;
    const TEXTURE: usize = RENDER + 99;
    const EXTRA: usize = TEXTURE + crate::draw::SAMPLERS * 33;
    let mut masks = [0; STATE_ERROR_WORDS];
    let mut mark = |key: usize| {
        masks[key / 64] |= 1 << (key % 64);
    };
    if command == 1049 {
        if words.len() < 3 || !(words.len() - 1).is_multiple_of(2) {
            return None;
        }
        for entry in words[1..].as_chunks::<2>().0 {
            if !(1..99).contains(&entry[0]) {
                return None;
            }
            mark(RENDER + entry[0] as usize);
        }
    } else if command == 1051 {
        if words.len() < 4 || !(words.len() - 1).is_multiple_of(3) {
            return None;
        }
        for entry in words[1..].as_chunks::<3>().0 {
            if entry[0] >= crate::draw::SAMPLERS as u32 || !(1..33).contains(&entry[1]) {
                return None;
            }
            mark(TEXTURE + entry[0] as usize * 33 + entry[1] as usize);
        }
    } else if command == 1052 {
        let face = *words.get(1)?;
        if !(1..=4).contains(&face) {
            return None;
        }
        if face != 3 {
            mark(EXTRA);
        }
        if face != 2 {
            mark(EXTRA + 1);
        }
    } else {
        let indexed = match command {
            1047 => Some((TRANSFORM, 15)),
            1050 => Some((TARGET, 10)),
            1053 => Some((LIGHT, 8)),
            1054 => Some((LIGHT_ENABLE, 8)),
            1056 => Some((CLIP, 6)),
            _ => None,
        };
        if let Some((base, count)) = indexed {
            let index = *words.get(1)? as usize;
            if index >= count {
                return None;
            }
            mark(base + index);
        } else if (1047..=1064).contains(&command) {
            mark(command as usize - 1047);
        } else {
            return None;
        }
    }
    Some(masks)
}

#[repr(C)]
#[derive(FromZeros)]
pub struct Context {
    pub viewport: [u32; 4],
    pub scissor: [u32; 4],
    pub depth_range: [u32; 2],
    pub targets: [[u32; 3]; 10],
    pub render: [u32; 99],
    pub material: [u32; 18],
    pub clip: [[u32; 4]; 6],
    pub matrices: [[u32; 16]; 15],
    pub light_enable: [u32; 8],
    pub lights: [[u32; 29]; 8],
    pub shaders: [u32; 2],
    pub query: [u32; 2],
    pub integers: [[u32; 64]; 2],
    pub booleans: [u32; 2],
    pub vertices: GuestState,
    pub textures: [[u32; 31]; 32],
    pub constants: [[u32; 1024]; 2],
}

impl Default for Context {
    fn default() -> Self {
        Self {
            viewport: [0; 4],
            scissor: [0; 4],
            depth_range: [0; 2],
            targets: [[0; 3]; 10],
            render: [0; 99],
            material: [0; 18],
            clip: [[0; 4]; 6],
            matrices: [[0; 16]; 15],
            light_enable: [0; 8],
            lights: [[0; 29]; 8],
            shaders: [0; 2],
            query: [0; 2],
            integers: [[0; 64]; 2],
            booleans: [0; 2],
            vertices: GuestState::default(),
            textures: [[0; 31]; 32],
            constants: [[0; 1024]; 2],
        }
    }
}

fn declaration_offset(index: usize) -> usize {
    match index {
        0..4 => 160 + index * 6,
        4..22 => 580 + (index - 4) * 6,
        _ => 2792 + (index - 22) * 6,
    }
}

fn get_words<const N: usize>(data: &[u8], offset: usize) -> [u32; N] {
    std::array::from_fn(|i| {
        u32::from_le_bytes(data[offset + i * 4..offset + i * 4 + 4].try_into().unwrap())
    })
}

fn put_words(data: &mut [u8], offset: usize, words: &[u32]) {
    for (word, bytes) in words.iter().zip(
        data[offset..offset + words.len() * 4]
            .as_chunks_mut::<4>()
            .0
            .iter_mut(),
    ) {
        bytes.copy_from_slice(&word.to_le_bytes());
    }
}

pub fn decode(data: &[u8]) -> Result<Context, &'static CStr> {
    if data.len() != CONTEXT_BYTES {
        return Err(c"invalid context snapshot length");
    }
    if data[3968..4096]
        .iter()
        .chain(&data[8064..8192])
        .any(|&byte| byte != 0)
    {
        return Err(c"texture color keys are unsupported");
    }
    let mut result = Context {
        viewport: get_words(data, 0),
        scissor: get_words(data, 16),
        depth_range: get_words(data, 32),
        targets: std::array::from_fn(|i| get_words(data, 40 + i * 12)),
        render: get_words(data, 184),
        material: get_words(data, 696),
        clip: std::array::from_fn(|i| get_words(data, 768 + i * 16)),
        matrices: std::array::from_fn(|i| get_words(data, 864 + i * 64)),
        light_enable: get_words(data, 1824),
        lights: std::array::from_fn(|i| get_words(data, 1856 + i * 116)),
        shaders: get_words(data, 2784),
        query: get_words(data, 2864),
        integers: std::array::from_fn(|stage| get_words(data, 2872 + (1 - stage) * 256)),
        booleans: std::array::from_fn(|stage| {
            u16::from_le_bytes(
                data[3384 + (1 - stage) * 2..3386 + (1 - stage) * 2]
                    .try_into()
                    .unwrap(),
            )
            .into()
        }),
        textures: std::array::from_fn(|i| get_words(data, 4096 + i * 124)),
        constants: std::array::from_fn(|stage| get_words(data, 8192 + (1 - stage) * 4096)),
        ..Context::default()
    };
    let counts: [u32; 3] = get_words(data, 3836);
    if counts.iter().any(|&count| count > 32) {
        return Err(c"snapshot vertex count exceeds its array");
    }
    result.vertices.counts = [counts[1], counts[0], counts[2]];
    for (i, stream) in result.vertices.streams[..counts[1] as usize]
        .iter_mut()
        .enumerate()
    {
        let at = 3388 + i * 10;
        *stream = [
            get_words::<1>(data, at)[0],
            u16::from_le_bytes(data[at + 4..at + 6].try_into().unwrap()).into(),
            get_words::<1>(data, at + 6)[0],
        ];
    }
    for (i, declaration) in result.vertices.declarations[..counts[0] as usize]
        .iter_mut()
        .enumerate()
    {
        let at = declaration_offset(i);
        let (method, usage) = (data[at + 4] >> 4, data[at + 4] & 15);
        if method != 0 || usage >= 13 {
            return Err(c"snapshot declaration method or usage is unsupported");
        }
        *declaration = [
            get_words::<1>(data, at)[0],
            u32::from(usage) << 8 | u32::from(data[at + 5]) << 16,
        ];
    }
    for (i, divisor) in result.vertices.divisors[..counts[2] as usize]
        .iter_mut()
        .enumerate()
    {
        *divisor = get_words::<1>(data, 3708 + i * 4)[0];
    }
    Ok(result)
}

pub fn encode(context: &Context) -> Result<[u8; CONTEXT_BYTES], &'static CStr> {
    let vertices = &context.vertices;
    if vertices.counts.iter().any(|&count| count > 32) {
        return Err(c"snapshot vertex count exceeds its array");
    }
    if vertices.declarations[..vertices.counts[1] as usize]
        .iter()
        .any(|decl| decl[1] & 0xff != 0 || (decl[1] >> 8) & 0xff >= 13)
    {
        return Err(c"snapshot declaration method or usage is unsupported");
    }
    if vertices.streams[..vertices.counts[0] as usize]
        .iter()
        .any(|stream| stream[1] > u16::MAX.into())
    {
        return Err(c"snapshot vertex stride exceeds its packed field");
    }
    if context
        .booleans
        .iter()
        .any(|&value| value > u16::MAX.into())
    {
        return Err(c"snapshot Boolean mask exceeds its packed field");
    }
    let mut data = [0; CONTEXT_BYTES];
    put_words(&mut data, 0, &context.viewport);
    put_words(&mut data, 16, &context.scissor);
    put_words(&mut data, 32, &context.depth_range);
    for (i, target) in context.targets.iter().enumerate() {
        put_words(&mut data, 40 + i * 12, target);
    }
    put_words(&mut data, 184, &context.render);
    put_words(&mut data, 696, &context.material);
    for (i, plane) in context.clip.iter().enumerate() {
        put_words(&mut data, 768 + i * 16, plane);
    }
    for (i, matrix) in context.matrices.iter().enumerate() {
        put_words(&mut data, 864 + i * 64, matrix);
    }
    put_words(&mut data, 1824, &context.light_enable);
    for (i, light) in context.lights.iter().enumerate() {
        put_words(&mut data, 1856 + i * 116, light);
    }
    put_words(&mut data, 2784, &context.shaders);
    put_words(&mut data, 2864, &context.query);
    for stage in 0..2 {
        put_words(
            &mut data,
            2872 + (1 - stage) * 256,
            &context.integers[stage],
        );
        data[3384 + (1 - stage) * 2..3386 + (1 - stage) * 2]
            .copy_from_slice(&(context.booleans[stage] as u16).to_le_bytes());
        put_words(
            &mut data,
            8192 + (1 - stage) * 4096,
            &context.constants[stage],
        );
    }
    for (i, stream) in vertices.streams[..vertices.counts[0] as usize]
        .iter()
        .enumerate()
    {
        let at = 3388 + i * 10;
        put_words(&mut data, at, &stream[..1]);
        data[at + 4..at + 6].copy_from_slice(&(stream[1] as u16).to_le_bytes());
        put_words(&mut data, at + 6, &stream[2..]);
    }
    for (i, declaration) in vertices.declarations[..vertices.counts[1] as usize]
        .iter()
        .enumerate()
    {
        let at = declaration_offset(i);
        put_words(&mut data, at, &declaration[..1]);
        // The snapshot is host-private: only this device reads back what it
        // wrote (BIND ignores contents unless validContents). methodUsage packs
        // the wire method above the usage; only DEFAULT is admitted.
        data[at + 4] = (declaration[1] >> 8) as u8;
        data[at + 5] = (declaration[1] >> 16) as u8;
    }
    put_words(
        &mut data,
        3708,
        &vertices.divisors[..vertices.counts[2] as usize],
    );
    put_words(
        &mut data,
        3836,
        &[vertices.counts[1], vertices.counts[0], vertices.counts[2]],
    );
    for (i, texture) in context.textures.iter().enumerate() {
        put_words(&mut data, 4096 + i * 124, texture);
    }
    Ok(data)
}

/// Whether a snapshot's render state `id` is one to apply: a set value, or a
/// state whose zero means something.
pub fn render_present(id: u32, value: u32) -> bool {
    value != 0
        || id <= 27
        || matches!(
            id,
            31 | 42 | 46 | 48..=52 | 54..=57 | 62..=64 | 67..=85 | 89 | 93
        )
}

pub fn query_samples(data: &mut [u8], samples: u32) {
    put_words(data, 2868, &[samples]);
}

/// The same of a texture unit's state `id`.
pub fn texture_present(unit: u32, id: u32, value: u32) -> bool {
    value != 0 || matches!(id, 1 | 10 | 12 | 13 | 25) || unit < 8 && matches!(id, 14..=16 | 30)
}

/// SVGA_3D_CMD_DEFINE_GB_SURFACE_V4, which a surface table entry's words
/// follow.
pub const DEFINE_SURFACE_V4: u32 = 1267;
const BUFFER_FORMAT: u32 = 37;

pub fn surface_entry_words(entry: &[u8; 64], id: u32) -> Result<[u32; 14], &'static CStr> {
    let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
    let marker = u64::from_le_bytes(entry[56..64].try_into().unwrap());
    let (filled, initialized) = (marker & i64::MAX as u64, marker >> 63 != 0);
    if filled > word(20).into() || (filled != 0 && !initialized) {
        return Err(c"imported surface has invalid stream-output counters");
    }
    if initialized && word(0) != BUFFER_FORMAT {
        return Err(c"imported surface has invalid stream-output counters");
    }
    if word(52) != 0 {
        return Err(c"imported surface has an unsupported minimum LOD");
    }
    Ok([
        id,
        word(4),
        word(44),
        word(0),
        word(8),
        word(12),
        entry[48].into(),
        entry[49].into(),
        word(16),
        word(20),
        word(24),
        word(28),
        word(36),
        u16::from_le_bytes([entry[50], entry[51]]).into(),
    ])
}
