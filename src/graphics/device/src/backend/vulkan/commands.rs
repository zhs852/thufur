//! The command buffer the backend records into, the submissions the GPU
//! still runs, and the staging they use. One timeline semaphore numbers the
//! submissions, which complete in order; each keeps what it uses until then.
use super::{
    builds::{Build, Layout},
    context::Context,
    images::Image,
    waiter::Waiter,
};
use ash::vk;
use std::{cell::RefCell, collections::VecDeque, rc::Rc, sync::Arc};

/// An object recorded commands use, kept until they ran.
pub enum Retired {
    Staging(Staging),
    View(vk::ImageView),
    Build(Arc<Build>),
    Layout(Arc<Layout>),
    SetLayout(vk::DescriptorSetLayout),
    BufferView(vk::BufferView),
    Pool(vk::DescriptorPool),
    Image(Image),
    /// A dropped SM5 shader's definition, whose pipelines the backend
    /// evicts when it retires what the device released.
    Definition(u64),
}

/// What objects the device holds release, for the backend to retire at
/// its next chance.
pub type Released = Rc<RefCell<Vec<Retired>>>;

impl From<Image> for Retired {
    fn from(image: Image) -> Self {
        Self::Image(image)
    }
}

impl From<Staging> for Retired {
    fn from(staging: Staging) -> Self {
        Self::Staging(staging)
    }
}

impl From<vk::ImageView> for Retired {
    fn from(view: vk::ImageView) -> Self {
        Self::View(view)
    }
}

impl From<Arc<Build>> for Retired {
    fn from(build: Arc<Build>) -> Self {
        Self::Build(build)
    }
}

impl From<Arc<Layout>> for Retired {
    fn from(layout: Arc<Layout>) -> Self {
        Self::Layout(layout)
    }
}

impl From<vk::DescriptorSetLayout> for Retired {
    fn from(layout: vk::DescriptorSetLayout) -> Self {
        Self::SetLayout(layout)
    }
}

impl From<vk::DescriptorPool> for Retired {
    fn from(pool: vk::DescriptorPool) -> Self {
        Self::Pool(pool)
    }
}

impl From<vk::BufferView> for Retired {
    fn from(view: vk::BufferView) -> Self {
        Self::BufferView(view)
    }
}

impl Retired {
    fn free(self, device: &ash::Device) {
        match self {
            Self::Staging(staging) => staging.free(device),
            // SAFETY: The commands that used the view ran.
            Self::View(view) => unsafe { device.destroy_image_view(view, None) },
            // SAFETY: The commands that used the layout ran.
            Self::SetLayout(layout) => unsafe {
                device.destroy_descriptor_set_layout(layout, None)
            },
            // SAFETY: The commands that used the view ran.
            Self::BufferView(view) => unsafe { device.destroy_buffer_view(view, None) },
            // SAFETY: The commands that used the pool's sets ran.
            Self::Pool(pool) => unsafe { device.destroy_descriptor_pool(pool, None) },
            Self::Image(image) => image.free(device),
            Self::Build(build) => drop(build),
            Self::Layout(layout) => drop(layout),
            Self::Definition(_) => {}
        }
    }
}

/// Draw data, written by the host or the pass before an indirect
/// dispatch: submissions fill one chunk after another, and a full chunk is
/// filled again once the last of them completes.
const CHUNK: usize = 4 << 20;
/// The empty chunks kept for later submissions.
const SPARE_CHUNKS: usize = 8;
const STREAM: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::VERTEX_BUFFER.as_raw()
        | vk::BufferUsageFlags::UNIFORM_BUFFER.as_raw()
        | vk::BufferUsageFlags::STORAGE_BUFFER.as_raw()
        | vk::BufferUsageFlags::INDIRECT_BUFFER.as_raw(),
);

