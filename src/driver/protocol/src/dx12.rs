pub const DESCRIPTOR_BYTES: u32 = 32;
/// A shader-visible heap can hold a million descriptors. A single-layer
/// view can need an array twin and a packed UAV an integer view of each.
pub const VIEW_HEAP_SIZE: u32 = 1_000_000;
pub const VIEW_TABLE: u32 = 4 * VIEW_HEAP_SIZE;
/// With D3D12_VIEW_ACCESS a UAV, which has no component mapping, uses
/// this value outside the SRV mapping range in D12_VIEW.
pub const UAV_MAPPING: u32 = 1 << 13;
/// Matches the backend's sampler table (covers DDI 0102's 4000-sampler heap limit).
pub const SAMPLER_TABLE: u32 = 4096;
pub const ROOT_WORDS: usize = 64;
/// The words after a root signature's that the driver sets for each view a
/// view-instanced draw draws: the view's index, its render target array
/// offset, its viewport offset and a spare word. A draw without view
/// instancing has them zero.
pub const VIEW_WORDS: usize = 4;
/// The register space, one D3D12 keeps for the system, of the constant
/// buffer whose first row holds the view words.
pub const VIEW_SPACE: u32 = 0xffff_fff0;
/// The register space, also one of the system's, of the ranges that shader
/// model 6.6's `ResourceDescriptorHeap` and `SamplerDescriptorHeap` index: a
/// register is the heap's descriptor of that number.
pub const HEAP_SPACE: u32 = 0xffff_fff1;

/// A descriptor's first word: its kind, with a view's class above it. A zero
/// descriptor reads as unbound.
pub mod descriptor {
    pub const CBV: u32 = 1;
    pub const SRV_RAW: u32 = 2;
    pub const SRV_STRUCTURED: u32 = 3;
    pub const SRV_IMAGE: u32 = 4;
    pub const UAV_RAW: u32 = 5;
    pub const UAV_STRUCTURED: u32 = 6;
    pub const UAV_IMAGE: u32 = 7;
    pub const UAV_TYPED: u32 = 8;
    pub const SAMPLER: u32 = 9;
    /// A typed buffer SRV. This and [`UAV_TYPED`] hold a VA, size and stride,
    /// with a [`typed`] layout in place of a view.
    pub const SRV_TYPED: u32 = 10;
    pub const CLASS_SHIFT: u32 = 8;
}

pub mod view_class {
    pub const PLANE: u32 = 0;
    pub const ARRAY: u32 = 1;
    pub const VOLUME: u32 = 2;
    pub const MULTISAMPLE: u32 = 3;
    pub const MULTISAMPLE_ARRAY: u32 = 4;
    /// One layer, which a shader may declare either way. A backend with
    /// D3D12_ARRAY_VIEWS uses the same slot for both declarations.
    pub const SINGLE: u32 = 5;
    pub const MULTISAMPLE_SINGLE: u32 = 6;
    /// Cube faces in groups of six, also for a single cube.
    pub const CUBE_ARRAY: u32 = 7;
    pub const RETURNS_SHIFT: u32 = 4;

    pub fn single(class: u32) -> Option<(u32, u32)> {
        let shape = (1 << RETURNS_SHIFT) - 1;
        let (single, offset) = match class & shape {
            PLANE => (SINGLE, 0),
            ARRAY => (SINGLE, 1),
            MULTISAMPLE => (MULTISAMPLE_SINGLE, 0),
            MULTISAMPLE_ARRAY => (MULTISAMPLE_SINGLE, 1),
            _ => return None,
        };
        Some((single | (class & !shape), offset))
    }
}

/// A descriptor as guest bytes: a view's index, or a buffer's VA, size and
/// stride, with a UAV's counter. A texture UAV of a format the host cannot read
/// and write in place also holds an integer view of its texels in `bytes` and its
/// [`typed`] layout in `stride`; a zero stride means it has none.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Descriptor {
    pub kind: u32,
    pub view: u32,
    pub bytes: u32,
    pub stride: u32,
    pub va: u64,
    pub counter: u64,
}

const _: () = assert!(size_of::<Descriptor>() == DESCRIPTOR_BYTES as usize);

/// A texture a guest asks the size of, in one register: a placed texture's
/// layout belongs to the host's GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// As a surface definition: 2 plain, 3 cube, 4 volume, 5 array.
    pub kind: u32,
    pub mips: u32,
    pub samples: u32,
    /// Asks for the texture's [`Tiling`] rather than its size.
    pub tiling: bool,
}

impl Placement {
    pub fn encode(self) -> u64 {
        u64::from(self.format)
            | u64::from(self.width) << 8
            | u64::from(self.height) << 23
            | u64::from(self.depth) << 38
            | u64::from(self.kind & 7) << 50
            | u64::from(self.mips & 15) << 53
            | u64::from(self.samples & 15) << 57
            | u64::from(self.tiling) << 61
    }

