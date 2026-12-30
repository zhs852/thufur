use crate::{
    backend::{Backend, Handle, Owned, ShaderModel5, Wake},
    base::*,
    guest::wire::{DxSampler, DxShaderEntry, Wire},
};
use std::{collections::BTreeMap, ffi::c_void, rc::Rc};
use thufur_shader::bindings;
use thufur_shader::dx;
use thufur_shader::reflection::storage_bindings;

mod counters;
mod linkage;
mod state;
mod stream;
pub use linkage::{Interfaces, MOB_BYTES as INTERFACE_BYTES};
pub use stream::binding as stream_binding;

const SHADERS: usize = 20000;
const UAV_TABLE_BYTES: usize = 64 * 1024 * 1024;
const UAV_ENTRY: usize = 64;
const STAGES: u32 = 3;

struct Shader {
    stage: u32,
    tokens: Vec<u8>,
    bindings: dx::Bindings,
    compiled: Owned,
}

#[derive(Default)]
struct Context {
    shaders: BTreeMap<u32, Shader>,
    uavs: Vec<u8>,
    counters: BTreeMap<u32, Owned>,
    graphics: [Option<Owned>; STAGES as usize],
    images: [Option<Owned>; STAGES as usize],
    tessellation: [Option<Owned>; 2],
    classes: linkage::Classes,
    streams: BTreeMap<u32, stream::Object>,
    indirect: Option<Owned>,
}

pub struct ShaderPlan {
    pub handle: Handle,
    pub stage: u32,
    pub constant_count: u32,
    pub constants: [[u32; 2]; 256],
    pub storage_count: u32,
    pub storage: [ThufurStorageBinding; THUFUR_STORAGE_BINDINGS as usize],
    pub resource_count: u32,
    pub resources: [bindings::ResourceBinding; THUFUR_DX_RESOURCE_BINDINGS as usize],
    pub comparisons: u32,
    pub indexed_shapes: u32,
}

pub struct Sm5 {
    backend: Rc<dyn Backend>,
    contexts: BTreeMap<u32, Context>,
    shader_count: usize,
    pending: bool,
}

fn native_stage(tokens: &[u8]) -> Option<u32> {
    let stage = u32::from_le_bytes(tokens.get(..4)?.try_into().ok()?) >> 16;
    (3..=5).contains(&stage).then_some(stage)
}

impl Shader {
    fn new(stage: u32, tokens: &[u8], compiled: Owned) -> Io<Self> {
        let program = dx::parse(tokens, stage).map_err(|_| -libc::EINVAL)?;
        Ok(Self {
            stage,
            tokens: tokens.to_vec(),
            bindings: program.dx.ok_or(-libc::EINVAL)?,
            compiled,
        })
    }
}

impl Sm5 {
    pub fn new(backend: Rc<dyn Backend>) -> Self {
        Self {
            backend,
            contexts: BTreeMap::new(),
            shader_count: 0,
            pending: false,
        }
    }

    fn api(&self) -> &dyn ShaderModel5 {
        &*self.backend
    }

    fn context_mut(&mut self, cid: u32) -> &mut Context {
        self.contexts.entry(cid).or_default()
    }

    pub fn clear_context(&mut self, cid: u32) {
        if let Some(context) = self.contexts.remove(&cid) {
            self.shader_count -= context.shaders.len();
        }
    }

    /// A positive error means the compiler is busy and calls `wake` with `data` once it can take the shader.
    pub fn define(
        &mut self,
        cid: u32,
        id: u32,
        tokens: &[u8],
        wake: Option<Wake>,
        data: *mut c_void,
    ) -> Io {
        if cid == u32::MAX || id == u32::MAX {
            return Err(-libc::EINVAL);
        }
        match self.contexts.get(&cid).and_then(|c| c.shaders.get(&id)) {
            Some(old) if old.tokens == tokens && !self.pending => return Ok(()),
            None if self.shader_count == SHADERS => return Err(-libc::ENOSPC),
            _ => {}
        }
        let stage = native_stage(tokens).ok_or(-libc::EINVAL)?;
        let compiled = self.api().shader(stage, tokens, wake, data);
        self.pending = matches!(compiled, Err(error) if error > 0);
        let shader = Shader::new(stage, tokens, compiled?)?;
        let replaced = self.context_mut(cid).shaders.insert(id, shader);
        self.shader_count += usize::from(replaced.is_none());
        Ok(())
    }

    pub fn remove(&mut self, cid: u32, id: u32) {
        let context = self.contexts.get_mut(&cid);
        if context.and_then(|c| c.shaders.remove(&id)).is_some() {
            self.shader_count -= 1;
        }
    }

    pub fn clear_shaders(&mut self, cid: u32) {
        if let Some(context) = self.contexts.get_mut(&cid) {
            self.shader_count -= context.shaders.len();
            context.shaders.clear();
        }
    }

