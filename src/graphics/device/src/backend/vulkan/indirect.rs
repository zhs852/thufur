//! Indirect work. A draw reads its arguments from the guest's buffer as
//! Vulkan's own, whose layouts D3D's match. A dispatch reads arguments a
//! compute pass first copies from the guest's, zeroed where D3D executes
//! nothing.
use super::{
    ALLOCATION, INVALID, RENDERER, Vulkan, error,
    pipelines::{self, PassLayout},
    sm5::owned,
    unsupported,
};
use crate::backend::*;
use ash::vk;
use thufur_shader::spirv;

/// The pass before an indirect dispatch.
pub struct Arguments {
    layout: PassLayout,
    pipeline: vk::Pipeline,
}

impl Arguments {
    fn new(device: &ash::Device) -> Result<Self, vk::Result> {
        let layout = PassLayout::new(
            device,
            [
                spirv::DISPATCH_SOURCE,
                spirv::DISPATCH_ARGUMENTS,
                spirv::DISPATCH_COUNT,
            ],
            vk::DescriptorType::STORAGE_BUFFER,
            vk::ShaderStageFlags::COMPUTE,
            spirv::DISPATCH_CONSTANTS,
        )?;
        let pipeline = pipelines::module(device, &spirv::dispatch_arguments())
            .and_then(|module| {
                let made = pipelines::compute_pipeline(device, layout.pipeline, module, false);
                // SAFETY: A pipeline does not need its module once made.
                unsafe { device.destroy_shader_module(module, None) };
                made
            })
            .inspect_err(|_| layout.destroy(device))?;
        Ok(Self { layout, pipeline })
    }

    pub fn destroy(&mut self, device: &ash::Device) {
        // SAFETY: No dispatch still uses the pipeline.
        unsafe { device.destroy_pipeline(self.pipeline, None) };
        self.layout.destroy(device);
    }
}

/// An indirect draw's arguments and, for an indexed one, its indices.
pub struct Planned {
    pub arguments: (vk::Buffer, u64),
    pub indices: Option<(vk::Buffer, u64, vk::IndexType)>,
}

/// The vertices of one primitive of an SVGA3D topology.
fn primitive(topology: u32) -> u32 {
    match topology {
        2 => 1,
        3 | 4 => 2,
        1 | 5 => 3,
        7 | 8 => 4,
        9 | 10 => 6,
        patch => patch.saturating_sub(10),
    }
}