    pub fn decode(word: u64) -> Self {
        let field = |at: u32, bits: u32| (word >> at) as u32 & ((1 << bits) - 1);
        Self {
            format: field(0, 8),
            width: field(8, 15),
            height: field(23, 15),
            depth: field(38, 12),
            kind: field(50, 3),
            mips: field(53, 4),
            samples: field(57, 4),
            tiling: field(61, 1) != 0,
        }
    }
}

/// In a surface definition's flags: a reserved texture, whose tiles follow its
/// VA range's mappings.
pub const SURFACE_TILED: u32 = 1 << 31;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tile {
    pub level: u32,
    pub slice: u32,
    pub x: u32,
    pub y: u32,
}

/// How a reserved texture's 64 KiB tiles lie in its VA range: slice by slice,
/// each level's tiles in rows, then the slice's packed levels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tiling {
    pub tile_width: u32,
    pub tile_height: u32,
    pub first_packed: u32,
    pub packed_tiles: u32,
    pub width: u32,
    pub height: u32,
    pub slices: u32,
}

impl Tiling {
    pub fn encode(self) -> u64 {
        u64::from(self.first_packed)
            | u64::from(self.packed_tiles) << 8
            | u64::from(self.tile_width) << 32
            | u64::from(self.tile_height) << 48
    }

    pub fn decode(word: u64, placement: Placement) -> Self {
        Self {
            first_packed: word as u32 & 255,
            packed_tiles: (word >> 8) as u32 & 0xff_ffff,
            tile_width: (word >> 32) as u32 & 0xffff,
            tile_height: (word >> 48) as u32,
            width: placement.width,
            height: placement.height,
            slices: match placement.kind {
                3 => 6,
                5 => placement.depth,
                _ => 1,
            },
        }
    }

    pub fn level_tiles(self, level: u32) -> (u32, u32) {
        (
            (self.width >> level)
                .max(1)
                .div_ceil(self.tile_width.max(1)),
            (self.height >> level)
                .max(1)
                .div_ceil(self.tile_height.max(1)),
        )
    }

    fn slice_pages(self) -> u64 {
        (0..self.first_packed)
            .map(|level| {
                let (across, down) = self.level_tiles(level);
                u64::from(across) * u64::from(down)
            })
            .sum::<u64>()
            + u64::from(self.packed_tiles)
    }

    pub fn pages(self) -> u64 {
        self.slice_pages() * u64::from(self.slices)
    }

    /// A tile's page in the VA range. A packed tile counts along `x`.
    pub fn page(self, tile: Tile) -> u64 {
        let level = tile.level.min(self.first_packed);
        let before: u64 = (0..level)
            .map(|level| {
                let (across, down) = self.level_tiles(level);
                u64::from(across) * u64::from(down)
            })
            .sum();
        let within = if tile.level < self.first_packed {
            u64::from(tile.y) * u64::from(self.level_tiles(tile.level).0)
        } else {
            0
        };
        u64::from(tile.slice) * self.slice_pages() + before + within + u64::from(tile.x)
    }

    pub fn tile(self, page: u64) -> Option<Tile> {
        let per_slice = self.slice_pages();
        if per_slice == 0 || page >= self.pages() {
            return None;
        }
        let slice = (page / per_slice) as u32;
        let mut rest = page % per_slice;
        for level in 0..self.first_packed {
            let (across, down) = self.level_tiles(level);
            let count = u64::from(across) * u64::from(down);
            if rest < count {
                return Some(Tile {
                    level,
                    slice,
                    x: (rest % u64::from(across)) as u32,
                    y: (rest / u64::from(across)) as u32,
                });
            }
            rest -= count;
        }
        Some(Tile {
            level: self.first_packed,
            slice,
            x: rest as u32,
            y: 0,
        })
    }
}

pub mod typed {
    pub const FLOAT: u32 = 0;
    pub const UNORM: u32 = 1;
    pub const SNORM: u32 = 2;
    pub const UINT: u32 = 3;
    pub const SINT: u32 = 4;
    /// Whole-element encodings: each ignores the component size and count.
    pub const R10G10B10A2_UNORM: u32 = 5;
    pub const R10G10B10A2_UINT: u32 = 6;
    pub const R11G11B10_FLOAT: u32 = 7;
    pub const B8G8R8A8_UNORM: u32 = 8;

    pub const fn layout(encoding: u32, bytes: u32, count: u32) -> u32 {
        encoding | bytes << 8 | count << 16
    }
}

