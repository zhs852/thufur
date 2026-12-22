//! The Vulkan backend of Linux and Windows hosts.
use super::*;
use crate::report::{self, Severity};
use ash::vk;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    sync::Mutex,
};

mod bindings;
mod blits;
mod buffers;
mod builds;
mod capture;
mod clears;
mod commands;
mod context;
mod copies;
mod depth_state;
mod draws;
mod formats;
mod geometry;
mod images;
mod indirect;
#[cfg(target_os = "linux")]
mod leases;
mod multisample;
mod pipelines;
mod pool;
mod queries;
mod reads;
mod recording;
mod regions;
mod residency;
mod rows;
mod samplers;
mod samples;
mod scanout;
mod segment;
mod shaders;
mod sm5;
mod space_transfers;
mod spaces;
mod submission;
mod surfaces;
mod tiles;
mod waiter;

use commands::{Commands, Staging};
use context::Context;
use images::Image;

/// Invalid input, as the backend interfaces number their errors.
const INVALID: i32 = -1;
const BUDGET: i32 = -2;
const ALLOCATION: i32 = -3;
const RENDERER: i32 = -4;

pub struct Vulkan {
    commands: RefCell<Commands>,
    images: RefCell<HashMap<u32, Image>>,
    /// The bytes the guest's images may take.
    budget: u64,
    allocated: Cell<u64>,
    /// A GPU failure, latched until recovery.
    failed: Cell<bool>,
    programs: RefCell<shaders::Programs>,
    pipelines: RefCell<pipelines::Pipelines>,
    builds: builds::Builds,
    /// A pipeline lease is open: its draw prepares and records nothing.
    preparing: Cell<bool>,
    samplers: RefCell<HashMap<samplers::SamplerKey, vk::Sampler>>,
    placeholders: RefCell<samplers::Placeholders>,
    queries: RefCell<queries::Counting>,
    blitter: RefCell<Option<blits::Blitter>>,
    resampler: RefCell<Option<samples::Resampler>>,
    arguments: RefCell<Option<indirect::Arguments>>,
    buffers: RefCell<buffers::Buffers>,
    /// The rows that buffer render targets draw into, by buffer handle.
    rows: RefCell<HashMap<usize, Image>>,
    captures: RefCell<capture::Captures>,
    segments: RefCell<segment::Held>,
    spaces: RefCell<spaces::Held>,
    empty: RefCell<bindings::Empty>,
    released: commands::Released,
    workspace: regions::Workspace,
    display_pixels: RefCell<Vec<u8>>,
    reading: RefCell<reads::Display>,
    passes: scanout::Passes,
    #[cfg(target_os = "linux")]
    leases: RefCell<leases::Leases>,
    context: Context,
}

// SAFETY: The backend is entered only by the thread that holds the device,
// and the staging mappings it keeps are its own.
unsafe impl Send for Vulkan {}

impl Backend for Vulkan {}

impl Vulkan {
    /// A backend for `graphics_bytes` of guest graphics memory, refusing a
    /// host without a Vulkan 1.3 device that renders.
    pub fn open(graphics_bytes: u64, _images: u32) -> Result<Self, String> {
        let context = Context::new()?;
        let failed = |error: vk::Result| format!("Cannot prepare Vulkan drawing: {error}");
        let device = &context.device;
        let mut pipelines = pipelines::Pipelines::new(device, &context.features).map_err(failed)?;
        let mut queries = match queries::Counting::new(&context) {
            Ok(queries) => queries,
            Err(error) => {
                pipelines.destroy(device);
                return Err(failed(error));
            }
        };
        let made = Commands::new(&context).and_then(|mut commands| {
            let builds = builds::Builds::new(device).inspect_err(|_| commands.destroy(&context))?;
            Ok((commands, builds))
        });
        let (commands, builds) = match made {
            Ok(made) => made,
            Err(error) => {
                pipelines.destroy(device);
                queries.destroy(device);
                return Err(failed(error));
            }
        };
        Ok(Self {
            commands: RefCell::new(commands),
            images: RefCell::default(),
            budget: graphics_bytes,
            allocated: Cell::new(0),
            failed: Cell::new(false),
            programs: RefCell::default(),
            pipelines: RefCell::new(pipelines),
            builds,
            preparing: Cell::new(false),
            samplers: RefCell::default(),
            placeholders: RefCell::default(),
            queries: RefCell::new(queries),
            blitter: RefCell::default(),
            resampler: RefCell::default(),
            arguments: RefCell::default(),
            buffers: RefCell::default(),
            rows: RefCell::default(),
            captures: RefCell::default(),
            segments: RefCell::default(),
            spaces: RefCell::default(),
            empty: RefCell::default(),
            released: commands::Released::default(),
            workspace: regions::Workspace::default(),
            display_pixels: RefCell::default(),
            reading: RefCell::default(),
            passes: scanout::Passes::default(),
            #[cfg(target_os = "linux")]
            leases: RefCell::default(),
            context,
        })
    }

