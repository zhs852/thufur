mod caps;
mod clear;
mod context;
mod draw;
mod objects;
mod pipelines;
mod queries;
mod render;
mod sampling;
mod shaders;
mod sm5;
mod state;
mod stream;
mod transfers;
mod views;

use super::wire::*;
use crate::{backend::Handle, base::*};
pub use pipelines::Ahead;
use queries::Query;
use std::{cell::RefCell, ptr, rc::Rc};
use thufur_shader::bindings;
use thufur_svga::queries::Counters;
use views::SampleView;

const COTABLES: usize = VMSVGA_DX_COTABLES as usize;
const SAMPLED_STAGES: usize = 3;
const RESOURCE_BINDINGS: usize = THUFUR_DX_RESOURCE_BINDINGS as usize;
/// Color view formats that read a depth surface: (view, surface).
const DEPTH_AS_COLOR: [(u32, u32); 2] = [(88, 8), (131, 76)];
const UNNORMALIZED_FORMATS: [u32; 14] = [24, 25, 33, 34, 35, 36, 50, 62, 63, 66, 82, 76, 147, 148];

pub struct DxShader {
    pub stage: u32,
    pub slot: u32,
    pub bindings: bindings::ShaderBindings,
}

struct Sampling {
    /// The legacy stages' binding record; SM5 stages keep theirs by context.
    bindings: Handle,
    bound: bool,
    shader: u32,
    process: u32,
    slots: [u32; RESOURCE_BINDINGS],
    textures: [u32; RESOURCE_BINDINGS],
    dirty: bool,
    /// Constant buffers read through views, which their offsets invalidate.
    constants: u16,
}

impl Default for Sampling {
    fn default() -> Self {
        Self {
            bindings: ptr::null_mut(),
            bound: false,
            shader: 0,
            process: 0,
            slots: [0; RESOURCE_BINDINGS],
            textures: [0; RESOURCE_BINDINGS],
            dirty: false,
            constants: 0,
        }
    }
}

pub struct DxContext {
    id: u32,
    pub(crate) state: DxState,
    tables: [Vec<u8>; COTABLES],
    sampling: [Sampling; SAMPLED_STAGES],
    sampling_sources: IdMap<u32>,
    stream: Handle,
    stream_targets: ThufurStreamTargets,
    query_counters: Option<Counters>,
    shaders: IdMap<Rc<DxShader>>,
    /// Authoritative counts, independent of result memory objects.
    queries: IdMap<Rc<RefCell<Query>>>,
    /// Derived storage; canonical descriptors stay in table 2.
    sample_views: IdMap<SampleView>,
    pipeline_slot: u32,
    pub(crate) render: Option<Box<render::RenderKey>>,
}

impl DxContext {
    fn new(id: u32, state: DxState) -> Box<Self> {
        Box::new(Self {
            id,
            state,
            tables: Default::default(),
            sampling: Default::default(),
            sampling_sources: IdMap::default(),
            stream: ptr::null_mut(),
            stream_targets: ThufurStreamTargets::zeroed(),
            query_counters: None,
            shaders: IdMap::default(),
            queries: IdMap::default(),
            sample_views: IdMap::default(),
            pipeline_slot: u32::MAX,
            render: None,
        })
    }

