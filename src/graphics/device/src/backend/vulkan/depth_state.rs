//! D16 and D15S1 saved words are 32 bits each, holding a 16-bit texel.
//! D32 round-trips only to 24-bit float precision, and D15S1's stencil bit has
//! no plane here.
use super::images::Image;
use ash::vk;
use thufur_svga::pixels::depth::planes;

#[derive(Clone, Copy)]
pub(super) enum Depth {
    Unorm(u32, u32),
    Float(f32),
}

fn maximum(bits: u32) -> u64 {
    (1u64 << bits) - 1
}

impl Depth {
    fn unorm(self, bits: u32) -> u32 {
        match self {
            Self::Unorm(from, value) if from == bits => value,
            Self::Unorm(from, value) => {
                let (to, from) = (maximum(bits), maximum(from));
                ((u64::from(value) * to * 2 + from) / (2 * from)) as u32
            }
            Self::Float(value) => {
                (f64::from(value).clamp(0., 1.) * maximum(bits) as f64).round() as u32
            }
        }
    }

    pub(super) fn float(self) -> f32 {
        match self {
            Self::Float(value) => value,
            Self::Unorm(bits, value) => (f64::from(value) / maximum(bits) as f64) as f32,
        }
    }
}

pub(super) fn split(storage: u32, raw: &[u8]) -> (Depth, u8) {
    let word = |at: usize| word(&raw[at..]);
    let half = || u32::from(u16::from_le_bytes([raw[0], raw[1]]));
    match storage {
        7 => (Depth::Unorm(32, word(0)), 0),
        8 => (Depth::Unorm(16, half()), 0),
        9 => (Depth::Unorm(24, word(0) >> 8), raw[0]),
        10 => (Depth::Unorm(15, half() >> 1), raw[0] & 1),
        61 => (Depth::Float(f32::from_bits(word(0))), raw[4]),
        76 => (Depth::Float(f32::from_bits(word(0))), 0),
        _ => (Depth::Unorm(24, word(0) & 0xff_ffff), raw[3]),
    }
}

pub(super) fn join(storage: u32, depth: Depth, stencil: u8, raw: &mut [u8]) {
    let mut put = |value: u32| raw[..4].copy_from_slice(&value.to_le_bytes());
    match storage {
        7 => put(depth.unorm(32)),
        8 => raw[..2].copy_from_slice(&(depth.unorm(16) as u16).to_le_bytes()),
        9 => put(depth.unorm(24) << 8 | u32::from(stencil)),
        10 => raw[..2].copy_from_slice(
            &((depth.unorm(15) << 1 | u32::from(stencil & 1)) as u16).to_le_bytes(),
        ),
        61 => {
            put(depth.float().to_bits());
            raw[4..8].copy_from_slice(&u32::from(stencil).to_le_bytes());
        }
        76 => put(depth.float().to_bits()),
        _ => put(depth.unorm(24) | u32::from(stencil) << 24),
    }
}

#[derive(Clone, Copy, Debug)]
enum Aspect {
    Unorm16,
    Unorm24,
    Float,
}

impl Aspect {
    fn of(format: vk::Format) -> Option<Self> {
        Some(match format {
            vk::Format::D16_UNORM => Self::Unorm16,
            vk::Format::X8_D24_UNORM_PACK32 | vk::Format::D24_UNORM_S8_UINT => Self::Unorm24,
            vk::Format::D32_SFLOAT | vk::Format::D32_SFLOAT_S8_UINT => Self::Float,
            _ => return None,
        })
    }

    fn unit(self) -> usize {
        match self {
            Self::Unorm16 => 2,
            _ => 4,
        }
    }

    fn read(self, bytes: &[u8]) -> Depth {
        match self {
            Self::Unorm16 => Depth::Unorm(16, u32::from(u16::from_le_bytes([bytes[0], bytes[1]]))),
            Self::Unorm24 => Depth::Unorm(24, word(bytes) & 0xff_ffff),
            Self::Float => Depth::Float(f32::from_bits(word(bytes))),
        }
    }