impl Vulkan {
    /// On a device that forbids a base instance with a divisor, move the
    /// per-instance inputs as for a direct draw. Only that case needs a readback.
    pub(super) fn draw_arguments(&self, plan: &Planned) -> Result<[u32; 5], i32> {
        let indexed = plan.indices.is_some();
        let bytes = if indexed { 20 } else { 16 };
        let staging = self.staging(bytes).ok_or(ALLOCATION)?;
        let (buffer, offset) = plan.arguments;
        let copy = vk::BufferCopy::default()
            .src_offset(offset)
            .size(bytes as u64);
        self.record(|device, commands| {
            // SAFETY: The plan checked the range and both buffers live through the flush.
            unsafe { device.cmd_copy_buffer(commands, buffer, staging.buffer, &[copy]) };
        });
        let mut args = [0; 5];
        let read = self.flush();
        if read {
            for (word, bytes) in args.iter_mut().zip(staging.bytes().as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*bytes);
            }
            if !indexed {
                args.swap(3, 4);
            }
        }
        staging.free(self.device());
        read.then_some(args).ok_or(RENDERER)
    }

    /// Plans an indirect draw. Its counts live on the GPU, so the plan
    /// claims one primitive for the device to draw at all, and the GPU
    /// reads the real ones.
    pub(super) fn plan_indirect(
        &self,
        input: &ThufurIndirectDrawInput,
    ) -> Result<(ThufurIndirectDrawPlan, Option<Owned>), i32> {
        if !self.context.features.indirect {
            return Err(unsupported("indirect draws", INVALID));
        }
        let (buffer, size) = self.native_buffer(input.arguments).ok_or(INVALID)?;
        let words = if input.indexed != 0 { 5 } else { 4 };
        let offset = u64::from(input.argument_offset);
        if offset % 4 != 0 || offset + words * 4 > size {
            return Err(INVALID);
        }
        let indices = if input.indexed == 0 {
            None
        } else {
            let (indices, size) = self
                .native_buffer(input.indices)
                .ok_or_else(|| unsupported("indexed draws without an index buffer", INVALID))?;
            let (width, offset) = (input.index_width, u64::from(input.index_offset));
            let kind = match width {
                2 => vk::IndexType::UINT16,
                4 => vk::IndexType::UINT32,
                _ => return Err(INVALID),
            };
            if offset % u64::from(width) != 0 || offset >= size {
                return Err(unsupported("unaligned index buffer offsets", INVALID));
            }
            Some((indices, offset, kind))
        };
        let plan = ThufurIndirectDrawPlan {
            handle: std::ptr::null_mut(),
            vertices: primitive(input.topology),
            topology: input.topology,
        };
        let planned = owned(Planned {
            arguments: (buffer, offset),
            indices,
        });
        Ok((
            ThufurIndirectDrawPlan {
                handle: planned.handle(),
                ..plan
            },
            Some(planned),
        ))
    }

    /// Records the pass that writes an indirect dispatch's arguments, and
    /// returns where they are.
    pub(super) fn dispatch_arguments(
        &self,
        d: &ThufurSM5Dispatch,
    ) -> Result<(vk::Buffer, u64), i32> {
        let (source, size) = self.native_buffer(d.arguments).ok_or(INVALID)?;
        let first = u64::from(d.argument_offset);
        if first % 4 != 0 || first + 12 > size {
            return Err(INVALID);
        }
        let (count, at) = if d.count.is_null() {
            (source, 0)
        } else {
            let (count, size) = self.native_buffer(d.count).ok_or(INVALID)?;
            let at = u64::from(d.count_offset);
            if at % 4 != 0 || at + 4 > size {
                return Err(INVALID);
            }
            (count, at)
        };
        let device = self.device();
        let mut pass = self.arguments.borrow_mut();
        if pass.is_none() {
            *pass = Some(Arguments::new(device).map_err(error)?);
        }
        let pass = pass.as_ref().unwrap();
        let align = self.context.limits.min_storage_buffer_offset_alignment as usize;
        let mut commands = self.commands.borrow_mut();
        let (stream, offsets) = commands
            .upload(&self.context, &[&[0; 12]], align.max(4))
            .map_err(error)?;
        let set = commands
            .descriptors(device, pass.layout.set)
            .map_err(error)?;
        drop(commands);
        // Each descriptor views only the words the pass reads, as a
        // D3D12 buffer is its window, larger than a storage descriptor may
        // view.
        let around = |buffer, at: u64, bytes: u64| {
            let offset = at - at % align as u64;
            let info = vk::DescriptorBufferInfo {
                buffer,
                offset,
                range: at - offset + bytes,
            };
            (info, ((at - offset) / 4) as u32)
        };
        let (arguments, first) = around(source, first, 12);
        let (counted, at) = around(count, at, 4);
        let infos = [
            arguments,
            vk::DescriptorBufferInfo {
                buffer: stream,
                offset: offsets[0],
                range: 12,
            },
            counted,
        ];
        let writes: Vec<_> = [
            spirv::DISPATCH_SOURCE,
            spirv::DISPATCH_ARGUMENTS,
            spirv::DISPATCH_COUNT,
        ]
        .into_iter()
        .zip(&infos)
        .map(|(binding, info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(binding)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(std::slice::from_ref(info))
        })
        .collect();
        // SAFETY: The set is unused and every write's info is live.
        unsafe { device.update_descriptor_sets(&writes, &[]) };
        // D3D runs no more than 65535 groups in a dimension.
        let limits = self
            .context
            .limits
            .max_compute_work_group_count
            .map(|n| n.min(65535));
        let constants = [
            first,
            at,
            (!d.count.is_null()).into(),
            d.count_index,
            limits[0],
            limits[1],
            limits[2],
            0,
        ];
        let (pipeline, layout) = (pass.pipeline, pass.layout.pipeline);
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the pipeline, layout, set
            // and buffers live until it ran.
            unsafe {
                device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::COMPUTE, pipeline);
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::COMPUTE,
                    layout,
                    0,
                    &[set],
                    &[],
                );
                device.cmd_push_constants(
                    commands,
                    layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    zerocopy::IntoBytes::as_bytes(&constants),
                );
                device.cmd_dispatch(commands, 1, 1, 1);
            }
        });
        Ok((stream, offsets[0]))
    }
}
