//! SM5 objects: the buffers a stage's shader declares, bound as storage
//! buffers in its set, and its images; compute shaders and their
//! dispatches; hull and domain shaders and what a patch draw binds for
//! them; and the hidden counters of append and consume buffers, a word
//! each the GPU counts in.
use super::{
    INVALID, Vulkan,
    bindings::Stage,
    builds::{BUILDING, Build, Layout, Source},
    commands::{Released, Retired, Staging},
    draws, error, formats,
    pipelines::{self, stage_bindings},
    reads::Wakeup,
    samplers::Comparison,
    shaders::Compiled,
    unsupported,
};
use crate::backend::*;
use ash::vk;
use std::{ffi::c_void, rc::Rc, slice, sync::Arc};
use thufur_shader::spirv::{
    self,
    dx::{self, Numeric},
};
use zerocopy::IntoBytes;

const FAILED: i32 = -1;

/// The buffers a traditional stage binds for a draw, one for each its
/// shader declares.
pub struct Memory(Vec<ThufurSM5Memory>);

/// A compute shader's pipeline and the layouts it binds through. Its
/// objects go to the backend's released list when the device drops it,
/// as the GPU may still run it; a part never made is null, which
/// destroys as nothing.
struct Compute {
    program: Compiled,
    /// The set of its uniform block, then of its resources.
    sets: [vk::DescriptorSetLayout; 2],
    /// The layout and the pipeline, none until made.
    pipeline: Option<(Arc<Layout>, Arc<Build>)>,
    released: Released,
}

impl Drop for Compute {
    fn drop(&mut self) {
        let mut released = self.released.borrow_mut();
        if let Some((layout, build)) = self.pipeline.take() {
            released.push(build.into());
            released.push(layout.into());
        }
        released.extend(self.sets.map(Retired::from));
    }
}

/// A hull or domain shader, whose pipelines go once the backend retires
/// what the device released after dropping it.
struct Patch {
    program: Rc<Compiled>,
    released: Released,
}

impl Drop for Patch {
    fn drop(&mut self) {
        let definition = Retired::Definition(self.program.id);
        self.released.borrow_mut().push(definition);
    }
}

/// What a hull or domain stage binds for a patch draw, copied from the
/// records the device lends only through the call.
pub struct Tessellation {
    pub program: Rc<Compiled>,
    pub constants: Vec<f32>,
    pub classes: Vec<[u32; 2]>,
    pub memory: Vec<ThufurSM5Memory>,
    pub bound: Stage,
}

/// A UAV counter's word.
struct Counter {
    word: Option<Staging>,
    released: Released,
}

impl Drop for Counter {
    fn drop(&mut self) {
        if let Some(word) = self.word.take() {
            self.released.borrow_mut().push(word.into());
        }
    }
}

impl Counter {
    fn word(&self) -> &Staging {
        self.word
            .as_ref()
            .expect("a counter keeps its word until dropped")
    }
}

extern "C" fn release<T>(handle: Handle) {
    // SAFETY: The handle is a box of `T` this backend made, which its
    // `Owned` releases once.
    drop(unsafe { Box::from_raw(handle.cast::<T>()) });
}

pub(super) fn owned<T>(object: T) -> Owned {
    Owned::new(Box::into_raw(Box::new(object)).cast(), release::<T>)
}

/// The buffers a traditional stage binds, none if its program declares
/// none or reads its memory through a D3D12 root block.
pub(super) fn graphics_memory<'a>(
    program: &Compiled,
    bound: Handle,
) -> Result<&'a [ThufurSM5Memory], i32> {
    if program.storage.is_empty() {
        return Ok(&[]);
    }
    // SAFETY: A storage handle is a `Memory` the device holds until it
    // releases it, past the draw.
    let memory = unsafe { bound.cast::<Memory>().as_ref() }.ok_or(INVALID)?;
    Ok(&memory.0)
}