    pub fn invalidate_sampling(&mut self) {
        self.sampling
            .iter_mut()
            .for_each(|stage| stage.dirty = true);
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxDrawState {
    pub geometry_shader: u32,
    pub stream_output: u32,
    /// Its vertex shader writes UAVs, which only a compute pipeline can.
    pub vertex_writes: bool,
    pub topology: u32,
    pub pipeline_slot: u32,
    pub auto_buffer: VertexBuffer,
    pub stream_targets: [u32; 4],
}

impl State {
    pub fn dx_draw_state(&mut self, cid: u32) -> Option<DxDrawState> {
        if !self.dx_exists(cid) {
            return None;
        }
        let c = self.dx(cid);
        Some(DxDrawState {
            geometry_shader: c.state.stages[2].shader,
            vertex_writes: self.dx_stage_writes(cid, 0),
            stream_output: c.state.stream_output,
            topology: c.state.topology,
            pipeline_slot: c.pipeline_slot,
            auto_buffer: c.state.vertex_buffers[0],
            stream_targets: c.state.stream_targets,
        })
    }

    pub fn selected_dx(&self) -> u32 {
        if self.command_active {
            self.command_dx_context
        } else {
            u32::MAX
        }
    }

    pub fn dx_exists(&mut self, cid: u32) -> bool {
        self.gb()
            .is_some_and(|gb| gb.dx_contexts.contains_key(&cid))
            && self.extension_context_access(cid)
    }

    pub fn dx(&self, cid: u32) -> &DxContext {
        &self
            .gb()
            .expect("contexts live in guest-backed state")
            .dx_contexts[&cid]
    }

    pub fn dx_mut(&mut self, cid: u32) -> &mut DxContext {
        self.objects()
            .dx_contexts
            .get_mut(&cid)
            .expect("callers checked the context")
    }

    pub fn dx_ids(&self) -> Vec<u32> {
        self.gb()
            .map_or_else(Vec::new, |gb| gb.dx_contexts.keys().copied().collect())
    }

    pub fn dx_slot(&mut self, cid: u32) -> Option<u32> {
        self.context_slot(cid, ContextKind::Dx, false)
    }

    pub fn shader_of(&self, cid: u32, id: u32) -> Option<Rc<DxShader>> {
        self.dx(cid).shaders.get(&id).cloned()
    }

    pub fn slot_of(&mut self, sid: u32) -> Option<u32> {
        self.surface_slot(sid)
    }

    pub fn stream_ready(&mut self, slot: u32) -> R {
        self.stream_buffer(slot)
    }

    pub fn writable_surface(&mut self, sid: u32) -> bool {
        self.extension_write_access(THUFUR_EXT_OBJECT_SURFACE, sid)
    }

    pub fn writable_mob(&mut self, id: u32) -> bool {
        self.extension_write_access(THUFUR_EXT_OBJECT_MOB, id)
    }

    pub fn native(&mut self) -> bool {
        self.extension_enabled()
    }

    pub fn surface_changed(&mut self, slot: u32) {
        self.content_generation += 1;
        self.surface_mut(slot).content_generation = self.content_generation;
    }

    pub fn autogen_stale(&mut self, slot: u32, level: u32) {
        let surface = self.surface_mut(slot);
        if level == 0 && surface.autogen_filter != 0 {
            surface.autogen_dirty = true;
        }
    }

    pub fn dx_command(&mut self, cmd: u32, w: &[u32]) -> R {
        match cmd {
            SVGA_3D_CMD_DX_SET_SHADER_IFACE | SVGA_3D_CMD_DX_BIND_SHADER_IFACE => {
                self.dx_linkage_command(cmd, w)
            }
            SVGA_3D_CMD_DX_BIND_STREAMOUTPUT => self.dx_stream_command(w),
            SVGA_3D_CMD_DX_DISPATCH | SVGA_3D_CMD_DX_DISPATCH_INDIRECT => self.dx_dispatch(cmd, w),
            SVGA_3D_CMD_DX_CLEAR_UA_VIEW_UINT | SVGA_3D_CMD_DX_CLEAR_UA_VIEW_FLOAT => {
                self.dx_uav_clear(cmd, w)
            }
            SVGA_3D_CMD_DX_COPY_STRUCTURE_COUNT | SVGA_3D_CMD_DX_SET_STRUCTURE_COUNT => {
                self.dx_counter_command(cmd, w)
            }
            SVGA_3D_CMD_DX_DEFINE_QUERY..=SVGA_3D_CMD_DX_READBACK_QUERY
            | SVGA_3D_CMD_DX_MOVE_QUERY
            | SVGA_3D_CMD_DX_BIND_ALL_QUERY
            | SVGA_3D_CMD_DX_READBACK_ALL_QUERY => self.dx_query_command(cmd, w),
            SVGA_3D_CMD_DX_DEFINE_CONTEXT..=SVGA_3D_CMD_DX_INVALIDATE_CONTEXT => {
                self.dx_context_command(cmd, w)
            }
            SVGA_3D_CMD_DX_SET_COTABLE
            | SVGA_3D_CMD_DX_GROW_COTABLE
            | SVGA_3D_CMD_DX_READBACK_COTABLE
            | SVGA_3D_CMD_DX_COPY_COTABLE_INTO_MOB => self.dx_table_command(cmd, w),
            SVGA_3D_CMD_DX_DEFINE_SHADER
            | SVGA_3D_CMD_DX_DESTROY_SHADER
            | SVGA_3D_CMD_DX_BIND_SHADER
            | SVGA_3D_CMD_DX_BIND_ALL_SHADER
            | SVGA_3D_CMD_DX_COND_BIND_ALL_SHADER => self.dx_shader_command(cmd, w),
            SVGA_3D_CMD_DX_DEFINE_SHADERRESOURCE_VIEW..=SVGA_3D_CMD_DX_DESTROY_SAMPLER_STATE
            | SVGA_3D_CMD_DX_DEFINE_DEPTHSTENCIL_VIEW_V2
            | SVGA_3D_CMD_DX_DEFINE_RASTERIZER_STATE_V2
            | SVGA_3D_CMD_DX_DEFINE_STREAMOUTPUT
            | SVGA_3D_CMD_DX_DEFINE_STREAMOUTPUT_WITH_MOB
            | SVGA_3D_CMD_DX_DESTROY_STREAMOUTPUT
            | SVGA_3D_CMD_DX_DEFINE_UA_VIEW
            | SVGA_3D_CMD_DX_DESTROY_UA_VIEW => self.dx_object_command(cmd, w),
            SVGA_3D_CMD_DX_DRAW..=SVGA_3D_CMD_DX_DRAW_AUTO
            | SVGA_3D_CMD_DX_DRAW_INSTANCED_INDIRECT
            | SVGA_3D_CMD_DX_DRAW_INDEXED_INSTANCED_INDIRECT => self.dx_draw_command(cmd, w),
            SVGA_3D_CMD_DX_CLEAR_RENDERTARGET_VIEW | SVGA_3D_CMD_DX_CLEAR_DEPTHSTENCIL_VIEW => {
                self.dx_clear_command(cmd, w)
            }
            SVGA_3D_CMD_DX_PRED_COPY
            | SVGA_3D_CMD_DX_PRED_COPY_REGION
            | SVGA_3D_CMD_DX_PRED_CONVERT
            | SVGA_3D_CMD_DX_PRED_CONVERT_REGION
            | SVGA_3D_CMD_DX_RESOLVE_COPY
            | SVGA_3D_CMD_DX_PRED_RESOLVE_COPY
            | SVGA_3D_CMD_DX_PRED_TRANSFER_FROM_BUFFER
            | SVGA_3D_CMD_DX_PRESENTBLT
            | SVGA_3D_CMD_DX_GENMIPS
            | SVGA_3D_CMD_DX_PRED_STAGING_COPY
            | SVGA_3D_CMD_DX_STAGING_COPY
            | SVGA_3D_CMD_DX_PRED_STAGING_COPY_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT_REGION
            | SVGA_3D_CMD_DX_PRED_STAGING_CONVERT => self.dx_transfer_command(cmd, w),
            _ => self.dx_state_command(cmd, w),
        }
    }
}