/// The descriptor sets one pool holds, and its descriptors of each kind.
const SETS: u32 = 512;
const POOL_SIZES: [vk::DescriptorPoolSize; 8] = [
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::UNIFORM_BUFFER,
        descriptor_count: SETS * 2,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
        descriptor_count: SETS * 8,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::SAMPLED_IMAGE,
        descriptor_count: SETS * 4,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::UNIFORM_TEXEL_BUFFER,
        descriptor_count: SETS,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::SAMPLER,
        descriptor_count: SETS * 2,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_BUFFER,
        descriptor_count: SETS * 4,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_IMAGE,
        descriptor_count: SETS,
    },
    vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_TEXEL_BUFFER,
        descriptor_count: SETS,
    },
];

// SAFETY: A staging buffer owns its handles and mapping, which any thread
// may use while it alone does.
unsafe impl Send for Staging {}

/// A host-visible buffer, mapped while it lives.
pub struct Staging {
    pub buffer: vk::Buffer,
    /// Null for a buffer placed in memory it does not own.
    pub memory: vk::DeviceMemory,
    pub data: *mut u8,
    pub bytes: usize,
}

impl Staging {
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: The mapping covers `bytes` bytes while the buffer lives,
        // and the GPU is done with it whenever the backend reads.
        unsafe { std::slice::from_raw_parts(self.data, self.bytes) }
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: As in `bytes`; the backend writes only what no commands in
        // flight use.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.bytes) }
    }

    /// Copies `pieces` in from `at`, each at a multiple of `align`: where
    /// each went, and the end.
    fn fill(&mut self, pieces: &[&[u8]], mut at: usize, align: usize) -> (Vec<u64>, usize) {
        let bytes = self.bytes_mut();
        let offsets = pieces.iter().map(|piece| {
            let start = at.next_multiple_of(align);
            at = start + piece.len();
            bytes[start..at].copy_from_slice(piece);
            start as u64
        });
        (offsets.collect(), at)
    }
}

/// The submissions in flight at most: past these the CPU waits for the
/// oldest, which bounds the memory they hold.
const IN_FLIGHT: usize = 32;

/// A command buffer with what its commands use, reused once they ran.
#[derive(Default)]
struct Recorder {
    buffer: vk::CommandBuffer,
    retired: Vec<Retired>,
    /// The chunks these commands filled up.
    chunks: Vec<Staging>,
    pools: Vec<vk::DescriptorPool>,
    /// The descriptor pool being allocated from.
    filling: usize,
}

/// Work on the queue that signals `value` once done.
struct Submission {
    value: u64,
    /// None for a sparse binding.
    recorder: Option<Recorder>,
}

pub struct Commands {
    pool: vk::CommandPool,
    timeline: vk::Semaphore,
    waiter: Waiter,
    current: Recorder,
    recording: bool,
    in_flight: VecDeque<Submission>,
    spare: Vec<Recorder>,
    /// The chunk being filled, with the bytes of it used, and empty ones.
    chunk: Option<(Staging, usize)>,
    chunks: Vec<Staging>,
    /// The value the newest submission signals, and the last one found
    /// complete.
    submitted: u64,
    completed: u64,
    /// A sparse binding's value, which the next submission waits for:
    /// barriers do not order bindings.
    bound: Option<u64>,
    /// The rendering left open for draws that may follow in it.
    open: Option<Shared>,
}

/// What a rendering draws into: draws into the same may share it.
#[derive(PartialEq, Eq)]
pub struct Shared {
    pub colors: Vec<Option<Target>>,
    pub depth: Option<Target>,
    pub area: vk::Extent2D,
    pub layers: u32,
    /// The draws reach memory through addresses, which only the guest
    /// orders, so they share with no others.
    pub addressed: bool,
}

/// An attachment's image, its format, and its level, first layer and layers.
pub type Target = (vk::Image, vk::Format, [u32; 3]);

