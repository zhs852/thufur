//! What a draw's units sample: a view of the bound image, or of a
//! placeholder that reads (0, 0, 0, 1) where none is bound, through a
//! sampler object made for the unit's state.
use super::{INVALID, Vulkan, error, formats, images::Image, images::Shape, unsupported};
use crate::backend::*;
use ash::vk;
use thufur_svga::mips::TextureKind;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SamplerKey {
    min: vk::Filter,
    mag: vk::Filter,
    mip: vk::SamplerMipmapMode,
    address: [vk::SamplerAddressMode; 3],
    border: vk::BorderColor,
    /// A custom border's RGBA float bits.
    custom: [u32; 4],
    /// The depth comparison, if the sampler compares.
    compare: Option<vk::CompareOp>,
    reduction: vk::SamplerReductionMode,
    /// Float bits.
    bias: u32,
    anisotropy: u32,
    min_lod: u32,
    max_lod: u32,
}

/// The placeholder images, one of each kind a legacy unit declares.
#[derive(Default)]
pub struct Placeholders {
    made: Vec<(TextureKind, Image, vk::ImageView)>,
}

impl Placeholders {
    pub fn destroy(&mut self, device: &ash::Device) {
        for (_, image, view) in self.made.drain(..) {
            // SAFETY: The GPU is idle and nothing else holds the view.
            unsafe { device.destroy_image_view(view, None) };
            image.free(device);
        }
    }
}

fn view_type(kind: TextureKind) -> vk::ImageViewType {
    match kind {
        TextureKind::Cube => vk::ImageViewType::CUBE,
        TextureKind::Volume => vk::ImageViewType::TYPE_3D,
        _ => vk::ImageViewType::TYPE_2D,
    }
}

