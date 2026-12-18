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
mod multisample;
mod pipelines;
mod queries;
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
mod unsupported;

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
        let commands = match Commands::new(&context) {
            Ok(commands) => commands,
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
            context,
        })
    }

    fn device(&self) -> &ash::Device {
        &self.context.device
    }

    /// Runs what was recorded and waits for it; false if the GPU failed.
    fn flush(&self) -> bool {
        let ran = self.commands.borrow_mut().flush(&self.context);
        self.queries
            .borrow_mut()
            .collect(self.device(), ran.is_ok());
        self.captures
            .borrow_mut()
            .collect(self.device(), ran.is_ok());
        if let Err(error) = ran {
            report::backend(
                Severity::Error,
                format!("Vulkan submission failed: {error}"),
            );
        }
        ran.is_ok()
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

    /// Records into the command buffer, after and before barriers.
    fn record(&self, commands: impl FnOnce(&ash::Device, vk::CommandBuffer)) {
        let mut recorder = self.commands.borrow_mut();
        recorder.barrier(self.device());
        commands(self.device(), recorder.record(self.device()));
        recorder.barrier(self.device());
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
        self.flush();
        self.allocated.set(self.allocated.get() - image.bytes);
        image.free(self.device());
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        self.retire_released();
        self.flush();
        for image in (self.images.take().into_values()).chain(self.rows.take().into_values()) {
            image.free(self.device());
        }
        let device = self.device();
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