impl Shared {
    /// Whether draws write `image`, or a plane of it.
    pub fn holds(&self, image: &Image) -> bool {
        let mut targets = self.colors.iter().chain([&self.depth]).flatten();
        targets.any(|&(target, ..)| {
            target == image.image || image.chroma.as_ref().is_some_and(|c| c.image == target)
        })
    }
}

impl Recorder {
    fn new(device: &ash::Device, pool: vk::CommandPool) -> Result<Self, vk::Result> {
        let allocate = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: The device and the pool are live.
        let buffers = unsafe { device.allocate_command_buffers(&allocate) }?;
        Ok(Self {
            buffer: buffers[0],
            ..Self::default()
        })
    }

    /// Frees what the commands used and readies the rest for new ones.
    fn reset(&mut self, device: &ash::Device) {
        // SAFETY: The commands completed or never started.
        unsafe {
            let _ = device.reset_command_buffer(self.buffer, vk::CommandBufferResetFlags::empty());
        }
        for retired in self.retired.drain(..) {
            retired.free(device);
        }
        for &pool in &self.pools[..self.pools.len().min(self.filling + 1)] {
            // SAFETY: The sets allocated from the pool are no longer in use.
            let _ = unsafe {
                device.reset_descriptor_pool(pool, vk::DescriptorPoolResetFlags::empty())
            };
        }
        self.filling = 0;
    }

    /// The command buffer goes with its pool.
    fn destroy(mut self, device: &ash::Device) {
        self.reset(device);
        for pool in self.pools {
            // SAFETY: Nothing uses the pool's sets any more.
            unsafe { device.destroy_descriptor_pool(pool, None) };
        }
        for chunk in self.chunks {
            chunk.free(device);
        }
    }
}

impl Commands {
    pub fn new(context: &Context) -> Result<Self, vk::Result> {
        let device = &context.device;
        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(context.family);
        let mut timeline =
            vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
        let semaphore = vk::SemaphoreCreateInfo::default().push_next(&mut timeline);
        // SAFETY: The device is live, and so are the create infos.
        unsafe {
            let pool = device.create_command_pool(&info, None)?;
            let made = Recorder::new(device, pool).and_then(|recorder| {
                let timeline = device.create_semaphore(&semaphore, None)?;
                Ok((recorder, timeline))
            });
            let made = made.and_then(|(recorder, timeline)| {
                let waiter = Waiter::new(device.clone(), timeline)
                    .inspect_err(|_| device.destroy_semaphore(timeline, None))?;
                Ok((recorder, timeline, waiter))
            });
            let (current, timeline, waiter) =
                made.inspect_err(|_| device.destroy_command_pool(pool, None))?;
            Ok(Self {
                pool,
                timeline,
                waiter,
                current,
                recording: false,
                in_flight: VecDeque::new(),
                spare: Vec::new(),
                chunk: None,
                chunks: Vec::new(),
                submitted: 0,
                completed: 0,
                bound: None,
                open: None,
            })
        }
    }

    /// The command buffer, recording, for commands that run after all
    /// before them.
    pub fn record(&mut self, device: &ash::Device) -> vk::CommandBuffer {
        self.close(device);
        let buffer = self.current.buffer;
        if !self.recording {
            let info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            // SAFETY: The current recorder's buffer is new or reset.
            unsafe { device.begin_command_buffer(buffer, &info) }
                .expect("a reset command buffer begins");
            self.recording = true;
        }
        // SAFETY: The buffer is recording outside a rendering.
        unsafe { order(device, buffer) };
        buffer
    }

    /// The command buffer inside a rendering of `shared`, for draws that need
    /// no order past that of their attachments. It stays open for the next.
    pub fn render(
        &mut self,
        device: &ash::Device,
        shared: Shared,
        rendering: &vk::RenderingInfo,
    ) -> vk::CommandBuffer {
        if self.open.as_ref() != Some(&shared) {
            let buffer = self.record(device);
            // SAFETY: The buffer is recording outside a rendering.
            unsafe { device.cmd_begin_rendering(buffer, rendering) };
            self.open = Some(shared);
        }
        self.current.buffer
    }

