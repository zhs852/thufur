/// D3D11.3 functional spec 5.3.9.5 permits raw R32 UAVs of these typeless images.
pub fn uav_cast(resource: u32, view: u32) -> bool {
    matches!(resource, 64 | 67 | 72 | 75 | 114 | 116) && matches!(view, 34 | 77 | 78 | 131)
}

pub fn uav_cast_storage(format: u32) -> bool {
    matches!(super::storage_format(format), 1 | 2 | 34 | 35 | 68 | 126)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UavComponent {
    Float,
    Unorm,
    Snorm,
    Uint,
    Sint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedUavFormat {
    pub component: UavComponent,
    pub bits: [u8; 4],
}

impl TypedUavFormat {
    pub fn bytes(self) -> u32 {
        self.bits.into_iter().map(u32::from).sum::<u32>() / 8
    }

    pub fn shader_return(self) -> u32 {
        match self.component {
            UavComponent::Sint => 3,
            UavComponent::Uint => 4,
            _ => 5,
        }
    }

    /// Uint clears copy low component bits without numeric format conversion.
    pub fn clear_uint(self, values: [u32; 4]) -> [u8; 16] {
        let mut packed = 0u128;
        let mut shift = 0;
        for (bits, value) in self.bits.into_iter().zip(values) {
            if bits != 0 {
                packed |= u128::from(value & (u32::MAX >> (32 - bits))) << shift;
                shift += u32::from(bits);
            }
        }
        packed.to_le_bytes()
    }
}

pub fn typed_uav_format(format: u32) -> Option<TypedUavFormat> {
    use UavComponent::*;
    let (component, bits) = match format {
        25 | 122 => (Float, [32; 4]),
        36 | 125 => (Float, [32, 32, 0, 0]),
        34 | 131 => (Float, [32, 0, 0, 0]),
        24 => (Float, [16; 4]),
        35 | 128 => (Float, [16, 16, 0, 0]),
        33 | 133 => (Float, [16, 0, 0, 0]),
        66 => (Float, [11, 11, 10, 0]),
        41 | 124 => (Unorm, [16; 4]),
        40 | 129 => (Unorm, [16, 16, 0, 0]),
        88 => (Unorm, [16, 0, 0, 0]),
        68 => (Unorm, [8; 4]),
        84 => (Unorm, [8, 8, 0, 0]),
        93 => (Unorm, [8, 0, 0, 0]),
        126 => (Unorm, [10, 10, 10, 2]),
        32 | 135 => (Unorm, [0, 0, 0, 8]),
        55 => (Snorm, [16; 4]),
        130 => (Snorm, [16, 16, 0, 0]),
        90 => (Snorm, [16, 0, 0, 0]),
        127 => (Snorm, [8; 4]),
        132 => (Snorm, [8, 8, 0, 0]),
        95 => (Snorm, [8, 0, 0, 0]),
        47 => (Uint, [32; 4]),
        58 => (Uint, [32, 32, 0, 0]),
        77 => (Uint, [32, 0, 0, 0]),
        54 => (Uint, [16; 4]),
        73 => (Uint, [16, 16, 0, 0]),
        89 => (Uint, [16, 0, 0, 0]),
        70 => (Uint, [8; 4]),
        85 => (Uint, [8, 8, 0, 0]),
        94 => (Uint, [8, 0, 0, 0]),
        65 => (Uint, [10, 10, 10, 2]),
        48 => (Sint, [32; 4]),
        59 => (Sint, [32, 32, 0, 0]),
        78 => (Sint, [32, 0, 0, 0]),
        56 => (Sint, [16; 4]),
        74 => (Sint, [16, 16, 0, 0]),
        91 => (Sint, [16, 0, 0, 0]),
        71 => (Sint, [8; 4]),
        86 => (Sint, [8, 8, 0, 0]),
        96 => (Sint, [8, 0, 0, 0]),
        _ => return None,
    };
    Some(TypedUavFormat { component, bits })
}
