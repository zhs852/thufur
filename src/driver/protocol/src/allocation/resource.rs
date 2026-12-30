//! UMD allocation data extends the standard prefix with KMD-owned object IDs.
use super::*;
use crate::svga::{MOB_IDS, SURFACE_IDS};

pub const TEXTURE_DIMENSION: u32 = 16384;
pub const MIP_LEVELS: u32 = 15;
pub const BUFFER_ELEMENTS: u32 = 1 << 27;

mod uav;
pub use uav::{TypedUavFormat, UavComponent, typed_uav_format, uav_cast, uav_cast_storage};

pub const BYTES: usize = super::BYTES + 56;
pub const UNASSIGNED: u32 = u32::MAX;
/// A buffer only the CPU writes, and only where no reader is: the device
/// reads its allocation in place.
pub const DYNAMIC: u64 = 1 << 2;
pub const VOLUME: u64 = 1 << 15;
pub const SCREEN_TARGET: u64 = 1 << 16;
/// VMware's flag on a surface of more than one sample. Its drivers set it
/// beside the count; Thufur's give the count alone.
pub const MULTISAMPLE: u64 = 1 << 32;
pub const BIND_UAV: u64 = 1 << 33;
pub const RAW_VIEWS: u64 = 1 << 36;
pub const STRUCTURED: u64 = 1 << 37;
pub const INDIRECT_ARGUMENTS: u64 = 1 << 38;

pub fn texel_bytes(format: u32) -> Option<u32> {
    match format {
        1
        | 2
        | 7
        | 9
        | 10
        | 26
        | 28
        | 34
        | 35
        | 38
        | 40
        | 64..=80
        | 98
        | 114..=117
        | 119
        | 120
        | 126..=131 => Some(4),
        3..=6 | 8 | 13 | 14 | 20 | 33 | 83..=91 | 118 | 132..=134 => Some(2),
        24 | 36 | 41 | 53..=61 | 124 | 125 => Some(8),
        11 | 32 | 37 | 92..=96 | 135 => Some(1),
        25 | 46..=48 | 122 => Some(16),
        49..=52 => Some(12),
        _ => None,
    }
}

pub fn compressed_bytes(format: u32) -> Option<u32> {
    match storage_format(format) {
        15 | 108 | 109 => Some(8),
        16..=19 | 111 | 112 | 147 | 148 | 150 => Some(16),
        _ => None,
    }
}

pub fn row_layout(format: u32, width: u32, height: u32) -> Option<[u32; 2]> {
    let (columns, rows, unit) = if let Some(unit) = compressed_bytes(format) {
        (width.div_ceil(4), height.div_ceil(4), unit)
    } else if matches!(format, 43 | 99 | 100) {
        (width.div_ceil(2), height, 4)
    } else if matches!(format, 44 | 121) {
        (width, height.checked_add(height / 2)?, 1)
    } else {
        (width, height, texel_bytes(format)?)
    };
    Some([columns.checked_mul(unit)?, rows])
}

pub fn nv12_plane(view: u32) -> Option<u32> {
    match view {
        93 | 94 => Some(0),
        84 | 85 => Some(1),
        _ => None,
    }
}

/// The format the driver lays out, copies and casts a resource of `format`
/// as. It differs on purpose from the device's own storage table,
/// `thufur_svga::guest::device_storage_format`.
pub fn storage_format(format: u32) -> u32 {
    match format {
        46 | 122 => 25,
        49 => 50,
        53 => 24,
        124 => 41,
        57 | 125 => 36,
        60 | 62 => 61,
        64 => 126,
        67 | 69 => 68,
        72 | 128 => 35,
        129 => 40,
        75 | 131 => 34,
        79 | 81 => 80,
        83 => 84,
        87 | 133 => 33,
        92 => 93,
        101 | 102 | 136 => 15,
        103 | 104 | 137 => 17,
        105 | 106 | 138 => 19,
        107 | 143 => 108,
        110 | 144 => 111,
        114 | 115 => 2,
        116 | 117 => 1,
        134 => 8,
        135 => 32,
        146 => 147,
        149 | 151 => 150,
        _ => format,
    }
}

/// The display reads the encoded bytes of an sRGB surface in the same
/// mode as its linear counterpart. Typeless surfaces are not primaries.
pub fn display_format(format: u32) -> Option<u32> {
    match format {
        1 | 117 => Some(22),
        2 | 115 => Some(21),
        68 | 69 => Some(32),
        _ => None,
    }
}

