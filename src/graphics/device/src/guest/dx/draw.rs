use crate::base::*;
use crate::guest::wire::*;
use thufur_svga::{geometry::tessellation, pixels};

const VERTEX: u32 = 0;
const INDEX_32: u32 = 77;
const INDEX_16: u32 = 89;
const PER_INSTANCE: u32 = 0x8000_0001;
const PER_VERTEX: u32 = 0x4000_0001;
/// The usage of declarations that read shared TEXCOORD registers, and of the
/// generated vertex and instance IDs.
const TEXCOORD_USAGE: u32 = 5;
const GENERATED_USAGE: u32 = 14;
const DECLARATION_WORDS: usize = 9;
const DRAW_WORDS: usize = (3 + THUFUR_ATTRIBUTES * 10 + 7 * VMSVGA3D_DRAW_RANGES) as usize;

pub fn vertex_type(format: u32) -> u32 {
    if pixels::texel_type(format) != 0 {
        return THUFUR_VERTEX_TYPED | format;
    }
    match format {
        131 => 0,                        // R32_FLOAT
        125 => 1,                        // R32G32_FLOAT
        50 => 2,                         // R32G32B32_FLOAT
        122 => 3,                        // R32G32B32A32_FLOAT
        141 => 4,                        // B8G8R8A8_UNORM
        142 => THUFUR_VERTEX_TYPED | 1,  // B8G8R8X8_UNORM
        68 => 8,                         // R8G8B8A8_UNORM
        130 => 9,                        // R16G16_SNORM
        55 => 10,                        // R16G16B16A16_SNORM
        129 => 11,                       // R16G16_UNORM
        124 => 12,                       // R16G16B16A16_UNORM
        128 => 15,                       // R16G16_FLOAT
        123 => 16,                       // R16G16B16A16_FLOAT
        133 => THUFUR_VERTEX_TYPED | 33, // R16_FLOAT
        // R11G11B10_FLOAT, R8G8_UNORM, R16_UNORM, R16_SNORM, R8_UNORM,
        // R8_SNORM, R10G10B10A2_UNORM, R8G8B8A8_SNORM and R8G8_SNORM.
        66 | SVGA3D_R8G8_UNORM | 88 | 90 | SVGA3D_R8_UNORM | 95 | 126 | 127 | 132 => {
            THUFUR_VERTEX_TYPED | format
        }
        _ => u32::MAX,
    }
}

fn primitive_count(topology: u32, vertices: u32) -> Option<u32> {
    Some(match topology {
        1 => vertices / 3,
        2 => vertices,
        3 => vertices / 2,
        4 => vertices.saturating_sub(1),
        // A fan, which VMware's device takes in a DX context too.
        5 | 6 => vertices.saturating_sub(2),
        7 => vertices / 4,
        8 => vertices.saturating_sub(3),
        9 => vertices / 6,
        10 if vertices >= 6 => (vertices - 4) / 2,
        10 => 0,
        _ => vertices / Some(tessellation::patch(topology).points).filter(|&p| p != 0)?,
    })
}

pub(super) fn primitive_vertices(topology: u32) -> u32 {
    match topology {
        11.. => topology - 10,
        2 => 1,
        3 | 4 => 2,
        7 | 8 => 4,
        9 | 10 => 6,
        _ => 3,
    }
}

/// Unbound index buffers read zeros as 32-bit indices.
fn index_width(buffer: u32, format: u32) -> u32 {
    match (buffer, format) {
        (INVALID, _) | (_, INDEX_32) => 4,
        (_, INDEX_16) => 2,
        _ => 0,
    }
}

fn holds_cut(indices: &[u8], width: u32) -> bool {
    indices
        .chunks_exact(width as usize)
        .any(|index| index.iter().all(|&byte| byte == 0xff))
}

struct Draw {
    vertices: u32,
    instances: u32,
    start: u32,
    base_vertex: u32,
    base_instance: u32,
    indexed: bool,
    instanced: bool,
}