/// What a stage's buffers bind: each one's range, a buffer of zeros for
/// one left unbound; each counter's word, by the buffer's place; and the
/// bits of the buffers bound.
pub(super) struct Storage {
    pub buffers: Vec<vk::DescriptorBufferInfo>,
    pub counters: Vec<(u32, vk::DescriptorBufferInfo)>,
    /// The texel views of the typed buffers the program only writes.
    pub texels: Vec<(u32, vk::BufferView)>,
    pub bound: [u32; dx::STORAGE_WORDS as usize],
}

/// A slice of `count` records, none at null.
///
/// # Safety
///
/// A non-null `records` points to `count` of them, live for `'a`.
unsafe fn records<'a, T>(records: *const T, count: usize) -> &'a [T] {
    if records.is_null() {
        &[]
    } else {
        // SAFETY: As the caller promises.
        unsafe { slice::from_raw_parts(records, count) }
    }
}

impl Compiled {
    pub(super) fn classes<'a>(
        &self,
        bound: &'a ThufurShaderClasses,
    ) -> Result<&'a [[u32; 2]], i32> {
        // SAFETY: The device lends the stage's class instances through the call.
        let instances = unsafe { records(bound.instances, bound.count as usize) };
        self.program
            .dx
            .as_ref()
            .and_then(|b| b.classes(instances))
            .ok_or(INVALID)
    }
}

impl Vulkan {
    /// What `memory` binds for the buffers `program` declares, in order.
    pub(super) fn storage(
        &self,
        program: &Compiled,
        memory: &[ThufurSM5Memory],
    ) -> Result<Storage, i32> {
        if memory.len() != program.storage.len() {
            return Err(INVALID);
        }
        let alignment = self.context.limits.min_storage_buffer_offset_alignment;
        let whole = |buffer| vk::DescriptorBufferInfo {
            buffer,
            offset: 0,
            range: vk::WHOLE_SIZE,
        };
        let mut storage = Storage {
            buffers: Vec::with_capacity(memory.len()),
            counters: Vec::new(),
            texels: Vec::new(),
            bound: [0; dx::STORAGE_WORDS as usize],
        };
        for (k, (m, binding)) in memory.iter().zip(&program.storage).enumerate() {
            if binding.counter != 0 {
                // SAFETY: A counter handle is a `Counter` the device holds
                // past the work that uses it.
                let counter = unsafe { m.counter.cast::<Counter>().as_ref() };
                let word = match counter {
                    Some(counter) => counter.word().buffer,
                    None => self.spare_counter()?,
                };
                storage.counters.push((k as u32, whole(word)));
            }
            let numeric = match binding.typed {
                3 => Numeric::Signed,
                4 => Numeric::Unsigned,
                _ => Numeric::Float,
            };
            if m.buffer.is_null() || m.bytes == 0 {
                storage.buffers.push(whole(self.zeros()?));
                if binding.written_typed() {
                    let empty = self.empty_texels(numeric, true)?;
                    storage.texels.push((k as u32, empty));
                }
                continue;
            }
            let (buffer, size) = self.native_buffer(m.buffer).ok_or(INVALID)?;
            let (offset, range) = (u64::from(m.offset), u64::from(m.bytes));
            if offset + range > size {
                return Err(INVALID);
            }
            let prefix = if binding.written_typed() {
                let view = self.typed_texels(buffer, m, numeric)?;
                storage.texels.push((k as u32, view));
                storage.buffers.push(whole(self.zeros()?));
                0
            } else {
                // The descriptor starts at an aligned word. Shaders skip
                // its prefix and check accesses against the original range.
                let prefix = offset % alignment;
                if !prefix.is_multiple_of(4) || prefix / 4 >= u64::from(dx::STORAGE_PRESENT) {
                    return Err(INVALID);
                }
                storage.buffers.push(vk::DescriptorBufferInfo {
                    buffer,
                    offset: offset - prefix,
                    range: range + prefix,
                });
                prefix as u32 / 4
            };
            storage.bound[k / 4] |= (dx::STORAGE_PRESENT | prefix) << (8 * (k % 4));
        }
        Ok(storage)
    }