    fn shader(&self, cid: u32, id: u32) -> Option<&Shader> {
        self.contexts.get(&cid)?.shaders.get(&id)
    }

    pub fn resident(&self, cid: u32, id: u32) -> bool {
        self.shader(cid, id).is_some()
    }

    /// Returns zeros for shaders that resolve bindings through a root block.
    fn counts(b: &dx::Bindings) -> [u32; 3] {
        let direct = u32::from(b.root.is_none());
        [b.constants.len(), b.buffers.len(), b.resources.len()].map(|n| n as u32 * direct)
    }

    pub fn shader_plan(&self, cid: u32, id: u32) -> Option<Box<ShaderPlan>> {
        let shader = self.shader(cid, id)?;
        let b = &shader.bindings;
        let [constant_count, storage_count, resource_count] = Self::counts(b);
        let mut plan = Box::new(ShaderPlan {
            handle: shader.compiled.handle(),
            stage: shader.stage,
            constant_count,
            constants: std::array::from_fn(|n| {
                b.constants
                    .get(n)
                    .copied()
                    .flatten()
                    .unwrap_or([u32::MAX; 2])
            }),
            storage_count,
            storage: [ThufurStorageBinding::zeroed(); THUFUR_STORAGE_BINDINGS as usize],
            resource_count,
            resources: [bindings::ResourceBinding {
                index: u32::MAX,
                samplers: 0,
                one_dimensional: 0,
                access: 0,
            }; THUFUR_DX_RESOURCE_BINDINGS as usize],
            comparisons: b.comparisons.into(),
            indexed_shapes: b.indexed_shapes * u32::from(b.root.is_none()),
        });
        for (out, binding) in plan.storage.iter_mut().zip(storage_bindings(b)) {
            *out = binding;
        }
        for (out, resource) in plan.resources.iter_mut().zip(&b.resources) {
            *out = bindings::ResourceBinding {
                index: resource.index.into(),
                samplers: resource.samplers.into(),
                one_dimensional: resource.one_dimensional.into(),
                access: resource.access,
            };
        }
        Some(plan)
    }

    pub fn shader_table_valid(&self, cid: u32, table: &[u8]) -> bool {
        let Some(context) = self.contexts.get(&cid) else {
            return true;
        };
        let size = size_of::<DxShaderEntry>();
        context.shaders.iter().all(|(&id, shader)| {
            let entry = table.get(id as usize * size..).filter(|t| t.len() >= size);
            entry.map(DxShaderEntry::read).is_some_and(|entry| {
                entry.stage == shader.stage + 1 && entry.bytes as usize == shader.tokens.len()
            })
        })
    }

    pub fn uav_table(&self, cid: u32) -> &[u8] {
        self.contexts.get(&cid).map_or(&[], |c| &c.uavs)
    }

    pub fn uav_table_mut(&mut self, cid: u32) -> &mut [u8] {
        self.contexts.get_mut(&cid).map_or(&mut [], |c| &mut c.uavs)
    }

    pub fn replace_uav_table(&mut self, cid: u32, table: Vec<u8>) -> Io {
        if cid == u32::MAX
            || table.len() > UAV_TABLE_BYTES
            || !table.len().is_multiple_of(UAV_ENTRY)
        {
            return Err(-libc::EINVAL);
        }
        let context = self.context_mut(cid);
        context.counters.clear();
        context.uavs = table;
        Ok(())
    }

    pub fn dispatch(&self, dispatch: &ThufurSM5Dispatch) -> Io {
        if dispatch.memory_count > THUFUR_STORAGE_BINDINGS
            || dispatch.constant_count > 256
            || dispatch.resource_count > THUFUR_DX_RESOURCE_BINDINGS
        {
            return Err(-libc::EINVAL);
        }
        self.api().dispatch(dispatch)
    }

    pub fn graphics_plan(&self, stage: u32, shader: u32) -> Option<Box<ThufurSM5GraphicsPlan>> {
        let mut plan = Box::new(ThufurSM5GraphicsPlan::zeroed());
        let planned = stage < STAGES && self.api().graphics_plan(stage, shader, &mut plan).is_ok();
        planned.then_some(plan)
    }

    pub fn graphics_bindings(
        &mut self,
        cid: u32,
        stage: u32,
        shader: u32,
        memory: &[ThufurSM5Memory],
    ) -> Io<Handle> {
        if cid == u32::MAX || stage >= STAGES || memory.len() > THUFUR_STORAGE_BINDINGS as usize {
            return Err(-libc::EINVAL);
        }
        let bindings = if memory.is_empty() {
            None
        } else {
            Some(self.api().graphics_bindings(stage, shader, memory)?)
        };
        let handle = bindings
            .as_ref()
            .map_or(std::ptr::null_mut(), Owned::handle);
        if bindings.is_some() || self.contexts.contains_key(&cid) {
            self.context_mut(cid).graphics[stage as usize] = bindings;
        }
        Ok(handle)
    }

