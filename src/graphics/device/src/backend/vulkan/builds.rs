//! Builds pipelines off the device thread so driver compilation does not hold
//! the device lock. Draws retry via `AsyncBatch::poll` while a pipeline builds,
//! or skip it once its patience expires.
use super::{Vulkan, error, pipelines};
use crate::backend::Status;
use ash::vk;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread::{Builder, JoinHandle, available_parallelism},
    time::{Duration, Instant},
};

pub const BUILDING: i32 = 1;

/// The bytecode a desktop's or toolkit's pipelines stay below.
pub const SMALL: usize = 24 << 10;

pub struct Layout {
    device: Arc<ash::Device>,
    pub handle: vk::PipelineLayout,
}

impl Drop for Layout {
    fn drop(&mut self) {
        // SAFETY: No build, nor commands being recorded, still use it.
        unsafe { self.device.destroy_pipeline_layout(self.handle, None) };
    }
}

/// Deferred SPIR-V emission so large programs translate off the device thread.
pub type Source = (
    vk::ShaderStageFlags,
    Box<dyn FnOnce() -> Result<Vec<u32>, i32> + Send>,
);

pub struct Modules<'a> {
    device: &'a ash::Device,
    pub stages: Vec<(vk::ShaderStageFlags, vk::ShaderModule)>,
}

impl<'a> Modules<'a> {
    fn new(device: &'a ash::Device, sources: Vec<Source>) -> Result<Self, i32> {
        let mut modules = Self {
            device,
            stages: Vec::new(),
        };
        for (stage, source) in sources {
            let words = source()?;
            let module = pipelines::module(device, &words).map_err(error)?;
            modules.stages.push((stage, module));
        }
        Ok(modules)
    }
}

impl Drop for Modules<'_> {
    fn drop(&mut self) {
        for &(_, module) in &self.stages {
            // SAFETY: A pipeline does not need its modules once made.
            unsafe { self.device.destroy_shader_module(module, None) };
        }
    }
}

pub struct Build {
    device: Arc<ash::Device>,
    made: OnceLock<Result<vk::Pipeline, i32>>,
    /// Until when draws wait for it; none if they always do.
    patience: Option<Instant>,
}

impl Build {
    pub fn get(&self) -> Option<Result<vk::Pipeline, i32>> {
        self.made.get().copied()
    }