    /// The texel view a typed buffer the program only writes stores
    /// through, of its elements in the UAV's format.
    fn typed_texels(
        &self,
        buffer: vk::Buffer,
        m: &ThufurSM5Memory,
        numeric: Numeric,
    ) -> Result<vk::BufferView, i32> {
        let storage = thufur_svga::guest::device_storage_format(m.format);
        let format = formats::color(storage);
        let unit = u64::from(thufur_svga::pixels::texel_unit(storage));
        let range = u64::from(m.elements) * unit;
        if format == vk::Format::UNDEFINED
            || formats::numeric(format) != numeric
            || unit == 0
            || range > u64::from(m.bytes)
        {
            return Err(INVALID);
        }
        // SAFETY: `physical` is the instance's device.
        let features = unsafe {
            self.context
                .instance
                .get_physical_device_format_properties(self.context.physical, format)
        }
        .buffer_features;
        if !features.contains(vk::FormatFeatureFlags::STORAGE_TEXEL_BUFFER) {
            return Err(unsupported("typed UAV buffers of this format", INVALID));
        }
        let offset = u64::from(m.offset);
        if !offset.is_multiple_of(unit)
            || !offset.is_multiple_of(self.context.features.storage_texel_alignment)
        {
            return Err(unsupported("unaligned typed UAV buffer offsets", INVALID));
        }
        let info = vk::BufferViewCreateInfo::default()
            .buffer(buffer)
            .format(format)
            .offset(offset)
            .range(range);
        // SAFETY: The buffer is live and texel-storable, and the range lies
        // inside it.
        let view = unsafe { self.device().create_buffer_view(&info, None) }.map_err(error)?;
        self.commands.borrow_mut().retire(view);
        Ok(view)
    }