    /// Ends the open rendering, so what follows waits for its draws.
    pub fn close(&mut self, device: &ash::Device) {
        if self.open.take().is_some() {
            // SAFETY: The buffer is recording inside the rendering.
            unsafe { device.cmd_end_rendering(self.current.buffer) };
        }
    }

    /// Keeps an object until the commands recorded so far have run.
    pub fn retire(&mut self, retired: impl Into<Retired>) {
        self.current.retired.push(retired.into());
    }

    /// The value that signals once everything submitted so far ran.
    pub fn submitted(&self) -> u64 {
        self.submitted
    }

    /// The value that signals once everything recorded so far ran.
    pub fn recorded(&self) -> u64 {
        self.submitted + u64::from(self.recording)
    }

    /// Calls `job` on the waiter's thread once the GPU reaches `value`, with
    /// whether it did.
    pub fn after(&self, value: u64, job: impl FnOnce(bool) + Send + 'static) {
        self.waiter.push(value, job);
    }

    /// Waits until the jobs given to `after` ran.
    pub fn settle(&self) {
        self.waiter.settle();
    }

    /// Submits what was recorded without waiting for it, saying whether
    /// anything was. After a failure all of it is dropped.
    pub fn submit(&mut self, context: &Context) -> Result<bool, vk::Result> {
        if !self.recording {
            return Ok(false);
        }
        let device = &context.device;
        self.close(device);
        self.recording = false;
        match self.queue(context) {
            Ok(next) => {
                self.submitted += 1;
                self.bound = None;
                self.in_flight.push_back(Submission {
                    value: self.submitted,
                    recorder: Some(std::mem::replace(&mut self.current, next)),
                });
                Ok(true)
            }
            Err(failure) => {
                // What the commands retired may serve submissions before
                // them.
                let _ = self.wait(device, self.submitted);
                let mut dropped = std::mem::take(&mut self.current);
                self.recycle(device, &mut dropped);
                self.current = dropped;
                Err(failure)
            }
        }
    }

    /// Queues the current recorder's commands, returning the next recorder.
    fn queue(&mut self, context: &Context) -> Result<Recorder, vk::Result> {
        let device = &context.device;
        let next = match self.spare.pop() {
            Some(recorder) => recorder,
            None => Recorder::new(device, self.pool)?,
        };
        let point = |value| {
            vk::SemaphoreSubmitInfo::default()
                .semaphore(self.timeline)
                .value(value)
                .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        };
        let wait: Vec<_> = self.bound.map(point).into_iter().collect();
        let signal = [point(self.submitted + 1)];
        let buffer = self.current.buffer;
        let buffers = [vk::CommandBufferSubmitInfo::default().command_buffer(buffer)];
        let submit = [vk::SubmitInfo2::default()
            .wait_semaphore_infos(&wait)
            .command_buffer_infos(&buffers)
            .signal_semaphore_infos(&signal)];
        // SAFETY: The buffer is recording, only this thread uses the queue,
        // and the recorder keeps what its commands use.
        let queued = unsafe {
            for_host(device, buffer);
            device
                .end_command_buffer(buffer)
                .and_then(|()| device.queue_submit2(context.queue, &submit, vk::Fence::null()))
        };
        match queued {
            Ok(()) => Ok(next),
            Err(failure) => {
                self.spare.push(next);
                Err(failure)
            }
        }
    }

