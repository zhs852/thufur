//! Recording a legacy draw: its records grouped into runs of triangles,
//! points and lines, each run drawn in passes under its own state.
use super::{INVALID, Vulkan, commands::Shared, error, queries::Counted};
use crate::backend::*;
use ash::vk;
use std::slice;
use thufur_shader::spirv;

/// What a run of records draws.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Triangles,
    /// Two records of six vertices a point.
    Points,
    /// A record's first two vertices, and whether no strip goes on from it.
    Line {
        ends: bool,
    },
}

pub struct Run {
    pub shape: Shape,
    pub first: u32,
    pub count: u32,
}

/// A draw's records of three vertices, grouped where they draw alike.
pub fn runs(markers: Option<&[u8]>, records: u32) -> Result<Vec<Run>, i32> {
    let Some(markers) = markers else {
        return Ok(vec![Run {
            shape: Shape::Triangles,
            first: 0,
            count: records * 3,
        }]);
    };
    let mut runs: Vec<Run> = Vec::new();
    let mut record = 0;
    while record < markers.len() {
        let (shape, records) = match u32::from(markers[record]) {
            THUFUR_PRIMITIVE_TRIANGLE => (Shape::Triangles, 1),
            THUFUR_PRIMITIVE_POINT if markers.get(record + 1) == Some(&markers[record]) => {
                (Shape::Points, 2)
            }
            THUFUR_PRIMITIVE_LINE | THUFUR_PRIMITIVE_LINE_CONTINUE => {
                let next = markers.get(record + 1).map(|&k| u32::from(k));
                let ends = next != Some(THUFUR_PRIMITIVE_LINE_CONTINUE);
                (Shape::Line { ends }, 1)
            }
            _ => return Err(INVALID),
        };
        let first = record as u32 * 3;
        match runs.last_mut() {
            Some(run) if run.shape == shape && !matches!(shape, Shape::Line { .. }) => {
                run.count += records * 3
            }
            _ => runs.push(Run {
                shape,
                first,
                count: if let Shape::Line { .. } = shape {
                    2
                } else {
                    records * 3
                },
            }),
        }
        record += records as usize;
    }
    Ok(runs)
}

/// A target's attachment, loaded and stored in the general layout.
pub fn attachment(view: vk::ImageView) -> vk::RenderingAttachmentInfo<'static> {
    vk::RenderingAttachmentInfo::default()
        .image_view(view)
        .image_layout(vk::ImageLayout::GENERAL)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::STORE)
}

/// A comparison function as SVGA numbers it.
pub fn compare(function: u32) -> vk::CompareOp {
    vk::CompareOp::from_raw(function as i32 - 1)
}

/// A face's stencil function, fail, depth-fail and pass operations,
/// reference, and read and write masks.
pub type Face = [u32; 7];

/// The front and back faces' stencil state; one-sided state is the front's.
pub fn faces(ds: &ThufurDepthStencilState) -> (Face, Face) {
    let front = [
        ds.stencil_func,
        ds.fail,
        ds.depth_fail,
        ds.pass,
        ds.reference,
        ds.read_mask,
        ds.write_mask,
    ];
    let back = if ds.two_sided != 0 {
        [
            ds.back_func,
            ds.back_fail,
            ds.back_depth_fail,
            ds.back_pass,
            ds.back_reference,
            ds.back_read_mask,
            ds.back_write_mask,
        ]
    } else {
        front
    };
    (front, back)
}

/// Records one face's stencil state.
///
/// # Safety
/// `commands` is recording.
pub unsafe fn stencil(
    device: &ash::Device,
    commands: vk::CommandBuffer,
    face: vk::StencilFaceFlags,
    [function, fail, depth_fail, pass, reference, read, write]: Face,
) {
    let op = |op: u32| vk::StencilOp::from_raw(op as i32 - 1);
    // SAFETY: The caller's.
    unsafe {
        device.cmd_set_stencil_op(
            commands,
            face,
            op(fail),
            op(pass),
            op(depth_fail),
            compare(function),
        );
        device.cmd_set_stencil_compare_mask(commands, face, read);
        device.cmd_set_stencil_write_mask(commands, face, write);
        device.cmd_set_stencil_reference(commands, face, reference);
    }
}