    fn set_layout(
        &self,
        bindings: &[vk::DescriptorSetLayoutBinding],
    ) -> Result<vk::DescriptorSetLayout, i32> {
        let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings);
        // SAFETY: The device and the create info are live.
        unsafe { self.device().create_descriptor_set_layout(&info, None) }.map_err(error)
    }

    /// The pipeline of a compute program with its SPIR-V.
    fn compute(&self, program: Compiled, words: Vec<u32>) -> Result<Compute, i32> {
        let stage = vk::ShaderStageFlags::COMPUTE;
        let resources = stage_bindings(&program, stage);
        let mut compute = Compute {
            program,
            sets: [vk::DescriptorSetLayout::null(); 2],
            pipeline: None,
            released: self.released.clone(),
        };
        let block = vk::DescriptorSetLayoutBinding::default()
            .binding(spirv::VERTEX_BLOCK)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(stage);
        compute.sets[0] = self.set_layout(&[block])?;
        compute.sets[1] = self.set_layout(&resources)?;
        let mut sets = compute.sets.to_vec();
        let mut push = Vec::new();
        if pipelines::rooted(&compute.program) {
            let heap = self.heap_layouts().map_err(error)?;
            sets.resize(dx::HEAP_SETS[0] as usize, self.pipelines.borrow().empty);
            sets.extend(heap);
            push.push(
                vk::PushConstantRange::default()
                    .stage_flags(stage)
                    .offset(dx::ROOT_ADDRESS)
                    .size(8),
            );
        }
        let info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&sets)
            .push_constant_ranges(&push);
        let device = self.device();
        // SAFETY: The device, the set layouts and the create info are live.
        let layout = unsafe { device.create_pipeline_layout(&info, None) }.map_err(error)?;
        let layout = self.builds.layout(layout);
        let require_wave_size =
            pipelines::waves(&compute.program) && self.context.features.wave_stages.contains(stage);
        let code = compute.program.bytes;
        let sources: Vec<Source> = vec![(stage, Box::new(|| Ok(words)))];
        let held = layout.clone();
        let build = self
            .builds
            .start(code, sources, true, false, move |device, modules| {
                let (_, module) = modules.stages[0];
                pipelines::compute_pipeline(device, held.handle, module, require_wave_size)
            });
        compute.pipeline = Some((layout, build));
        Ok(compute)
    }

    /// Has a scan wait for a compute shader's pipeline.
    pub(super) fn prepare_compute(&self, shader: Handle) -> i32 {
        // SAFETY: The shader is a `Compute` this backend made, which the
        // device holds through the call.
        let compute = unsafe { shader.cast::<Compute>().as_ref() };
        let Some((_, build)) = compute.and_then(|compute| compute.pipeline.as_ref()) else {
            return INVALID;
        };
        let needed = self.builds.need(build).and_then(|_| self.admit(true));
        needed.err().unwrap_or(0)
    }

    fn run_dispatch(&self, d: &ThufurSM5Dispatch) -> Result<(), i32> {
        // SAFETY: The shader is a `Compute` this backend made, which the
        // device holds through the call.
        let compute = unsafe { d.shader.cast::<Compute>().as_ref() }.ok_or(INVALID)?;
        if d.arguments.is_null() && (!d.count.is_null() || d.groups.contains(&0)) {
            return if d.count.is_null() {
                Ok(())
            } else {
                Err(INVALID)
            };
        }
        let (layout, build) = compute.pipeline.as_ref().ok_or(INVALID)?;
        let pipeline = self.builds.need(build)?;
        self.admit(true)?;
        self.reserve_queries();
        self.retire_released();
        // SAFETY: The device lends the root block through the call.
        let root = unsafe { d.root.as_ref() }
            .filter(|_| pipelines::rooted(&compute.program))
            .map(|block| self.root_copy(block))
            .transpose()?;
        let indirect = (!d.arguments.is_null())
            .then(|| self.dispatch_arguments(d))
            .transpose()?;
        // SAFETY: The device lends its records through the call: as many
        // as it counts, and a sampler for each slot.
        let (memory, views, samplers) = unsafe {
            (
                records(d.memory, d.memory_count as usize),
                records(d.resources, d.resource_count as usize),
                records(d.samplers, dx::SAMPLER_COUNT as usize),
            )
        };
        let program = &compute.program;
        let sampler = |slot: u32, computing: bool| {
            let state = samplers.get(slot as usize).ok_or(INVALID)?;
            let comparison = Comparison::new(state.compare, state.mag);
            Ok((self.sm5_sampler(state, computing)?, comparison))
        };
        let (set, bound) =
            self.resource_set(program, compute.sets[1], views, sampler, memory, 0)?;
        let block = draws::block(
            [0.; 4],
            [0; 4],
            &bound,
            &program.constants,
            d.constants,
            d.constant_count,
            program.classes(&d.classes)?,
        );
        let device = self.device();
        let align = (self.context.limits.min_uniform_buffer_offset_alignment as usize).max(16);
        let mut commands = self.commands.borrow_mut();
        let (stream, offsets) = commands
            .upload(&self.context, &[block.as_bytes()], align)
            .map_err(error)?;
        let shared = commands
            .descriptors(device, compute.sets[0])
            .map_err(error)?;
        drop(commands);
        let info = vk::DescriptorBufferInfo {
            buffer: stream,
            offset: offsets[0],
            range: block.as_bytes().len() as u64,
        };
        let write = vk::WriteDescriptorSet::default()
            .dst_set(shared)
            .dst_binding(spirv::VERTEX_BLOCK)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .buffer_info(slice::from_ref(&info));
        // SAFETY: The set is unused and the write's info is live.
        unsafe { device.update_descriptor_sets(&[write], &[]) };
        let [x, y, z] = d.groups;
        let counted = self.next_queries(None);
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; the pipeline, layout and sets
            // live until it ran.
            unsafe {
                device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::COMPUTE, pipeline);
                device.cmd_bind_descriptor_sets(
                    commands,
                    vk::PipelineBindPoint::COMPUTE,
                    layout.handle,
                    0,
                    &[shared, set],
                    &[],
                );
                if let Some((address, heap)) = root {
                    device.cmd_bind_descriptor_sets(
                        commands,
                        vk::PipelineBindPoint::COMPUTE,
                        layout.handle,
                        dx::HEAP_SETS[0],
                        &heap,
                        &[],
                    );
                    device.cmd_push_constants(
                        commands,
                        layout.handle,
                        vk::ShaderStageFlags::COMPUTE,
                        dx::ROOT_ADDRESS,
                        &address.to_ne_bytes(),
                    );
                }
                counted.begin(device, commands);
                match indirect {
                    Some((buffer, offset)) => {
                        device.cmd_dispatch_indirect(commands, buffer, offset);
                    }
                    None => device.cmd_dispatch(commands, x, y, z),
                }
                counted.end(device, commands);
            }
        });
        Ok(())
    }
}