impl State {
    fn auto_vertices(&mut self, cid: u32) -> R<u32> {
        let binding = self.dx(cid).state.vertex_buffers[0];
        let slot = self
            .slot_of(binding.buffer)
            .filter(|&slot| self.buffer(slot).handle().is_some());
        let Some(slot) = slot.filter(|_| binding.stride != 0) else {
            return Err(c"DX DRAW_AUTO requires a stream-output buffer in vertex slot zero");
        };
        let width = self.surface(slot).width;
        Ok((width - width.min(binding.offset)) / binding.stride)
    }

    fn draw_of(
        &mut self,
        cid: u32,
        cmd: u32,
        w: &[u32],
        indirect: &ThufurIndirectDrawPlan,
    ) -> R<Option<Draw>> {
        let automatic = cmd == SVGA_3D_CMD_DX_DRAW_AUTO;
        let indexed = matches!(
            cmd,
            SVGA_3D_CMD_DX_DRAW_INDEXED | SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED
        );
        let instanced = matches!(
            cmd,
            SVGA_3D_CMD_DX_DRAW_INSTANCED | SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED
        );
        let mut draw = Draw {
            vertices: 0,
            instances: 1,
            start: 0,
            base_vertex: 0,
            base_instance: 0,
            indexed,
            instanced,
        };
        if !indirect.handle.is_null() {
            draw.vertices = indirect.vertices;
            return Ok(Some(draw));
        }
        if automatic {
            draw.vertices = self.auto_vertices(cid)?;
            return Ok(Some(draw));
        }
        draw.vertices = w[0];
        match (indexed, instanced) {
            (true, true) => {
                (
                    draw.instances,
                    draw.start,
                    draw.base_vertex,
                    draw.base_instance,
                ) = (w[1], w[2], w[3], w[4]);
            }
            (true, false) => (draw.start, draw.base_vertex) = (w[1], w[2]),
            (false, true) => (draw.instances, draw.start, draw.base_instance) = (w[1], w[2], w[3]),
            (false, false) => draw.start = w[1],
        }
        Ok(Some(draw))
    }