pub fn typeless_format(format: u32) -> bool {
    matches!(
        format,
        46 | 49
            | 53
            | 57
            | 60
            | 64
            | 67
            | 72
            | 75
            | 79
            | 83
            | 87
            | 92
            | 101
            | 103
            | 105
            | 107
            | 110
            | 114
            | 116
            | 146
            | 149
    )
}

pub fn color_family(format: u32) -> Option<u32> {
    Some(match format {
        25 | 46..=48 | 122 => 46,
        49..=52 => 49,
        24 | 41 | 53..=56 | 124 => 53,
        36 | 57..=59 | 125 => 57,
        64 | 65 | 126 => 64,
        67..=71 | 127 => 67,
        35 | 40 | 72..=74 | 128..=130 => 72,
        34 | 75 | 77 | 78 | 131 => 75,
        83..=86 | 132 => 83,
        33 | 87..=91 | 133 => 87,
        92..=96 => 92,
        107..=109 | 143 => 107,
        110..=112 | 144 => 110,
        146..=148 => 146,
        149..=151 => 149,
        _ => return None,
    })
}

pub fn copy_compatible(source: u32, target: u32) -> bool {
    let (source, target) = (storage_format(source), storage_format(target));
    let family = |format| match format {
        8 => Some(87),
        76 => Some(75),
        61 => Some(60),
        80 => Some(79),
        _ => color_family(format),
    };
    source == target || family(source).is_some_and(|group| family(target) == Some(group))
}

/// D3D10.1 bit reinterpretation: integer texels pair with equally sized encodings.
/// Each returned axis block is one texel or a 4x4 compression block.
pub fn conversion_blocks(source: u32, target: u32) -> Option<[u32; 2]> {
    let class = |format| match format {
        77 | 78 => Some((4, 1, false)),
        54 | 56 | 58 | 59 => Some((8, 1, false)),
        47 | 48 => Some((16, 1, false)),
        98 => Some((4, 1, true)),
        15 | 102 | 108 | 109 | 136 | 143 => Some((8, 4, true)),
        17 | 19 | 104 | 106 | 111 | 112 | 137 | 138 | 144 | 146..=151 => Some((16, 4, true)),
        _ => None,
    };
    let (source_bytes, source_block, source_encoded) = class(source)?;
    let (target_bytes, target_block, target_encoded) = class(target)?;
    (source_bytes == target_bytes && source_encoded != target_encoded)
        .then_some([source_block, target_block])
}

pub fn gather_format(format: u32) -> bool {
    matches!(format, 33 | 34 | 62 | 81 | 88 | 90 | 93 | 95 | 131 | 133)
}