fn counter_word(counter: &Owned) -> Result<&Staging, i32> {
    // SAFETY: A counter handle is a `Counter` this backend made, which the
    // device holds through the borrow.
    let counter = unsafe { counter.handle().cast::<Counter>().as_ref() }.ok_or(INVALID)?;
    Ok(counter.word())
}

impl ShaderModel5 for Vulkan {
    fn supports_fl11(&self) -> bool {
        let f = &self.context.features;
        let limits = &self.context.limits;
        f.geometry
            && f.clip_distance
            && f.cull_distance
            && f.tessellation
            && f.transform_feedback
            && f.streams
            && f.indirect
            && f.int64
            && f.vertex_stores
            && f.fragment_stores
            && f.storage_images
            && f.indexed_bindings
            && f.gather_offsets
            && f.cube_arrays
            && f.viewports
            && f.sample_shading
            && f.logic
            && limits.max_compute_work_group_invocations >= 1024
            && limits.max_compute_shared_memory_size >= 32 * 1024
            && limits.max_compute_work_group_size[0] >= 1024
            && limits.max_compute_work_group_size[1] >= 1024
            && limits.max_compute_work_group_size[2] >= 64
            && limits.max_viewports >= 16
            && limits.max_tessellation_patch_size >= 32
            && limits.max_bound_descriptor_sets > dx::SETS.len() as u32
    }

    fn shader(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: Option<Wake>,
        data: *mut c_void,
    ) -> Io<Owned> {
        self.retire_released();
        // Each stage's resources take a set of their own.
        let sets = dx::SETS.len() as u32 + 1;
        if stage != 5
            && (!(3..5).contains(&stage)
                || !self.context.features.tessellation
                || self.context.limits.max_bound_descriptor_sets < sets)
        {
            return unsupported("tessellation", Err(FAILED));
        }
        let wake = wake.map(|wake| Wakeup(wake, data));
        let checked = (self.await_checked(stage, tokens, wake)).unwrap_or(Err(BUILDING))?;
        let program = self.native_program(&checked, tokens.len())?;
        if stage == 5 {
            return Ok(owned(self.compute(program, checked.words.clone())?));
        }
        Ok(owned(Patch {
            program: Rc::new(program),
            released: self.released.clone(),
        }))
    }

    /// The translation decorates `globallycoherent` buffers Coherent and
    /// takes a fence on device memory at device scope.
    fn device_fences(&self) -> bool {
        true
    }

    fn dispatch(&self, dispatch: &ThufurSM5Dispatch) -> Io {
        self.run_dispatch(dispatch)
    }