    pub fn dx_draw_command(&mut self, cmd: u32, w: &[u32]) -> R {
        let mut indirect = ThufurIndirectDrawPlan::zeroed();
        let indirect_draw = matches!(
            cmd,
            SVGA_3D_CMD_DX_DRAW_INSTANCED_INDIRECT | SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED_INDIRECT
        );
        if indirect_draw {
            self.dx_indirect_draw_plan(cmd, w, &mut indirect)?;
            if indirect.vertices == 0 {
                return Ok(());
            }
        }
        let wanted = match cmd {
            _ if indirect_draw => w.len(),
            SVGA_3D_CMD_DX_DRAW_AUTO => 1,
            SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED => 5,
            SVGA_3D_CMD_DX_DRAW_INDEXED => 3,
            SVGA_3D_CMD_DX_DRAW_INSTANCED => 4,
            _ => 2,
        };
        if w.len() != wanted {
            return Err(c"invalid DX draw command length");
        }
        let cid = self.selected_dx();
        let Some(context) = self.dx_slot(cid).filter(|_| self.dx_exists(cid)) else {
            return Err(c"DX draw requires a selected DX context");
        };
        let Some(draw) = self.draw_of(cid, cmd, w, &indirect)? else {
            return Ok(());
        };
        if draw.vertices == 0 || draw.instances == 0 {
            return Ok(());
        }
        let vertex_shader = self.dx(cid).state.stages[VERTEX as usize].shader;
        self.dx_shader_set(cid, VERTEX, vertex_shader)?;
        if self.command_waiting {
            return Ok(());
        }
        let Some(shader) = self.shader_of(cid, vertex_shader) else {
            return Err(c"DX draw requires a resident vertex shader");
        };
        let state = &self.dx(cid).state;
        let (input_layout, topology, vertex_buffers) =
            (state.input_layout, state.topology, state.vertex_buffers);
        let (index_buffer, index_format, index_offset) =
            (state.index_buffer, state.index_format, state.index_offset);
        let layout = self.dx_entry::<DxInputLayout>(cid, input_layout);
        if layout.is_some_and(|layout| layout.count > 32) {
            return Err(c"DX input layout exceeds the element limit");
        }
        let elements = layout
            .as_ref()
            .map_or(&[][..], |layout| &layout.elements[..layout.count as usize]);
        let mut registers = 0u32;
        for element in elements {
            if element.register >= 32 || registers & 1 << element.register != 0 {
                return Err(c"DX vertex input registers must be unique and bounded");
            }
            registers |= 1 << element.register;
        }
        let bindings = &shader.bindings;
        let instance_id = bindings.instance_id != u32::MAX;
        // A vertex shader may read nothing at all; it still draws, fed a
        // vertex ID it ignores.
        let vertex_id = bindings.vertex_id != u32::MAX
            || registers & bindings.vertex_inputs == 0 && !instance_id;
        let generated = u32::from(vertex_id) + u32::from(instance_id);
        let declarations = (registers & bindings.vertex_inputs).count_ones() + generated;
        if declarations == 0 || declarations > THUFUR_ATTRIBUTES {
            return Err(c"DX draw requires a bounded input layout");
        }
        let topology = if indirect.handle.is_null() {
            topology
        } else {
            indirect.topology
        };
        let Some(primitives) = primitive_count(topology, draw.vertices) else {
            return Err(c"DX primitive topology is unavailable");
        };
        if primitives == 0 {
            return Ok(());
        }
        let mut words = [0; DRAW_WORDS];
        (words[0], words[1], words[2]) = (cid, declarations, 1);
        let range = 3 + declarations as usize * DECLARATION_WORDS;
        let mut fetch = ThufurVertexFetch::zeroed();
        fetch.count = draw.vertices;
        fetch.instances = draw.instances;
        fetch.indirect = indirect.handle;
        fetch.topology = indirect.topology;
        let mut selected = 0;
        for element in elements {
            let format = vertex_type(element.format);
            if element.stream >= 32 || format == u32::MAX || element.classification > 1 {
                return Err(c"DX vertex element format, register or instance rate is unsupported");
            }
            if bindings.vertex_inputs & 1 << element.register == 0 {
                continue;
            }
            let buffer = vertex_buffers[element.stream as usize];
            let per_instance = element.classification != 0;
            let mut address = buffer.offset.wrapping_add(element.offset);
            if per_instance && draw.instanced {
                address = address.wrapping_add(draw.base_instance.wrapping_mul(buffer.stride));
            }
            let declaration = &mut words[3 + selected * DECLARATION_WORDS..];
            declaration[0] = format;
            // Native register interfaces use the shared TEXCOORD slots.
            declaration[2] = TEXCOORD_USAGE;
            declaration[3] = element.register;
            declaration[4] = buffer.buffer;
            declaration[5] = address;
            let unbounded = !indirect.handle.is_null() && element.step == 0;
            declaration[6] = if per_instance && element.step == 0 && indirect.handle.is_null() {
                0
            } else {
                buffer.stride
            };
            fetch.offsets[selected] = buffer.offset;
            fetch.rates[selected] = match (per_instance, unbounded) {
                (false, _) => 0,
                (true, true) => u32::MAX,
                (true, false) => element.step.max(1),
            };
            words[range + 7 + selected] = if per_instance {
                PER_INSTANCE
            } else {
                PER_VERTEX
            };
            selected += 1;
        }
        for n in 0..generated as usize {
            let instance = n == usize::from(vertex_id);
            let at = selected + n;
            let declaration = &mut words[3 + at * DECLARATION_WORDS..];
            declaration[0] = THUFUR_VERTEX_ID;
            declaration[2] = GENERATED_USAGE;
            declaration[3] = instance.into();
            declaration[4] = u32::MAX;
            fetch.rates[at] = instance.into();
            words[range + 7 + at] = if instance { PER_INSTANCE } else { PER_VERTEX };
        }
        words[range] = topology;
        words[range + 1] = primitives.min(65535);
        words[range + 2] = u32::MAX;
        if draw.indexed {
            let (buffer, format) = (index_buffer, index_format);
            let width = index_width(buffer, format);
            if width == 0 {
                return Err(c"DX index buffer format or offset is unavailable");
            }
            let offset = if buffer == INVALID {
                0
            } else {
                draw.start.wrapping_mul(width).wrapping_add(index_offset)
            };
            words[range + 2..range + 7].copy_from_slice(&[
                buffer,
                offset,
                width,
                width,
                draw.base_vertex,
            ]);
        }
        self.dx_render_state(cid, context)?;
        if self.command_waiting || (self.pipeline_preparing.is_null() && self.dx_predicated(cid)) {
            return Ok(());
        }
        fetch.first = draw.start;
        fetch.index_offset = words[range + 3];
        fetch.index_base = if draw.indexed { index_offset } else { 0 };
        fetch.index_width = if draw.indexed { words[range + 5] } else { 0 };
        fetch.base_vertex = words[range + 6] as i32;
        fetch.base_instance = if draw.instanced {
            draw.base_instance
        } else {
            0
        };
        self.index_fetch(cid, topology, words[range + 2], &mut fetch)?;
        self.context_mut(context).primitive_period = primitives;
        let selected = self.dx_query_select(context, true);
        let drawn = selected.and_then(|()| {
            // SAFETY: Null or the lease of the preparation under way.
            let preparing = unsafe { self.pipeline_preparing.as_ref() };
            self.auto_draw = cmd == SVGA_3D_CMD_DX_DRAW_AUTO
                || preparing.is_some_and(|p| p.kind == THUFUR_EXT_PIPELINE_DRAW_AUTO);
            let count = range as u32 + 7 * words[2] + declarations;
            let target = self.context(context).target.wrapping_sub(1);
            let first = if draw.indexed { 0 } else { draw.start };
            let words = &mut words[..count as usize];
            let result = self.with_context(context, |s, c| {
                s.draw_execute(c, words, target, first, Some(&fetch))
            });
            self.auto_draw = false;
            result
        });
        let deselected = self.dx_query_select(context, false);
        drawn.and(deselected)
    }