    fn device(&self) -> &ash::Device {
        &self.context.device
    }

    /// Submits what was recorded, without waiting for it; false if the GPU
    /// failed.
    fn submit(&self) -> bool {
        let mut commands = self.commands.borrow_mut();
        let value = commands.recorded();
        let submitted = commands.submit(&self.context);
        let crowded = commands.crowded();
        drop(commands);
        match submitted {
            Ok(false) => return !self.failed.get(),
            Ok(true) => self.seal(value),
            Err(error) => {
                self.reclaim();
                self.seal(value);
                self.collect(value, false);
                self.fail(error);
                return false;
            }
        }
        match crowded {
            Some(oldest) => self.wait(oldest),
            None => self.reclaim(),
        }
    }

    fn seal(&self, value: u64) {
        self.queries.borrow_mut().seal(value);
        self.captures.borrow_mut().seal(value);
    }

    /// Takes the queries' results up to `reached`.
    fn collect(&self, reached: u64, ran: bool) {
        let device = self.device();
        self.queries.borrow_mut().collect(device, reached, ran);
        self.captures.borrow_mut().collect(device, reached, ran);
    }

    /// Takes the results of what the GPU finished and frees what that used;
    /// false if the GPU failed.
    fn reclaim(&self) -> bool {
        let reached = self.commands.borrow().reached(self.device());
        let reached = reached.map_err(|error| self.fail(error)).ok();
        // A lost device runs nothing more.
        self.collect(reached.unwrap_or(u64::MAX), reached.is_some());
        self.commands.borrow_mut().reclaim(self.device(), reached);
        !self.failed.get()
    }

    /// Waits until the GPU reaches `value`; false if it failed.
    fn wait(&self, value: u64) -> bool {
        let waited = self.commands.borrow().wait(self.device(), value);
        if let Err(error) = waited {
            self.fail(error);
        }
        self.reclaim()
    }

    /// Whether submitted work ran up to `value`: zero, one while it runs, or
    /// the backend's error if it never will.
    fn progress(&self, value: u64) -> i32 {
        self.reclaim();
        let commands = self.commands.borrow();
        if commands.ran(value) {
            0
        } else if commands.quiet() {
            RENDERER
        } else {
            1
        }
    }

    /// Latches a GPU failure until recovery.
    fn fail(&self, error: vk::Result) {
        if !self.failed.replace(true) {
            report::backend(
                Severity::Error,
                format!("Vulkan submission failed: {error}"),
            );
        }
    }

    /// Runs what was recorded and waits for it; false if the GPU failed.
    fn flush(&self) -> bool {
        let submitted = self.submit();
        let last = self.commands.borrow().submitted();
        self.wait(last) && submitted
    }

    /// Makes room for one draw's queries. A draw calls it before anything
    /// that its commands use, since it may submit.
    fn reserve_queries(&self) {
        let room = || self.queries.borrow().room() && self.captures.borrow().room();
        while !room() {
            self.submit();
            let oldest = self.commands.borrow().oldest();
            match oldest {
                Some(oldest) if !room() => _ = self.wait(oldest),
                _ => {}
            }
        }
    }