/// The counts the driver can use, intersected with the host's at discovery.
/// ANGLE needs two samples as well as four and eight for antialiased WebGL.
/// Each power of two is its own bit.
pub fn sample_counts(format: u32) -> u32 {
    match storage_format(format) {
        25 | 47 | 48 => 2 | 4,
        1..=3
        | 5
        | 6
        | 8
        | 24
        | 32..=36
        | 40
        | 41
        | 54..=56
        | 58
        | 59
        | 61..=63
        | 65
        | 66
        | 68
        | 70
        | 71
        | 73
        | 74
        | 76..=78
        | 80..=82
        | 84..=86
        | 88..=91
        | 93..=96
        | 126
        | 127
        | 130
        | 132 => 2 | 4 | 8,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surface {
    pub flags: u64,
    pub format: u32,
    pub levels: u32,
    pub dimensions: [u32; 3],
    pub layers: u32,
    pub pitch: u32,
    pub samples: u32,
    pub sample_pattern: u32,
    pub buffer_stride: u32,
}

impl Surface {
    pub fn placement(&self) -> Option<crate::dx12::Placement> {
        let [width, height, volume] = self.dimensions;
        let (kind, depth) = if self.flags & 1 != 0 {
            (3, 1)
        } else if self.flags & (1 << 15) != 0 || volume > 1 {
            (4, volume)
        } else if self.layers > 1 || self.flags & (1 << 19) != 0 {
            (5, self.layers.max(1))
        } else {
            (2, 1)
        };
        let cube_array = self.flags & 1 != 0 && self.layers > 6;
        (self.format != 37 && !cube_array).then_some(crate::dx12::Placement {
            format: self.format,
            width,
            height,
            depth,
            kind,
            mips: self.levels,
            samples: self.samples.max(1),
            tiling: false,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subresource {
    pub offset: u64,
    pub dimensions: [u32; 3],
    pub row_pitch: u32,
    pub slice_pitch: u32,
}

impl Surface {
    pub fn row_pitch(self) -> Option<u32> {
        self.pitch
            .max(row_layout(self.format, self.dimensions[0], self.dimensions[1])?[0])
            .checked_mul(self.samples)
    }

    /// Native depth formats retain their packed guest byte order.
    pub fn bytes(self) -> Option<u64> {
        self.layout(None).map(|(bytes, _)| bytes)
    }

    pub fn subresource(self, index: u32) -> Option<Subresource> {
        self.layout(Some(index))?.1
    }

    fn layout(self, index: Option<u32>) -> Option<(u64, Option<Subresource>)> {
        let [w, h, d] = self.dimensions;
        let buffer = self.format == 37;
        let [tight_pitch, _] = row_layout(self.format, w, h)?;
        let depth = matches!(self.format, 60 | 61 | 76 | 79 | 80 | 134)
            || matches!(self.format, 75 | 87) && self.flags & (1 << 25) != 0;
        let image_flags = 1
            | (1 << 1)
            | (1 << 2)
            | (1 << 5)
            | (1 << 6)
            | (1 << 7)
            | (1 << 10)
            | (1 << 12)
            | (1 << 15)
            | (1 << 16)
            | (1 << 17)
            | (1 << 18)
            | (1 << 19)
            | (1 << 23)
            | (1 << 24)
            | (1 << 25)
            | BIND_UAV;
        let buffer_flags = (1 << 1)
            | (1 << 2)
            | (1 << 3)
            | (1 << 4)
            | (1 << 5)
            | (1 << 8)
            | (1 << 12)
            | (1 << 13)
            | (1 << 20)
            | (1 << 21)
            | (1 << 22)
            | (1 << 23)
            | (1 << 24)
            | (1 << 26)
            | (1 << 29)
            | BIND_UAV
            | RAW_VIEWS
            | STRUCTURED
            | INDIRECT_ARGUMENTS;
        if self.flags & !if buffer { buffer_flags } else { image_flags } != 0
            || self.flags & (RAW_VIEWS | STRUCTURED | INDIRECT_ARGUMENTS) != 0 && !buffer
            || self.flags & (RAW_VIEWS | STRUCTURED) == RAW_VIEWS | STRUCTURED
            || self.flags & STRUCTURED == 0 && self.buffer_stride != 0
            || self.flags & STRUCTURED != 0
                && (self.buffer_stride == 0
                    || self.buffer_stride > 2048
                    || !self.buffer_stride.is_multiple_of(4)
                    || !w.is_multiple_of(self.buffer_stride))
            || !buffer && self.flags & (if depth { 1 << 24 } else { 1 << 25 }) != 0
            || (compressed_bytes(self.format).is_some()
                || matches!(self.format, 43 | 49..=52 | 98..=100 | 121))
                && self.flags & ((1 << 6) | (1 << 24) | (1 << 25)) != 0
            || matches!(self.format, 43 | 44 | 121)
                && (w % 2 != 0
                    || d != 1
                    || self.levels != 1
                    || self.flags & (1 | (1 << 15) | (1 << 18)) != 0)
            || matches!(self.format, 44 | 121) && h % 2 != 0
            || self.format == 121 && self.flags & (1 << 23) != 0
            || w == 0
            || h == 0
            || d == 0
            || !(1..=MIP_LEVELS).contains(&self.levels)
            || self.layers > 2048
            || ![1, 2, 4, 8].contains(&self.samples)
            || self.sample_pattern > 2
            || self.samples == 1 && self.sample_pattern != 0
            || self.samples > 1
                && (buffer
                    || d != 1
                    || self.levels != 1
                    || self.flags & (1 | (1 << 6) | (1 << 15) | SCREEN_TARGET | (1 << 18)) != 0
                    || compressed_bytes(self.format).is_some()
                    || matches!(self.format, 43 | 44 | 49..=52 | 98..=100 | 121))
            || self.pitch != 0 && self.flags & (1 << 12) == 0
        {
            return None;
        }
        if buffer {
            return (h == 1
                && d == 1
                && self.levels == 1
                && self.layers <= 1
                && (self.pitch == 0 || self.pitch == w)
                && w <= super::RESOURCE_BYTES
                && index.is_none_or(|index| index == 0))
            .then_some((
                u64::from(w),
                index.map(|_| Subresource {
                    offset: 0,
                    dimensions: [w, 1, 1],
                    row_pitch: w,
                    slice_pitch: w,
                }),
            ));
        }
        let cube = self.flags & 1 != 0;
        let volume = d > 1 || self.flags & (1 << 15) != 0;
        let layers = if cube {
            self.layers.max(6)
        } else {
            self.layers.max(1)
        };
        if w > TEXTURE_DIMENSION
            || h > TEXTURE_DIMENSION
            || d > 2048
            || self.levels > 32 - w.max(h).max(d).leading_zeros()
            || cube
                && (w != h
                    || d != 1
                    || self.layers != 0 && !self.layers.is_multiple_of(6)
                    || volume)
            || volume && (w > 2048 || h > 2048 || layers > 1)
            || self.flags & (1 << 18) != 0 && (h != 1 || d != 1 || cube || volume)
            || self.flags & (1 << 19) != 0 && (cube || volume)
            || self.flags & SCREEN_TARGET != 0
                && (!(matches!(storage_format(self.format), 1 | 2)
                    || matches!(self.format, 68 | 69))
                    || self.levels != 1
                    || d != 1
                    || layers > 1)
            || self.pitch != 0 && (self.pitch < tight_pitch || self.pitch & 3 != 0)
            || index.is_some_and(|index| index >= self.levels * layers)
        {
            return None;
        }
        let mut stride = 0u64;
        let mut end = 0u64;
        let mut selected = None;
        for level in 0..self.levels {
            let dimensions = [
                (w >> level).max(1),
                (h >> level).max(1),
                (d >> level).max(1),
            ];
            let [tight_row, rows] = row_layout(self.format, dimensions[0], dimensions[1])?;
            let row = if level == 0 && self.pitch != 0 {
                self.pitch
            } else {
                tight_row
            };
            let row = row.checked_mul(self.samples)?;
            let slice = row.checked_mul(rows)?;
            if index.is_some_and(|index| index % self.levels == level) {
                selected = Some(Subresource {
                    offset: stride,
                    dimensions,
                    row_pitch: row,
                    slice_pitch: slice,
                });
            }
            end = stride + u64::from(slice) * u64::from(dimensions[2]);
            stride = if self.flags & (1 << 17) != 0 {
                (end + 15) & !15
            } else {
                end
            };
        }
        let bytes = stride * u64::from(layers - 1) + end;
        if let (Some(index), Some(selected)) = (index, selected.as_mut()) {
            selected.offset += stride * u64::from(index / self.levels);
        }
        (bytes <= u64::from(super::RESOURCE_BYTES)).then_some((bytes, selected))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resource {
    pub description: Description,
    pub surface: Surface,
    pub mob: u32,
    pub id: u32,
}

impl Resource {
    pub fn valid(self, segment: u64) -> bool {
        let d = self.description;
        // A resource has a surface, which system pages never back.
        d.size(segment).is_some()
            && d.flags & super::SYSTEM == 0
            && self.surface.bytes() == Some(d.bytes)
            && ((self.mob == UNASSIGNED && self.id == UNASSIGNED)
                || (self.mob as usize) < MOB_IDS && (self.id as usize) < SURFACE_IDS)
            && (d.width == 0
                || (self.surface.levels == 1
                    && self.surface.layers <= 1
                    && self.surface.samples == 1
                    && self.surface.dimensions == [d.width, d.height, 1]
                    && display_format(self.surface.format) == Some(d.format)
                    && d.pitch
                        == if self.surface.pitch == 0 {
                            d.width * 4
                        } else {
                            self.surface.pitch
                        }))
    }

    pub fn decode(input: &[u8], segment: u64) -> Option<Self> {
        if input.len() != BYTES {
            return None;
        }
        let value = Self {
            description: Description::decode(&input[..super::BYTES], segment)?,
            mob: word(input, 36),
            id: word(input, 40),
            surface: Surface {
                flags: u64::from(word(input, 44)) | u64::from(word(input, 84)) << 32,
                format: word(input, 48),
                levels: word(input, 52),
                dimensions: [word(input, 56), word(input, 60), word(input, 64)],
                layers: word(input, 68),
                pitch: word(input, 72),
                samples: word(input, 76),
                sample_pattern: word(input, 80),
                buffer_stride: word(input, 88),
            },
        };
        value.valid(segment).then_some(value)
    }

    pub fn encode(self) -> [u8; BYTES] {
        let mut out = [0; BYTES];
        out[..super::BYTES].copy_from_slice(&self.description.encode());
        for (i, v) in [
            self.mob,
            self.id,
            self.surface.flags as u32,
            self.surface.format,
            self.surface.levels,
            self.surface.dimensions[0],
            self.surface.dimensions[1],
            self.surface.dimensions[2],
            self.surface.layers,
            self.surface.pitch,
            self.surface.samples,
            self.surface.sample_pattern,
            (self.surface.flags >> 32) as u32,
            self.surface.buffer_stride,
        ]
        .into_iter()
        .enumerate()
        {
            out[36 + i * 4..40 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gles3_required_formats_offer_multisampling() {
        // Without all of these from two samples up, ANGLE reports MAX_SAMPLES 1
        // and Chromium's antialiased WebGL back buffer fails.
        for format in [2, 3, 5, 6, 68, 69, 126, 93, 84, 134, 80, 76, 61] {
            assert_eq!(sample_counts(format), 2 | 4 | 8, "{format}");
        }
    }

    #[test]
    fn pitched_array_metadata_bounds_every_mip_before_admitting_storage() {
        let mut surface = Surface {
            flags: (1 << 12) | (1 << 19),
            format: 2,
            levels: 2,
            dimensions: [13, 3, 1],
            layers: 3,
            pitch: 64,
            samples: 1,
            buffer_stride: 0,
            sample_pattern: 0,
        };
        assert_eq!(surface.bytes(), Some((192 + 24) * 3));
        assert_eq!(surface.subresource(2).unwrap().offset, 216);
        surface.flags |= 1 << 17;
        assert_eq!(surface.bytes(), Some(224 * 2 + 192 + 24));
        assert_eq!(surface.subresource(2).unwrap().offset, 224);
        assert_eq!(
            surface.subresource(5),
            Some(Subresource {
                offset: 640,
                dimensions: [6, 1, 1],
                row_pitch: 24,
                slice_pitch: 24,
            })
        );
        assert_eq!(surface.subresource(6), None);
        let mut resource = Resource {
            description: Description {
                bytes: 664,
                ..Description::default()
            },
            surface,
            mob: UNASSIGNED,
            id: UNASSIGNED,
        };
        assert_eq!(
            Resource::decode(&resource.encode(), 3 << 30),
            Some(resource)
        );
        resource.description.bytes = 648;
        assert!(!resource.valid(3 << 30));
        resource.description.bytes = 664;
        resource.mob = 1;
        assert!(!resource.valid(3 << 30));

        let mut sampled = Surface {
            levels: 1,
            samples: 4,
            buffer_stride: 0,
            sample_pattern: 0,
            ..surface
        };
        assert_eq!(sampled.row_pitch(), Some(256));
        assert_eq!(sampled.bytes(), Some(2304));
        assert_eq!(sampled.subresource(2).unwrap().offset, 1536);
        assert_eq!(sampled.subresource(2).unwrap().slice_pitch, 768);
        sampled.samples = 3;
        assert_eq!(sampled.bytes(), None);
        sampled.samples = 4;
        sampled.sample_pattern = 2;
        let sampled_resource = Resource {
            description: Description {
                bytes: sampled.bytes().unwrap(),
                ..Description::default()
            },
            surface: sampled,
            mob: UNASSIGNED,
            id: UNASSIGNED,
        };
        assert_eq!(
            Resource::decode(&sampled_resource.encode(), 3 << 30),
            Some(sampled_resource)
        );
        sampled.sample_pattern = 3;
        assert_eq!(sampled.bytes(), None);
        sampled.sample_pattern = 2;
        sampled.samples = 1;
        assert_eq!(sampled.bytes(), None);
        sampled.samples = 4;
        sampled.levels = 2;
        assert_eq!(sampled.bytes(), None);
        sampled.levels = 1;
        sampled.flags |= SCREEN_TARGET;
        assert_eq!(sampled.bytes(), None);
    }
}
