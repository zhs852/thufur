//! The device a host creates, with the services it gives.
use crate::{Config, base::*, host::HostLink};
#[cfg(target_os = "macos")]
use std::ffi::CString;
use std::{marker::PhantomPinned, ptr};
use thufur_svga::transfer;

impl State {
    /// A device as `config` describes, pinned for the backend's callbacks.
    pub fn create(config: &Config) -> Result<Box<Self>, String> {
        #[cfg(target_os = "macos")]
        let backend = CString::new(config.backend.as_os_str().as_encoded_bytes())
            .map_err(|_| "invalid backend path".to_owned())?;
        // SAFETY: Hosts outlive their devices, as `Device::new` requires.
        let host = unsafe {
            HostLink::new(
                config.host,
                config.ram_bytes,
                config.vram_bytes,
                config.vram,
            )
        };
        let mut s = Box::new(State {
            host,
            mode: Mode::default(),
            invalidated: false,
            enable: false,
            config: false,
            cursor: CursorState::default(),
            scratch: vec![0; SVGA_SCRATCH_SIZE as usize].into_boxed_slice(),
            new_width: 0,
            new_height: 0,
            new_depth: 0,
            pitchlock: 0,
            gmrfb: transfer::GmrFramebuffer {
                gmr: 0,
                offset: 0,
                pitch: 0,
                format: 0,
            },
            gmrfb_defined: false,
            screen_objects: false,
            display_count: config.display_count,
            auto_resize: config.auto_resize,
            desktop_paced: false,
            screens: Default::default(),
            guest: 0,
            svgaid: 0,
            svga3: config.svga3,
            // SVGA3 always offers guest-backed objects.
            objects: config.svga3 || config.objects,
            devcap: 0,
            command_high: 0,
            command_prepend_high: 0,
            command_contexts: 0,
            command_dx_context: 0,
            command_active: false,
            command_waiting: false,
            shaders_translating: false,
            readback_active: false,
            draw_pending: false,
            shader_pending: 0,
            draw_result: Status::Done,
            draw_count: 0,
            draw_ranges: 0,
            commands: None,
            readback_source: Readback::None,
            paging_invalidations: Vec::new(),
            command_serial: 0,
            extension: None,
            command_timer: None,
            command_waker: None,
            target_timer: None,
            fence_goal: 0,
            syncing: false,
            irq_mask: 0,
            irq_status: 0,
            batch_active: false,
            batch_failed: false,
            batch_pass: 0,
            batch_commands: 0,
            batch_draws: 0,
            stat_errors: 0,
            diagnostic_next: 0,
            diagnostic_count: 0,
            diagnostic_reason: String::new(),
            diagnostic_seen_count: 0,
            diagnostic_seen: [0; 64],
            diagnostic_shader_crc: [0; 3],
            diagnostic_shader_reported: [false; 3],
            diagnostic_command_valid: false,
            diagnostic: [Diagnostic::zeroed(); 8],
            render: None,
            buffer_capacity: config.buffer_capacity,
            image_capacity: config.image_capacity,
            graphics_memory_mb: config.memory_mb,
            pipeline_preparing: ptr::null(),
            buffer_bytes: 0,
            resource_bytes: 0,
            content_generation: 0,
            stream_generation: 0,
            stream_pending: false,
            stream_written: false,
            auto_draw: false,
            draws_queued: false,
            contexts: Contexts::new(),
            shader: ShaderSlots::new(),
            draw_context: None,
            ahead: None,
            dx_view_slots: [0; 512],
            residency_active: false,
            cache_define: false,
            cache_stream_define: false,
            cpu_replacing: false,
            residency_epoch: 0,
            surfaces: Vec::new(),
            surface_ids: Default::default(),
            fifo_poll_timer: None,
            fifo_watch_timer: None,
            watch: None,
            interrupts: None,
            gmr_id: 0,
            gmrs: std::array::from_fn(|_| Gmr::default()),
            gb: None,
            fifo_storage: None,
            fifo_ptr: ptr::null_mut(),
            fifo_size: crate::Device::fifo_size(config.svga3),
            staged_fifo: None,
            staging: false,
            fifo_configured: false,
            fifo_min: 0,
            fifo_max: 0,
            fifo_next: 0,
            fifo_stop: 0,
            redraw_fifo: [Rect::zeroed(); 512],
            redraw_fifo_last: 0,
            _pinned: PhantomPinned,
        });
        #[cfg(target_os = "macos")]
        s.backend_open(&backend)?;
        #[cfg(not(target_os = "macos"))]
        s.backend_open()?;
        let pages = s.fifo_size as usize / size_of::<FifoPage>();
        let fifo = vec![FifoPage([0; 1024]); pages].into_boxed_slice();
        s.fifo_ptr = s.fifo_storage.insert(fifo).as_mut_ptr().cast();
        s.init();
        s.command_buffer_init();
        if s.svga3 {
            s.extension_init();
        }
        Ok(s)
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.finalize();
    }
}