    pub fn clear_graphics(&mut self, cid: u32, kept: u32) {
        if let Some(context) = self.contexts.get_mut(&cid) {
            context.graphics = Default::default();
            for (stage, images) in context.images.iter_mut().enumerate() {
                if kept & 1 << stage == 0 {
                    *images = None;
                }
            }
            context.tessellation = Default::default();
        }
    }

    pub fn image_bindings(
        &mut self,
        cid: u32,
        stage: u32,
        shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Io {
        if cid == u32::MAX
            || stage >= STAGES
            || resources.len() > THUFUR_DX_RESOURCE_BINDINGS as usize
        {
            return Err(-libc::EINVAL);
        }
        let bindings = if resources.is_empty() {
            None
        } else {
            Some(
                self.api()
                    .image_bindings(stage, shader, resources, samplers)?,
            )
        };
        if bindings.is_some() || self.contexts.contains_key(&cid) {
            self.context_mut(cid).images[stage as usize] = bindings;
        }
        Ok(())
    }

    pub fn image_handle(&self, cid: u32, stage: u32) -> Handle {
        self.contexts
            .get(&cid)
            .and_then(|c| c.images.get(stage as usize)?.as_ref())
            .map_or(std::ptr::null_mut(), Owned::handle)
    }

    pub fn tessellation_bindings(
        &mut self,
        cid: u32,
        stage: u32,
        id: u32,
        data: &ThufurTessellationBindings,
    ) -> Io<Handle> {
        let shader = self.shader(cid, id).ok_or(-libc::EINVAL)?;
        let b = &shader.bindings;
        if !(3..=4).contains(&stage)
            || shader.stage != stage
            || data.shader != shader.compiled.handle()
            || [data.constant_count, data.memory_count, data.resource_count] != Self::counts(b)
        {
            return Err(-libc::EINVAL);
        }
        let bindings = self.api().tessellation_bindings(data)?;
        let handle = bindings.handle();
        self.context_mut(cid).tessellation[(stage - 3) as usize] = Some(bindings);
        Ok(handle)
    }

    pub fn indirect_draw(
        &mut self,
        cid: u32,
        input: &ThufurIndirectDrawInput,
    ) -> Io<ThufurIndirectDrawPlan> {
        if cid == u32::MAX
            || input.arguments.is_null()
            || input.indexed > 1
            || input.indexed != 0 && !matches!(input.index_width, 2 | 4)
            || !matches!(input.topology, 1..=5 | 7..=42)
        {
            return Err(-libc::EINVAL);
        }
        let (plan, owned) = self.api().indirect_draw(input)?;
        self.context_mut(cid).indirect = owned;
        Ok(plan)
    }
}

/// Uses D3D11's default for an unbound sampler; indexed shaders take comparison
/// from the state.
pub fn sampler(state: Option<&DxSampler>, comparison: bool, indexed: bool) -> R<ThufurSM5Sampler> {
    let Some(state) = state else {
        return Ok(ThufurSM5Sampler {
            u: 3,
            v: 3,
            w: 3,
            mip: 2,
            min: 2,
            mag: 2,
            lod_bias: 0.,
            min_lod: -f32::MAX,
            max_lod: f32::MAX,
            anisotropy: 1,
            compare: comparison.into(),
            border: [1.; 4],
            reduction: 0,
            flags: 0,
        });
    };
    let filter = state.filter;
    // Bits 7 and 8: standard, comparison, minimum or maximum.
    let reduction = filter >> 7;
    let comparison = if indexed { reduction == 1 } else { comparison };
    let anisotropic = filter & 64 != 0;
    let [lod_bias, min_lod, max_lod] =
        [state.lod_bias, state.min_lod, state.max_lod].map(f32::from_bits);
    if filter & !0x1d5 != 0
        || (reduction == 1) != comparison
        || state.address.iter().any(|mode| !(1..=5).contains(mode))
        || anisotropic && (!(1..=16).contains(&state.anisotropy) || filter & 0x14 != 0x14)
        || comparison && !(1..=8).contains(&state.comparison)
        || [lod_bias, min_lod, max_lod].iter().any(|v| !v.is_finite())
        || min_lod > max_lod
    {
        return Err(c"invalid DX sampler state");
    }
    let linear = |bit: u32| if filter & bit != 0 { 2 } else { 1 };
    let [u, v, w] = state.address.map(u32::from);
    Ok(ThufurSM5Sampler {
        u,
        v,
        w,
        mip: linear(1),
        mag: linear(4),
        min: if anisotropic { 3 } else { linear(16) },
        lod_bias,
        min_lod,
        max_lod,
        anisotropy: if anisotropic {
            state.anisotropy.into()
        } else {
            1
        },
        compare: if comparison {
            state.comparison.into()
        } else {
            0
        },
        border: state.border.map(f32::from_bits),
        reduction: reduction.saturating_sub(1),
        flags: 0,
    })
}