    /// Queues a sparse binding after the work submitted before it and
    /// before all submitted later.
    pub fn bind_sparse(
        &mut self,
        context: &Context,
        info: vk::BindSparseInfo,
    ) -> Result<(), vk::Result> {
        let (before, value) = ([self.submitted], [self.submitted + 1]);
        let timeline = [self.timeline];
        let mut values = vk::TimelineSemaphoreSubmitInfo::default()
            .wait_semaphore_values(&before)
            .signal_semaphore_values(&value);
        let info = info
            .wait_semaphores(&timeline)
            .signal_semaphores(&timeline)
            .push_next(&mut values);
        // SAFETY: Only this thread uses the queue, and what the binding
        // names is freed no earlier than its value signals.
        unsafe {
            context
                .device
                .queue_bind_sparse(context.queue, &[info], vk::Fence::null())
        }?;
        (self.submitted, self.bound) = (value[0], Some(value[0]));
        self.in_flight.push_back(Submission {
            value: value[0],
            recorder: None,
        });
        Ok(())
    }

    /// Waits until the GPU reaches `value`.
    pub fn wait(&self, device: &ash::Device, value: u64) -> Result<(), vk::Result> {
        let (semaphores, values) = ([self.timeline], [value]);
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        // SAFETY: The semaphore is live, and `value` was submitted.
        unsafe { device.wait_semaphores(&info, u64::MAX) }
    }

    /// Whether nothing submitted still runs.
    pub fn quiet(&self) -> bool {
        self.in_flight.is_empty()
    }

    /// The value of the oldest submission in flight.
    pub fn oldest(&self) -> Option<u64> {
        self.in_flight.front().map(|submission| submission.value)
    }

    /// Whether everything up to `value` ran.
    pub fn ran(&self, value: u64) -> bool {
        value <= self.completed
    }

    /// The value to wait for before submitting more, if too much is in
    /// flight.
    pub fn crowded(&self) -> Option<u64> {
        self.oldest().filter(|_| self.in_flight.len() >= IN_FLIGHT)
    }

    /// The value the GPU reached; an error if it failed for good.
    pub fn reached(&self, device: &ash::Device) -> Result<u64, vk::Result> {
        // SAFETY: The device and the semaphore are live.
        unsafe { device.get_semaphore_counter_value(self.timeline) }
    }

    /// Frees what the submissions up to `reached` used, or all of them if
    /// the device was lost.
    pub fn reclaim(&mut self, device: &ash::Device, reached: Option<u64>) {
        self.completed = reached.unwrap_or(self.completed);
        while (self.oldest()).is_some_and(|value| reached.is_none_or(|reached| value <= reached)) {
            let submission = self.in_flight.pop_front();
            if let Some(mut recorder) = submission.and_then(|s| s.recorder) {
                self.recycle(device, &mut recorder);
                self.spare.push(recorder);
            }
        }
        if !self.recording && self.quiet() {
            for retired in self.current.retired.drain(..) {
                retired.free(device);
            }
        }
    }

    fn recycle(&mut self, device: &ash::Device, recorder: &mut Recorder) {
        for chunk in recorder.chunks.drain(..) {
            if self.chunks.len() < SPARE_CHUNKS {
                self.chunks.push(chunk);
            } else {
                chunk.free(device);
            }
        }
        recorder.reset(device);
    }

    /// Copies `pieces` into stream memory, each at a multiple of `align`,
    /// returning the buffer and each piece's offset in it.
    pub fn upload(
        &mut self,
        context: &Context,
        pieces: &[&[u8]],
        align: usize,
    ) -> Result<(vk::Buffer, Vec<u64>), vk::Result> {
        let bytes = pieces.iter().fold(0, |end: usize, piece| {
            end.next_multiple_of(align) + piece.len()
        });
        if bytes > CHUNK {
            let mut staging = Staging::with_usage(context, bytes, STREAM)?;
            let (offsets, _) = staging.fill(pieces, 0, align);
            let buffer = staging.buffer;
            self.retire(staging);
            return Ok((buffer, offsets));
        }
        let fits = |&(_, used): &(Staging, usize)| used.next_multiple_of(align) + bytes <= CHUNK;
        if !self.chunk.as_ref().is_some_and(fits) {
            let chunk = match self.chunks.pop() {
                Some(chunk) => chunk,
                None => Staging::with_usage(context, CHUNK, STREAM)?,
            };
            if let Some((full, _)) = self.chunk.replace((chunk, 0)) {
                self.current.chunks.push(full);
            }
        }
        let (chunk, used) = self.chunk.as_mut().expect("a chunk with room");
        let (offsets, end) = chunk.fill(pieces, *used, align);
        *used = end;
        Ok((chunk.buffer, offsets))
    }