    /// Retires what the device released since the last call.
    fn retire_released(&self) {
        let released: Vec<_> = self.released.borrow_mut().drain(..).collect();
        for retired in released {
            match retired {
                commands::Retired::Definition(id) => self.evict_pipelines(id),
                retired => self.commands.borrow_mut().retire(retired),
            }
        }
    }

    /// Records commands that run after all before them.
    fn record(&self, commands: impl FnOnce(&ash::Device, vk::CommandBuffer)) {
        let mut recorder = self.commands.borrow_mut();
        commands(self.device(), recorder.record(self.device()));
    }

    /// Records a draw into a rendering of `shared`, which it may share with
    /// the draws before it.
    fn render(
        &self,
        shared: commands::Shared,
        rendering: &vk::RenderingInfo,
        draw: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) {
        let mut recorder = self.commands.borrow_mut();
        let buffer = recorder.render(self.device(), shared, rendering);
        draw(self.device(), buffer);
    }

    fn staging(&self, bytes: usize) -> Option<Staging> {
        Staging::new(&self.context, bytes).ok()
    }

    /// Replaces a slot's image with `image`, freeing the old one once the
    /// GPU is done with it.
    fn store(&self, slot: u32, image: Image) {
        self.allocated.set(self.allocated.get() + image.bytes);
        if let Some(old) = self.images.borrow_mut().insert(slot, image) {
            self.release(old);
        }
    }

    fn release(&self, image: Image) {
        self.allocated.set(self.allocated.get() - image.bytes);
        self.commands.borrow_mut().retire(image);
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        self.retire_released();
        self.flush();
        for image in (self.images.take().into_values()).chain(self.rows.take().into_values()) {
            image.free(self.device());
        }
        self.builds.stop();
        let device = &self.context.device.clone();
        self.pipelines.borrow_mut().destroy(device);
        for (_, sampler) in self.samplers.take() {
            // SAFETY: The GPU is idle.
            unsafe { device.destroy_sampler(sampler, None) };
        }
        self.placeholders.borrow_mut().destroy(device);
        self.queries.borrow_mut().destroy(device);
        if let Some(mut blitter) = self.blitter.take() {
            blitter.destroy(device);
        }
        if let Some(mut resampler) = self.resampler.take() {
            resampler.destroy(device);
        }
        if let Some(mut arguments) = self.arguments.take() {
            arguments.destroy(device);
        }
        self.buffers.borrow_mut().destroy(device);
        self.captures.borrow_mut().destroy(device);
        self.empty.borrow_mut().destroy(device);
        self.commands.borrow_mut().destroy(&self.context);
        self.passes.destroy(device);
        #[cfg(target_os = "linux")]
        self.leases.borrow_mut().destroy(device);
        // Last: retired buffers may be placed in a segment.
        self.spaces.borrow_mut().destroy(device);
        self.segments.borrow_mut().destroy(device);
    }
}

/// The failure of a call this backend does not implement, reported once.
fn unsupported<T>(call: &'static str, failure: T) -> T {
    static REPORTED: Mutex<BTreeSet<&str>> = Mutex::new(BTreeSet::new());
    if REPORTED.lock().unwrap().insert(call) {
        report::backend(
            Severity::Warning,
            format!("Vulkan backend does not support {call}"),
        );
    }
    failure
}

/// An interface's error for a failed Vulkan call.
fn error(result: vk::Result) -> i32 {
    match result {
        vk::Result::ERROR_OUT_OF_HOST_MEMORY | vk::Result::ERROR_OUT_OF_DEVICE_MEMORY => ALLOCATION,
        vk::Result::ERROR_FORMAT_NOT_SUPPORTED | vk::Result::ERROR_FEATURE_NOT_PRESENT => INVALID,
        _ => RENDERER,
    }
}