impl Vulkan {
    /// The view an unbound unit of `kind` samples.
    pub(super) fn placeholder(&self, kind: TextureKind) -> Result<vk::ImageView, i32> {
        if let Some((.., view)) = self
            .placeholders
            .borrow()
            .made
            .iter()
            .find(|made| made.0 == kind)
        {
            return Ok(*view);
        }
        let shape = Shape {
            kind,
            layers: if kind == TextureKind::Cube { 6 } else { 1 },
            ..Shape::flat(
                2,
                vk::Format::B8G8R8A8_UNORM,
                vk::ImageAspectFlags::COLOR,
                1,
                1,
            )
        };
        let image =
            Image::new(&self.context, &mut self.commands.borrow_mut(), shape).map_err(error)?;
        let range = image.range();
        let target = image.image;
        self.record(|device, commands| {
            let black = vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            };
            // SAFETY: The buffer is recording and the image is live.
            unsafe {
                device.cmd_clear_color_image(
                    commands,
                    target,
                    vk::ImageLayout::GENERAL,
                    &black,
                    &[range],
                );
            }
        });
        let info = vk::ImageViewCreateInfo::default()
            .image(image.image)
            .view_type(view_type(kind))
            .format(image.format)
            .subresource_range(range);
        // SAFETY: The image is live and the range is all of it.
        let view = match unsafe { self.device().create_image_view(&info, None) } {
            Ok(view) => view,
            Err(failure) => {
                self.commands.borrow_mut().retire(image);
                return Err(error(failure));
            }
        };
        self.placeholders
            .borrow_mut()
            .made
            .push((kind, image, view));
        Ok(view)
    }

    /// A view of a bound image as a unit samples it, kept until the
    /// commands using it ran.
    pub(super) fn texture_view(
        &self,
        image: &Image,
        state: &draw::Sampler,
    ) -> Result<vk::ImageView, i32> {
        if state.view_format != 0 || state.buffer_elements != 0 || state.compare != 0 {
            return Err(INVALID);
        }
        let depth = image.aspect != vk::ImageAspectFlags::COLOR;
        let format = if state.gamma == 2.2 && !depth {
            formats::srgb(image.format)
                .ok_or_else(|| unsupported("sRGB sampling of this format", INVALID))?
        } else {
            image.format
        };
        let (first, levels) = if state.view.levels == 0 {
            (0, image.levels)
        } else {
            (state.view.first_level, state.view.levels)
        };
        if first + levels > image.levels {
            return Err(INVALID);
        }
        let filters = vk::FormatFeatureFlags::SAMPLED_IMAGE
            | if state.min >= 2 || state.mag >= 2 || state.mip == 2 {
                vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR
            } else {
                vk::FormatFeatureFlags::empty()
            };
        if !self.renders(format, filters) {
            return Err(unsupported("sampling this format with its filter", INVALID));
        }
        let range = vk::ImageSubresourceRange {
            aspect_mask: if depth {
                vk::ImageAspectFlags::DEPTH
            } else {
                image.aspect
            },
            base_mip_level: first,
            level_count: levels,
            base_array_layer: 0,
            layer_count: image.layers,
        };
        let components = if depth && image.compare == 0 {
            // A depth read fills every color channel, as D3D9's INTZ does.
            let red = vk::ComponentSwizzle::R;
            vk::ComponentMapping {
                r: red,
                g: red,
                b: red,
                a: vk::ComponentSwizzle::ONE,
            }
        } else if formats::opaque(image.svga) {
            vk::ComponentMapping {
                a: vk::ComponentSwizzle::ONE,
                ..Default::default()
            }
        } else {
            vk::ComponentMapping::default()
        };
        let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
        let info = vk::ImageViewCreateInfo::default()
            .push_next(&mut usage)
            .image(image.image)
            .view_type(view_type(image.kind))
            .format(format)
            .components(components)
            .subresource_range(range);
        // SAFETY: The image is live and the range lies inside it.
        let view = unsafe { self.device().create_image_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    /// The sampler for a unit's effective state over `levels` levels,
    /// comparing depth as `compare` says.
    pub(super) fn sampler(
        &self,
        state: &draw::Sampler,
        levels: u32,
        cube: bool,
        compare: Option<vk::CompareOp>,
    ) -> Result<vk::Sampler, i32> {
        let address = [state.u, state.v, state.w].map(|value| address(value, cube));
        let (border, custom) = self.border(
            &address,
            thufur_svga::pixels::clear_color(state.border, false),
        )?;
        let anisotropy = self.anisotropy(state.min, state.anisotropy);
        // MIP NONE samples the view's first level alone.
        let base = if state.mip == 0 {
            0.0
        } else {
            state.mip_base.min(levels.saturating_sub(1)) as f32
        };
        let min_lod = base.max(state.min_lod);
        let max_lod = if state.mip == 0 {
            min_lod
        } else {
            state.max_lod.max(min_lod)
        };
        let limit = self.context.limits.max_sampler_lod_bias;
        self.made_sampler(SamplerKey {
            min: filter(state.min),
            mag: filter(state.mag),
            mip: mip(state.mip),
            address,
            border,
            custom,
            compare,
            reduction: vk::SamplerReductionMode::WEIGHTED_AVERAGE,
            bias: state.lod_bias.clamp(-limit, limit).to_bits(),
            anisotropy: anisotropy.to_bits(),
            min_lod: min_lod.to_bits(),
            max_lod: max_lod.to_bits(),
        })
    }

    /// The sampler an SM5 stage's state describes, comparing depth when
    /// it names a comparison that the shader does not compute.
    pub(super) fn sm5_sampler(
        &self,
        state: &ThufurSM5Sampler,
        computed: bool,
    ) -> Result<vk::Sampler, i32> {
        let reduction = match state.reduction {
            0 => vk::SamplerReductionMode::WEIGHTED_AVERAGE,
            1 | 2 if !self.context.features.minmax => {
                return Err(unsupported("minimum and maximum filtering", INVALID));
            }
            1 => vk::SamplerReductionMode::MIN,
            2 => vk::SamplerReductionMode::MAX,
            _ => return Err(INVALID),
        };
        if state.flags != 0 {
            return Err(unsupported("unnormalized sampler coordinates", INVALID));
        }
        let address = [state.u, state.v, state.w].map(|value| address(value, false));
        let (border, custom) = self.border(&address, state.border)?;
        let anisotropy = self.anisotropy(state.min, state.anisotropy);
        let compare = (state.compare != 0 && !computed)
            .then(|| vk::CompareOp::from_raw(state.compare as i32 - 1));
        let limit = self.context.limits.max_sampler_lod_bias;
        self.made_sampler(SamplerKey {
            min: filter(state.min),
            mag: filter(state.mag),
            mip: mip(state.mip),
            address,
            border,
            custom,
            compare,
            reduction,
            bias: state.lod_bias.clamp(-limit, limit).to_bits(),
            anisotropy: anisotropy.to_bits(),
            min_lod: state.min_lod.to_bits(),
            max_lod: state.max_lod.max(state.min_lod).to_bits(),
        })
    }

    /// The border color of RGBA `color`, and a custom one's float bits,
    /// where any address mode uses it.
    fn border(
        &self,
        address: &[vk::SamplerAddressMode; 3],
        color: [f32; 4],
    ) -> Result<(vk::BorderColor, [u32; 4]), i32> {
        if address.contains(&vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE)
            && !self.context.features.mirror_once
        {
            return Err(unsupported("mirror-once addressing", INVALID));
        }
        let border = match color {
            _ if !address.contains(&vk::SamplerAddressMode::CLAMP_TO_BORDER) => {
                vk::BorderColor::FLOAT_TRANSPARENT_BLACK
            }
            [0., 0., 0., 0.] => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
            [0., 0., 0., 1.] => vk::BorderColor::FLOAT_OPAQUE_BLACK,
            [1., 1., 1., 1.] => vk::BorderColor::FLOAT_OPAQUE_WHITE,
            _ if self.context.features.border_colors => vk::BorderColor::FLOAT_CUSTOM_EXT,
            _ => {
                return Err(unsupported(
                    "border colors other than black or white",
                    INVALID,
                ));
            }
        };
        let custom = if border == vk::BorderColor::FLOAT_CUSTOM_EXT {
            color.map(f32::to_bits)
        } else {
            [0; 4]
        };
        Ok((border, custom))
    }

    /// The anisotropy an anisotropic minification filter samples with.
    fn anisotropy(&self, min: u32, anisotropy: u32) -> f32 {
        if min == 3 && anisotropy > 1 && self.context.features.anisotropy {
            (anisotropy as f32).min(self.context.limits.max_sampler_anisotropy)
        } else {
            1.0
        }
    }

    /// The sampler object for `key`, made once.
    fn made_sampler(&self, key: SamplerKey) -> Result<vk::Sampler, i32> {
        if let Some(&sampler) = self.samplers.borrow().get(&key) {
            return Ok(sampler);
        }
        let mut custom = vk::SamplerCustomBorderColorCreateInfoEXT::default().custom_border_color(
            vk::ClearColorValue {
                float32: key.custom.map(f32::from_bits),
            },
        );
        let mut reduction =
            vk::SamplerReductionModeCreateInfo::default().reduction_mode(key.reduction);
        let anisotropy = f32::from_bits(key.anisotropy);
        let mut info = vk::SamplerCreateInfo::default()
            .min_filter(key.min)
            .mag_filter(key.mag)
            .mipmap_mode(key.mip)
            .address_mode_u(key.address[0])
            .address_mode_v(key.address[1])
            .address_mode_w(key.address[2])
            .border_color(key.border)
            .compare_enable(key.compare.is_some())
            .compare_op(key.compare.unwrap_or(vk::CompareOp::NEVER))
            .mip_lod_bias(f32::from_bits(key.bias))
            .anisotropy_enable(anisotropy > 1.0)
            .max_anisotropy(anisotropy)
            .min_lod(f32::from_bits(key.min_lod))
            .max_lod(f32::from_bits(key.max_lod));
        if key.border == vk::BorderColor::FLOAT_CUSTOM_EXT {
            info = info.push_next(&mut custom);
        }
        if key.reduction != vk::SamplerReductionMode::WEIGHTED_AVERAGE {
            info = info.push_next(&mut reduction);
        }
        // SAFETY: The device and the create info are live.
        let sampler = unsafe { self.device().create_sampler(&info, None) }.map_err(error)?;
        self.samplers.borrow_mut().insert(key, sampler);
        Ok(sampler)
    }
}

/// How a shader computes a comparison through a color view, which its
/// sampler does not make: the sampler's function and whether it filters
/// linearly.
#[derive(Clone, Copy)]
pub struct Comparison {
    pub function: vk::CompareOp,
    pub linear: bool,
}

impl Comparison {
    /// From a sampler's comparison, D3D's, one past `VkCompareOp`'s, and its
    /// magnification filter.
    pub fn new(compare: u32, mag: u32) -> Self {
        Self {
            function: vk::CompareOp::from_raw(compare.saturating_sub(1) as i32),
            linear: filter(mag) == vk::Filter::LINEAR,
        }
    }
}

fn filter(value: u32) -> vk::Filter {
    if value >= 2 {
        vk::Filter::LINEAR
    } else {
        vk::Filter::NEAREST
    }
}

fn mip(value: u32) -> vk::SamplerMipmapMode {
    if value == 2 {
        vk::SamplerMipmapMode::LINEAR
    } else {
        vk::SamplerMipmapMode::NEAREST
    }
}

/// A D3D address mode; a cube's is always clamped.
fn address(value: u32, cube: bool) -> vk::SamplerAddressMode {
    match value {
        _ if cube => vk::SamplerAddressMode::CLAMP_TO_EDGE,
        1 => vk::SamplerAddressMode::REPEAT,
        2 => vk::SamplerAddressMode::MIRRORED_REPEAT,
        4 => vk::SamplerAddressMode::CLAMP_TO_BORDER,
        5 => vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE,
        _ => vk::SamplerAddressMode::CLAMP_TO_EDGE,
    }
}

impl DepthTextures for Vulkan {
    fn prepare(&self, slot: u32, compare: u32) -> i32 {
        let mut images = self.images.borrow_mut();
        let Some(image) = images.get_mut(&slot) else {
            return INVALID;
        };
        if !image.aspect.contains(vk::ImageAspectFlags::DEPTH) || compare > 2 {
            return INVALID;
        }
        image.compare = compare;
        0
    }
}