    /// A descriptor set of `layout` for the commands of this submission.
    pub fn descriptors(
        &mut self,
        device: &ash::Device,
        layout: vk::DescriptorSetLayout,
    ) -> Result<vk::DescriptorSet, vk::Result> {
        let current = &mut self.current;
        loop {
            if current.filling == current.pools.len() {
                let info = vk::DescriptorPoolCreateInfo::default()
                    .max_sets(SETS)
                    .pool_sizes(&POOL_SIZES);
                // SAFETY: The device and the create info are live.
                current
                    .pools
                    .push(unsafe { device.create_descriptor_pool(&info, None) }?);
            }
            let layouts = [layout];
            let info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(current.pools[current.filling])
                .set_layouts(&layouts);
            // SAFETY: The pool and the layout are live.
            match unsafe { device.allocate_descriptor_sets(&info) } {
                Ok(sets) => return Ok(sets[0]),
                Err(vk::Result::ERROR_OUT_OF_POOL_MEMORY | vk::Result::ERROR_FRAGMENTED_POOL) => {
                    current.filling += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Frees everything once the GPU is idle.
    pub fn destroy(&mut self, context: &Context) {
        let device = &context.device;
        let _ = self.submit(context);
        let _ = self.wait(device, self.submitted);
        self.waiter.stop();
        let current = std::mem::take(&mut self.current);
        let running = self.in_flight.drain(..).filter_map(|s| s.recorder);
        for recorder in running.chain(self.spare.drain(..)).chain([current]) {
            recorder.destroy(device);
        }
        let filling = self.chunk.take().map(|(chunk, _)| chunk);
        for chunk in self.chunks.drain(..).chain(filling) {
            chunk.free(device);
        }
        // SAFETY: Every submission finished and nothing waits on the
        // semaphore; the buffers go with their pool.
        unsafe {
            device.destroy_semaphore(self.timeline, None);
            device.destroy_command_pool(self.pool, None);
        }
    }
}

impl Staging {
    pub fn new(context: &Context, bytes: usize) -> Result<Self, vk::Result> {
        Self::with_usage(
            context,
            bytes,
            vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST,
        )
    }

    pub fn with_usage(
        context: &Context,
        bytes: usize,
        usage: vk::BufferUsageFlags,
    ) -> Result<Self, vk::Result> {
        let device = &context.device;
        let info = vk::BufferCreateInfo::default()
            .size(bytes.max(4) as u64)
            .usage(usage);
        // SAFETY: The device and the create info are live.
        let buffer = unsafe { device.create_buffer(&info, None) }?;
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE
            | vk::MemoryPropertyFlags::HOST_COHERENT
            | vk::MemoryPropertyFlags::HOST_CACHED;
        // SAFETY: The buffer is live.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        let flags = if usage.contains(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS) {
            vk::MemoryAllocateFlags::DEVICE_ADDRESS
        } else {
            vk::MemoryAllocateFlags::empty()
        };
        let made = context
            .bind_with(requirements, host, flags)
            .or_else(|_| {
                context.bind_with(
                    requirements,
                    host & !vk::MemoryPropertyFlags::HOST_CACHED,
                    flags,
                )
            })
            .and_then(|memory| {
                // SAFETY: The memory is new, host visible and unbound.
                unsafe {
                    device
                        .bind_buffer_memory(buffer, memory, 0)
                        .and_then(|()| {
                            device.map_memory(
                                memory,
                                0,
                                vk::WHOLE_SIZE,
                                vk::MemoryMapFlags::empty(),
                            )
                        })
                        .map(|data| (memory, data))
                        .inspect_err(|_| device.free_memory(memory, None))
                }
            });
        match made {
            Ok((memory, data)) => Ok(Self {
                buffer,
                memory,
                data: data.cast(),
                bytes,
            }),
            Err(error) => {
                // SAFETY: The buffer was never used.
                unsafe { device.destroy_buffer(buffer, None) };
                Err(error)
            }
        }
    }

    /// A buffer bound to memory it does not own, which `data` maps.
    pub fn over(buffer: vk::Buffer, data: *mut u8, bytes: usize) -> Self {
        Self {
            buffer,
            memory: vk::DeviceMemory::null(),
            data,
            bytes,
        }
    }

    /// A buffer over `bytes` of host-mapped memory at `offset`, which
    /// `data` maps and which outlives the buffer; imported memory names its
    /// `handles`.
    #[allow(clippy::too_many_arguments)]
    pub fn placed(
        context: &Context,
        memory: (vk::DeviceMemory, u32),
        offset: u64,
        data: *mut u8,
        bytes: usize,
        usage: vk::BufferUsageFlags,
        handles: Option<vk::ExternalMemoryHandleTypeFlags>,
    ) -> Result<Self, vk::Result> {
        let device = &context.device;
        let mut external = vk::ExternalMemoryBufferCreateInfo::default();
        let mut info = vk::BufferCreateInfo::default()
            .size(bytes as u64)
            .usage(usage);
        if let Some(handles) = handles {
            external = external.handle_types(handles);
            info = info.push_next(&mut external);
        }
        // SAFETY: The device and the create info are live.
        let buffer = unsafe { device.create_buffer(&info, None) }?;
        // SAFETY: The buffer is live.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        let bound = if requirements.memory_type_bits & 1 << memory.1 == 0
            || !offset.is_multiple_of(requirements.alignment)
        {
            Err(vk::Result::ERROR_FEATURE_NOT_PRESENT)
        } else {
            // SAFETY: The memory covers `offset` plus `bytes`.
            unsafe { device.bind_buffer_memory(buffer, memory.0, offset) }
        };
        match bound {
            Ok(()) => Ok(Self::over(buffer, data, bytes)),
            Err(error) => {
                // SAFETY: The buffer was never used.
                unsafe { device.destroy_buffer(buffer, None) };
                Err(error)
            }
        }
    }

    pub fn free(self, device: &ash::Device) {
        // SAFETY: The GPU is done with the buffer, which goes with its memory
        // if it owns any.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            if self.memory != vk::DeviceMemory::null() {
                device.free_memory(self.memory, None);
            }
        }
    }
}

/// Orders what `buffer` recorded before against what it records after.
///
/// # Safety
///
/// `buffer` is recording.
pub unsafe fn order(device: &ash::Device, buffer: vk::CommandBuffer) {
    let barrier = [vk::MemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .dst_access_mask(vk::AccessFlags2::MEMORY_READ | vk::AccessFlags2::MEMORY_WRITE)];
    let dependency = vk::DependencyInfo::default().memory_barriers(&barrier);
    // SAFETY: The caller's buffer is recording.
    unsafe { device.cmd_pipeline_barrier2(buffer, &dependency) };
}

/// Lets the host read what `buffer` and the commands before it wrote, once
/// it completes.
///
/// # Safety
///
/// `buffer` is recording.
unsafe fn for_host(device: &ash::Device, buffer: vk::CommandBuffer) {
    let barrier = [vk::MemoryBarrier2::default()
        .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
        .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags2::HOST)
        .dst_access_mask(vk::AccessFlags2::HOST_READ)];
    let dependency = vk::DependencyInfo::default().memory_barriers(&barrier);
    // SAFETY: The caller's buffer is recording.
    unsafe { device.cmd_pipeline_barrier2(buffer, &dependency) };
}