    /// Disables native cut restart when a pixel shader reads primitive IDs that
    /// count discarded list primitives.
    fn index_fetch(
        &mut self,
        cid: u32,
        topology: u32,
        buffer: u32,
        fetch: &mut ThufurVertexFetch,
    ) -> R {
        let state = &self.dx(cid).state;
        let pixel = state.stages[1].shader;
        // D3D12 turns a strip's cut off, which only assembly honors.
        let [set, .., cut] = state.d12_dynamic;
        fetch.cut = set == 0 || cut != 0 || !matches!(topology, 4 | 5 | 6 | 8 | 10);
        let reads_ids = self
            .shader_of(cid, pixel)
            .is_some_and(|p| p.bindings.primitive_id != u32::MAX);
        let counted = reads_ids && self.renderer().cuts_count_primitives();
        fetch.native_restart = !counted && (fetch.cut || fetch.index_width == 0);
        if fetch.index_width == 0 || buffer == u32::MAX {
            return Ok(());
        }
        let Some(slot) = self.slot_of(buffer) else {
            return Err(c"DX index buffer layout or range invalid");
        };
        self.stream_ready(slot)?;
        fetch.index_buffer = self.buffer(slot).native();
        let bytes = u64::from(fetch.count) * u64::from(fetch.index_width);
        let end = u64::from(fetch.index_offset) + bytes;
        let range = fetch.index_offset as usize..end as usize;
        if !fetch.native_restart
            && !self.surface(slot).gpu_only
            && matches!(topology, 1 | 3)
            && !self.stream_written
            && let Some(indices) = self.buffer_bytes(slot).and_then(|data| data.get(range))
        {
            fetch.native_restart = !holds_cut(indices, fetch.index_width);
        }
        Ok(())
    }
}