/// One pass over a run.
pub struct Pass {
    /// The main pipeline, and the uncolored pass's if the draw splits.
    pub pipelines: (vk::Pipeline, Option<vk::Pipeline>),
    pub cull: vk::CullModeFlags,
    /// Triangles keep the draw's winding, depth bias and back stencil.
    pub triangles: bool,
    pub push: [u32; 2],
    pub first: u32,
    pub count: u32,
    /// The vertices of each primitive a split draw passes over twice.
    pub step: u32,
}

/// A legacy draw's prepared pieces, ready to record.
pub struct Recording<'a> {
    pub d: &'a ThufurDraw,
    pub plan: &'a draw::Plan,
    /// The vertices, the default input, the vertex block, then the pixel
    /// blocks of the colored and the uncolored pass.
    pub pieces: [&'a [u8]; 5],
    pub bindings: &'a [(u32, vk::DescriptorImageInfo)],
    pub passes: &'a [Pass],
    pub split: bool,
    pub colors: Vec<Option<vk::ImageView>>,
    /// The view, whether the stencil test runs, and whether it has stencil.
    pub depth: Option<(vk::ImageView, bool, bool)>,
    pub depth_test: bool,
    pub area: vk::Extent2D,
    pub scissor: vk::Rect2D,
    pub counted: Counted,
    /// The rendering the draw may share.
    pub shared: Option<Shared>,
}