    fn counter(&self, count: u32) -> Io<Owned> {
        self.retire_released();
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER
            | vk::BufferUsageFlags::TRANSFER_SRC
            | vk::BufferUsageFlags::TRANSFER_DST;
        let mut word = Staging::with_usage(&self.context, 4, usage).map_err(error)?;
        word.bytes_mut().copy_from_slice(&count.to_ne_bytes());
        Ok(owned(Counter {
            word: Some(word),
            released: self.released.clone(),
        }))
    }

    fn reset_counter(&self, counter: &Owned, value: u32) -> Io {
        let word = counter_word(counter)?.buffer;
        self.record(|device, commands| {
            // SAFETY: The buffer is recording and the word outlives it.
            unsafe { device.cmd_fill_buffer(commands, word, 0, 4, value) };
        });
        Ok(())
    }

    fn read_counter(&self, counter: &Owned) -> Io<u32> {
        let word = counter_word(counter)?;
        if !self.flush() {
            return Err(FAILED);
        }
        let bytes = word.bytes().try_into().map_err(|_| INVALID)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn copy_counter(&self, counter: &Owned, buffer: Handle, offset: u32) -> Io {
        let word = counter_word(counter)?.buffer;
        let (target, size) = self.native_buffer(buffer).ok_or(INVALID)?;
        if !offset.is_multiple_of(4) || u64::from(offset) + 4 > size {
            return Err(INVALID);
        }
        let region = vk::BufferCopy {
            src_offset: 0,
            dst_offset: offset.into(),
            size: 4,
        };
        self.record(|device, commands| {
            // SAFETY: The buffer is recording; both buffers outlive the
            // copy.
            unsafe { device.cmd_copy_buffer(commands, word, target, &[region]) };
        });
        Ok(())
    }

    fn graphics_plan(&self, stage: u32, shader: u32, plan: &mut ThufurSM5GraphicsPlan) -> Io {
        let program = self.program(stage, shader, 0, 0)?;
        let storage = &program.storage;
        if program.program.dx.is_none() || storage.len() > plan.bindings.len() {
            return Err(INVALID);
        }
        plan.count = storage.len() as u32;
        plan.bindings[..storage.len()].copy_from_slice(storage);
        Ok(())
    }

    fn graphics_bindings(&self, stage: u32, shader: u32, memory: &[ThufurSM5Memory]) -> Io<Owned> {
        let program = self.program(stage, shader, 0, 0)?;
        if memory.len() != program.storage.len() {
            return Err(INVALID);
        }
        Ok(owned(Memory(memory.to_vec())))
    }

    fn image_bindings(
        &self,
        _stage: u32,
        _shader: u32,
        resources: &[ThufurDXResourceView],
        samplers: &[ThufurSM5Sampler],
    ) -> Io<Owned> {
        Ok(owned(Stage::native(resources, samplers)))
    }

    fn tessellation_bindings(&self, b: &ThufurTessellationBindings) -> Io<Owned> {
        // SAFETY: The shader is a `Patch` this backend made, which the
        // device holds through the call.
        let shader = unsafe { b.shader.cast::<Patch>().as_ref() }.ok_or(INVALID)?;
        // SAFETY: The device lends its records through the call: as many
        // as it counts, and a sampler for each slot.
        let (constants, memory, resources, samplers) = unsafe {
            (
                records(b.constants, b.constant_count as usize * 4),
                records(b.memory, b.memory_count as usize),
                records(b.resources, b.resource_count as usize),
                records(b.samplers, dx::SAMPLER_COUNT as usize),
            )
        };
        if memory.len() != shader.program.storage.len() {
            return Err(INVALID);
        }
        Ok(owned(Tessellation {
            program: shader.program.clone(),
            constants: constants.to_vec(),
            classes: shader.program.classes(&b.classes)?.to_vec(),
            memory: memory.to_vec(),
            bound: Stage::native(resources, samplers),
        }))
    }

    fn indirect_draw(
        &self,
        input: &ThufurIndirectDrawInput,
    ) -> Io<(ThufurIndirectDrawPlan, Option<Owned>)> {
        self.plan_indirect(input)
    }
}