    fn awaited(&self) -> bool {
        self.made.get().is_none() && self.patience.is_none_or(|until| Instant::now() < until)
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        if let Some(&Ok(pipeline)) = self.made.get() {
            // SAFETY: The commands that used the pipeline ran.
            unsafe { self.device.destroy_pipeline(pipeline, None) };
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Jobs {
    small: VecDeque<Job>,
    large: VecDeque<Job>,
    stopped: bool,
}

type Shared = Arc<(Mutex<Jobs>, Condvar)>;

pub struct Builds {
    device: Arc<ash::Device>,
    jobs: Shared,
    threads: Vec<JoinHandle<()>>,
    sync: bool,
    waited: RefCell<Vec<Arc<Build>>>,
    kept: Cell<bool>,
    prepared: RefCell<Vec<Arc<Build>>>,
}

fn work(shared: &Shared, large: bool) {
    let (jobs, more) = &**shared;
    loop {
        let mut held = jobs.lock().unwrap();
        let job = loop {
            if held.stopped {
                return;
            }
            let next = held.small.pop_front();
            if let Some(job) = next.or_else(|| held.large.pop_front_if(|_| large)) {
                break job;
            }
            held = more.wait(held).unwrap();
        };
        drop(held);
        job();
    }
}

impl Builds {
    pub fn new(device: &ash::Device) -> Result<Self, vk::Result> {
        let mut builds = Self {
            device: Arc::new(device.clone()),
            jobs: Shared::default(),
            threads: Vec::new(),
            sync: std::env::var_os("THUFUR_VULKAN_SYNC_PIPELINES").is_some_and(|v| v == "1"),
            waited: RefCell::default(),
            kept: Cell::new(false),
            prepared: RefCell::default(),
        };
        // The vCPUs need the other half. The first thread keeps small
        // builds from waiting behind large ones.
        let count = available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 8));
        for index in 0..count {
            let jobs = builds.jobs.clone();
            let thread = Builder::new()
                .name("Vulkan pipelines".into())
                .spawn(move || work(&jobs, index != 0));
            match thread {
                Ok(thread) => builds.threads.push(thread),
                Err(_) => {
                    builds.stop();
                    return Err(vk::Result::ERROR_INITIALIZATION_FAILED);
                }
            }
        }
        Ok(builds)
    }

    pub fn stop(&mut self) {
        *self.jobs.0.lock().unwrap() = Jobs {
            stopped: true,
            ..Jobs::default()
        };
        self.jobs.1.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.waited.take();
        self.prepared.take();
    }

    pub fn layout(&self, handle: vk::PipelineLayout) -> Arc<Layout> {
        Arc::new(Layout {
            device: self.device.clone(),
            handle,
        })
    }

    pub fn run(&self, small: bool, job: impl FnOnce() + Send + 'static) {
        let mut jobs = self.jobs.0.lock().unwrap();
        if small {
            jobs.small.push_back(Box::new(job));
        } else {
            jobs.large.push_back(Box::new(job));
        }
        drop(jobs);
        // The thread for small jobs may be the one a single wake finds.
        self.jobs.1.notify_all();
    }

    /// Prepared pipelines get shorter patience because draws arrive well after preparation.
    pub fn start(
        &self,
        code: usize,
        sources: Vec<Source>,
        always: bool,
        prepared: bool,
        make: impl FnOnce(&ash::Device, &Modules) -> Result<vk::Pipeline, vk::Result> + Send + 'static,
    ) -> Arc<Build> {
        let small = code < SMALL;
        // Windows resets an engine that stands still for two seconds.
        let patience = Duration::from_millis(match (small, prepared) {
            (true, false) => 1000,
            (true, true) => 300,
            (false, _) => 30,
        });
        let build = Arc::new(Build {
            device: self.device.clone(),
            made: OnceLock::new(),
            patience: (!always && !self.sync).then(|| Instant::now() + patience),
        });
        let made = build.clone();
        self.run(small, move || {
            let device = &made.device;
            let built = Modules::new(device, sources)
                .and_then(|modules| make(device, &modules).map_err(error));
            let _ = made.made.set(built);
        });
        build
    }

    pub fn need(&self, build: &Arc<Build>) -> Result<vk::Pipeline, i32> {
        build.get().unwrap_or_else(|| {
            self.waited.borrow_mut().push(build.clone());
            Ok(vk::Pipeline::null())
        })
    }

    pub fn preparing(&self) -> usize {
        let mut prepared = self.prepared.borrow_mut();
        prepared.retain(|build| build.made.get().is_none());
        prepared.iter().filter(|build| build.awaited()).count()
    }

    pub fn waiting(&self) -> bool {
        let mut waited = self.waited.borrow_mut();
        waited.retain(|build| build.awaited() || self.kept.get() && build.made.get().is_none());
        !waited.is_empty()
    }
}

impl Vulkan {
    pub(super) fn admit(&self, kept: bool) -> Result<bool, i32> {
        let mut waited = self.builds.waited.borrow_mut();
        if self.preparing.get() {
            self.builds.prepared.borrow_mut().append(&mut waited);
            return Ok(false);
        }
        self.builds.kept.set(kept);
        if waited.is_empty() {
            return Ok(true);
        }
        let late = |build: &Arc<Build>| build.made.get().is_none() && !build.awaited();
        if !kept && waited.iter().any(late) {
            waited.clear();
            return Ok(false);
        }
        Err(BUILDING)
    }

    pub(super) fn built(&self, draw: impl Fn() -> Result<(), i32>) -> i32 {
        loop {
            match draw() {
                Ok(()) => return 0,
                Err(BUILDING) => {
                    while self.builds.waiting() {
                        std::thread::sleep(Duration::from_micros(50));
                    }
                }
                // The draw itself reports what its preparation met.
                Err(_) if self.preparing.get() => return 0,
                Err(failure) => return failure,
            }
        }
    }

    pub(super) fn draws(&self, draw: impl FnOnce() -> Result<(), i32>) -> Option<Status> {
        match draw() {
            Ok(()) => Some(Status::Done),
            Err(BUILDING) => None,
            Err(_) if self.preparing.get() => Some(Status::Done),
            Err(failure) => Some(Status::Failed(failure)),
        }
    }
}