impl Vulkan {
    pub(super) fn record_legacy(&self, g: Recording) -> Result<(), i32> {
        let device = self.device();
        let align = (self.context.limits.min_uniform_buffer_offset_alignment as usize).max(16);
        let pieces = if g.split {
            &g.pieces[..]
        } else {
            &g.pieces[..4]
        };
        let (buffer, offsets) = self
            .commands
            .borrow_mut()
            .upload(&self.context, pieces, align)
            .map_err(error)?;
        let layout = self.pipelines.borrow().set_layout;
        let mut sets = Vec::new();
        for &ps_block in &[3, 4][..pieces.len() - 3] {
            let set = self
                .commands
                .borrow_mut()
                .descriptors(device, layout)
                .map_err(error)?;
            let blocks = [2, ps_block].map(|piece| vk::DescriptorBufferInfo {
                buffer,
                offset: offsets[piece],
                range: g.pieces[piece].len() as u64,
            });
            let mut writes: Vec<_> = [spirv::VERTEX_BLOCK, spirv::PIXEL_BLOCK]
                .iter()
                .zip(&blocks)
                .map(|(&binding, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(binding)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(slice::from_ref(info))
                })
                .collect();
            writes.extend(g.bindings.iter().map(|(binding, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(*binding)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(slice::from_ref(info))
            }));
            // SAFETY: The set is unused and every write's infos are live.
            unsafe { device.update_descriptor_sets(&writes, &[]) };
            sets.push(set);
        }
        let pipeline_layout = self.pipelines.borrow().layout;
        let r = &g.d.raster;
        let ds = &g.d.depth_stencil;
        let colors: Vec<_> = g
            .colors
            .iter()
            .map(|view| view.map_or_else(vk::RenderingAttachmentInfo::default, attachment))
            .collect();
        let depth = g.depth.map(|(view, ..)| attachment(view));
        let mut rendering = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: g.area,
            })
            .layer_count(1)
            .color_attachments(&colors);
        if let Some(depth) = &depth {
            rendering = rendering.depth_attachment(depth);
            if g.depth.is_some_and(|(_, _, stenciled)| stenciled) {
                rendering = rendering.stencil_attachment(depth);
            }
        }
        let viewport = vk::Viewport {
            x: r.x as f32,
            y: (r.y + r.height) as f32,
            width: r.width as f32,
            height: -(r.height as f32),
            min_depth: g.plan.near as f32,
            max_depth: g.plan.far as f32,
        };
        let stencil_test = g.depth.is_some_and(|(_, test, _)| test);
        let (front, back) = faces(ds);
        let argb = g.d.blend[super::draws::BLEND_COLOR];
        let constants = [16, 8, 0, 24].map(|shift| (argb >> shift & 0xff) as f32 / 255.);
        let slope = f32::from_bits(ds.depth_bias[0]);
        let winding = if r.front_winding == 2 {
            vk::FrontFace::COUNTER_CLOCKWISE
        } else {
            vk::FrontFace::CLOCKWISE
        };
        let draw = |device: &ash::Device, commands| {
            // SAFETY: The buffer is inside the rendering; the pipelines, sets
            // and stream memory it uses live until it ran.
            unsafe {
                device.cmd_bind_vertex_buffers(commands, 0, &[buffer, buffer], &offsets[..2]);
                device.cmd_set_viewport_with_count(commands, &[viewport]);
                device.cmd_set_scissor_with_count(commands, &[g.scissor]);
                device.cmd_set_depth_test_enable(commands, g.depth_test);
                device.cmd_set_depth_write_enable(commands, g.depth_test && ds.depth_write != 0);
                device.cmd_set_depth_compare_op(commands, compare(ds.depth_func));
                device.cmd_set_stencil_test_enable(commands, stencil_test);
                device.cmd_set_depth_bias(commands, 0., 0., slope);
                device.cmd_set_blend_constants(commands, &constants);
                device.cmd_set_primitive_restart_enable(commands, false);
                g.counted.begin(device, commands);
                let pass_faces = |pass: &Pass| {
                    [
                        (vk::StencilFaceFlags::FRONT, front),
                        (
                            vk::StencilFaceFlags::BACK,
                            if pass.triangles { back } else { front },
                        ),
                    ]
                };
                let bind = |pipeline, set| {
                    device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline_layout,
                        0,
                        &[set],
                        &[],
                    );
                };
                for pass in g.passes {
                    device.cmd_set_cull_mode(commands, pass.cull);
                    device.cmd_set_front_face(
                        commands,
                        if pass.triangles {
                            winding
                        } else {
                            vk::FrontFace::CLOCKWISE
                        },
                    );
                    device.cmd_set_depth_bias_enable(commands, pass.triangles && slope != 0.);
                    device.cmd_set_rasterizer_discard_enable(commands, false);
                    for (face, values) in pass_faces(pass) {
                        stencil(device, commands, face, values);
                    }
                    device.cmd_push_constants(
                        commands,
                        pipeline_layout,
                        vk::ShaderStageFlags::VERTEX,
                        0,
                        &pass.push.map(u32::to_ne_bytes).concat(),
                    );
                    match pass.pipelines {
                        (main, None) => {
                            bind(main, sets[0]);
                            device.cmd_draw(commands, pass.count, 1, pass.first, 0);
                        }
                        (main, Some(uncolored)) => {
                            let end = pass.first + pass.count;
                            for first in (pass.first..end).step_by(pass.step as usize) {
                                bind(main, sets[0]);
                                device.cmd_draw(commands, pass.step, 1, first, 0);
                                bind(uncolored, sets[1]);
                                device.cmd_draw(commands, pass.step, 1, first, 0);
                            }
                        }
                    }
                }
                g.counted.end(device, commands);
            }
        };
        match g.shared {
            Some(shared) => self.render(shared, &rendering, draw),
            None => self.record(|device, commands| {
                // SAFETY: The buffer is recording outside a rendering, and
                // the views live until it ran.
                unsafe {
                    device.cmd_begin_rendering(commands, &rendering);
                    draw(device, commands);
                    device.cmd_end_rendering(commands);
                }
            }),
        }
        Ok(())
    }
}