pub mod indirect {
    pub const DRAW: u32 = 0;
    pub const DRAW_INDEXED: u32 = 1;
    pub const DISPATCH: u32 = 2;
    pub const VERTEX_BUFFER: u32 = 3;
    pub const INDEX_BUFFER: u32 = 4;
    /// The bind point, first root word and how many words.
    pub const CONSTANTS: u32 = 5;
    /// The bind point and root word of a root descriptor.
    pub const DESCRIPTOR: u32 = 6;
}

/// The word that opens a root layout after a shader's tokens and signature.
pub const ROOT_LAYOUT_MAGIC: u32 = 0x08a9_2d13;

pub mod source {
    pub const TABLE: u32 = 0;
    pub const DESCRIPTOR: u32 = 1;
    pub const CONSTANTS: u32 = 2;
    /// A static sampler, at this sampler table index in the entry's word.
    pub const STATIC: u32 = 3;
    /// A descriptor heap itself, from its first descriptor: the resource
    /// heap for word 0, the sampler heap for word 1.
    pub const HEAP: u32 = 4;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayoutEntry {
    /// CBV 0, SRV 1, UAV 2, sampler 3.
    pub kind: u32,
    pub space: u32,
    pub lower: u32,
    /// Inclusive; `u32::MAX` for an unbounded range.
    pub upper: u32,
    pub source: u32,
    /// The root word holding the heap offset, VA or first constant.
    pub word: u32,
    pub offset: u32,
}

macro_rules! operations {
    ($($(#[$attr:meta])* $name:ident = $id:literal,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Operation {
            $($(#[$attr])* $name = $id,)+
        }

        impl Operation {
            pub fn of(token: u32) -> Option<Self> {
                match (token & CONTROLS) >> SHIFT {
                    $($id => Some(Self::$name),)+
                    _ => None,
                }
            }

            /// The control value `Writer::control` shifts past bit 11.
            pub fn control(self) -> u32 {
                (self as u32) << (SHIFT - 11)
            }
        }
    };
}

/// Wave and quad operations, which shader model 6 has and SM5.1 does not: the
/// guest driver lowers each to one private opcode past every D3D opcode, its
/// operation in control bits 14 to 18, clear of saturation (bit 13) and
/// precision (bits 19 to 22). Integer operations take the values' bits;
/// a boolean is all ones or zero.
pub mod wave {
    pub const OPCODE: u32 = 0x400;
    const SHIFT: u32 = 14;
    pub const CONTROLS: u32 = 0x1f << SHIFT;

    operations! {
        IsFirst = 0,
        LaneIndex = 1,
        AnyTrue = 2,
        AllTrue = 3,
        AllEqual = 4,
        AllEqualFloat = 5,
        Ballot = 6,
        ReadFirst = 7,
        ReadLane = 8,
        SumFloat = 9,
        Sum = 10,
        ProductFloat = 11,
        Product = 12,
        MinFloat = 13,
        IMin = 14,
        UMin = 15,
        MaxFloat = 16,
        IMax = 17,
        UMax = 18,
        And = 19,
        Or = 20,
        Xor = 21,
        PrefixSumFloat = 22,
        PrefixSum = 23,
        PrefixProductFloat = 24,
        PrefixProduct = 25,
        PrefixCount = 26,
        QuadReadLane = 27,
        QuadSwapX = 28,
        QuadSwapY = 29,
        QuadSwapDiagonal = 30,
        /// Whether the lane is a pixel shader's helper; false elsewhere.
        IsHelper = 31,
    }

    impl Operation {
        /// An operation within a quad, which HLSL has only in pixel and
        /// compute shaders, and which reads a pixel shader's helper lanes.
        pub fn quad(self) -> bool {
            matches!(
                self,
                Self::QuadReadLane | Self::QuadSwapX | Self::QuadSwapY | Self::QuadSwapDiagonal
            )
        }

        pub fn sources(self) -> usize {
            match self {
                Self::IsFirst | Self::LaneIndex | Self::IsHelper => 0,
                Self::ReadLane | Self::QuadReadLane => 2,
                _ => 1,
            }
        }
    }
}

/// 64-bit atomic operations on a UAV or groupshared memory, which SM5.1 has
/// only for 32-bit words: one private instruction whose control bits 14 to 17
/// name the operation, and a typed UAV holds each value as two 32-bit
/// channels. Its result and value operands are a register's first two lanes,
/// low word first; a compare-exchange reads the compared value before the new
/// one, as `imm_atomic_cmp_exch` does.
pub mod atomic {
    pub const OPCODE: u32 = 0x401;
    const SHIFT: u32 = 14;
    pub const CONTROLS: u32 = 0xf << SHIFT;

    operations! {
        Add = 0,
        And = 1,
        Or = 2,
        Xor = 3,
        IMin = 4,
        IMax = 5,
        UMin = 6,
        UMax = 7,
        Exchange = 8,
        CompareExchange = 9,
    }
}