    fn write(self, depth: Depth, bytes: &mut [u8]) {
        match self {
            Self::Unorm16 => bytes[..2].copy_from_slice(&(depth.unorm(16) as u16).to_le_bytes()),
            Self::Unorm24 => bytes[..4].copy_from_slice(&depth.unorm(24).to_le_bytes()),
            Self::Float => bytes[..4].copy_from_slice(&depth.float().to_bits().to_le_bytes()),
        }
    }
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

/// Vulkan buffer copies carry one aspect each. Depth and stencil both
/// need four-byte aligned offsets, even between small guest rectangles.
pub(super) struct Layout {
    storage: u32,
    aspect: Aspect,
    planes: usize,
    stride: usize,
    pub bytes: usize,
}

impl Layout {
    pub fn new(
        image: &Image,
        regions: &mut Vec<vk::BufferImageCopy>,
        packed: usize,
        words: bool,
    ) -> Option<Self> {
        let aspect = Aspect::of(image.format)?;
        let storage = planes::storage_format(image.svga);
        let raw = planes::unit(storage) as usize;
        let stride = if words { raw.max(4) } else { raw };
        let stencil = image.aspect.contains(vk::ImageAspectFlags::STENCIL);
        let planes = 1 + usize::from(stencil);
        let mut bytes = 0;
        let mut texels = 0;
        let mut copies = Vec::with_capacity(regions.len() * planes);
        for region in regions.iter() {
            let count = texel_count(region);
            texels += count;
            let mut add = |plane, unit: usize| {
                let mut copy = *region;
                copy.image_subresource.aspect_mask = plane;
                copy.buffer_offset = bytes as u64;
                copies.push(copy);
                bytes += (count * unit).next_multiple_of(4);
            };
            add(vk::ImageAspectFlags::DEPTH, aspect.unit());
            if stencil {
                add(vk::ImageAspectFlags::STENCIL, 1);
            }
        }
        if raw == 0 || texels * stride != packed {
            return None;
        }
        *regions = copies;
        Some(Self {
            storage,
            aspect,
            planes,
            stride,
            bytes,
        })
    }

    fn offsets<'a>(
        &self,
        regions: &'a [vk::BufferImageCopy],
    ) -> impl Iterator<Item = (usize, Option<usize>)> + 'a {
        let unit = self.aspect.unit();
        regions.chunks_exact(self.planes).flat_map(move |pair| {
            let base = pair[0].buffer_offset as usize;
            let stencil = pair.get(1).map(|copy| copy.buffer_offset as usize);
            (0..texel_count(&pair[0])).map(move |i| (base + i * unit, stencil.map(|s| s + i)))
        })
    }

    pub fn upload(&self, regions: &[vk::BufferImageCopy], data: &[u8], buffer: &mut [u8]) -> bool {
        let raw = planes::unit(self.storage) as usize;
        for (src, (d, s)) in data.chunks_exact(self.stride).zip(self.offsets(regions)) {
            if src[raw..].iter().any(|&b| b != 0) {
                return false;
            }
            let (depth, stencil) = split(self.storage, src);
            self.aspect.write(depth, &mut buffer[d..]);
            if let Some(at) = s {
                buffer[at] = stencil;
            }
        }
        true
    }

    pub fn read(&self, regions: &[vk::BufferImageCopy], buffer: &[u8], data: &mut [u8]) {
        for (dest, (d, s)) in data
            .chunks_exact_mut(self.stride)
            .zip(self.offsets(regions))
        {
            let depth = self.aspect.read(&buffer[d..]);
            let stencil = s.map_or(0, |at| buffer[at]);
            dest.fill(0);
            join(self.storage, depth, stencil, dest);
        }
    }
}

fn texel_count(region: &vk::BufferImageCopy) -> usize {
    let extent = region.image_extent;
    extent.width as usize * extent.height as usize * extent.depth as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_round_trip() {
        for (storage, format, raw) in [
            (8, vk::Format::D16_UNORM, vec![0x34, 0x12]),
            (10, vk::Format::D16_UNORM, vec![0x34, 0x12]),
            (
                9,
                vk::Format::D24_UNORM_S8_UINT,
                vec![0x5a, 0x56, 0x34, 0x12],
            ),
            (
                9,
                vk::Format::D32_SFLOAT_S8_UINT,
                vec![0x5a, 0xff, 0xff, 0xff],
            ),
            (
                80,
                vk::Format::D24_UNORM_S8_UINT,
                vec![0x56, 0x34, 0x12, 0x5a],
            ),
            (76, vk::Format::D32_SFLOAT, 0.25f32.to_le_bytes().to_vec()),
        ] {
            let aspect = Aspect::of(format).unwrap();
            let (depth, stencil) = split(storage, &raw);
            let mut texel = vec![0; aspect.unit()];
            aspect.write(depth, &mut texel);
            let mut back = vec![0; raw.len()];
            join(storage, aspect.read(&texel), stencil, &mut back);
            assert_eq!(back, raw, "format {storage} as {format:?}");
        }
    }
}
