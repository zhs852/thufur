use crate::base::*;
#[cfg(target_os = "macos")]
use std::ffi::CStr;
use std::{ffi::c_void, ptr, rc::Rc};

impl State {
    pub fn options_valid(&self) -> Result<(), String> {
        let screens = THUFUR_SCREENS;
        if !(1..=screens).contains(&self.display_count) {
            return Err(format!("thufur-display-count must be in [1, {screens}]"));
        }
        trace_vmware_3d_context_capacity(
            VMSVGA3D_CONTEXT_SLOTS,
            size_of::<Context>() as u32,
            (self.contexts.len() * size_of::<Context>()) as u32,
        );
        // SVGA3 reports the budget in KiB, SVGA II in bytes, in 32-bit
        // registers.
        let memory_max = if self.svga3 {
            u32::MAX >> 10
        } else {
            u32::MAX >> 20
        };
        let memory = self.graphics_memory_mb;
        if !(256..=memory_max).contains(&memory) || !memory.is_multiple_of(64) {
            return Err(format!(
                "thufur-memory-mb must be a multiple of 64 in [256, {memory_max}]"
            ));
        }
        let (images, buffers) = (self.image_capacity, self.buffer_capacity);
        if !(64..=VMSVGA3D_RENDER_SLOTS).contains(&images)
            || images > 64 && buffers < images.max(256)
        {
            return Err(
                "thufur-image-capacity must be in [64, 32768]; larger images require sufficient buffer capacity"
                    .into(),
            );
        }
        if !(128..=VMSVGA3D_SURFACE_SLOTS).contains(&buffers) {
            return Err("thufur-buffer-capacity must be in [128, 32768]".into());
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn backend_open(&mut self, path: &CStr) -> Result<(), String> {
        self.options_valid()?;
        let (metal, selftest) =
            crate::backend::metal::Metal::open(path, self.graphics_bytes(), self.image_capacity)?;
        self.backend_attach(Rc::new(metal), selftest)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn backend_open(&mut self) -> Result<(), String> {
        self.options_valid()?;
        let vulkan =
            crate::backend::vulkan::Vulkan::open(self.graphics_bytes(), self.image_capacity)?;
        self.backend_attach(Rc::new(vulkan), 0)
    }

    fn backend_attach(
        &mut self,
        render: Rc<dyn crate::backend::Backend>,
        selftest: u32,
    ) -> Result<(), String> {
        self.render = Some(render);
        let device = ptr::from_mut(self).cast();
        if self.residency().configure(evict, device) != 0 {
            self.backend_close();
            return Err("Cannot configure Thufur realization residency".into());
        }
        if selftest != 0 {
            trace_vmware_3d_backend_selftest(selftest);
        }
        Ok(())
    }

    pub fn backend_close(&mut self) {
        if self.render.is_some() {
            self.async_ops().discard();
        }
        self.command_buffer_clear();
        self.extension_destroy();
        self.gb_clear();
        self.surfaces_clear();
        if self.render.is_some() {
            let backend = self.backend();
            backend.reset();
            trace_vmware_3d_backend_state(c"close", backend.allocated_bytes());
            self.render = None;
        }
        self.surfaces_clear();
        self.contexts_clear();
    }

    pub fn recover(&mut self) -> bool {
        if self.recovery().recover() <= 0 {
            return false;
        }
        trace_vmware_3d_backend_state(c"recover", self.backend().allocated_bytes());
        (self.batch_failed, self.batch_active) = (false, false);
        true
    }
}

extern "C" fn evict(device: *mut c_void, id: u32) -> i32 {
    // SAFETY: The residency interface passes back the device it was given.
    unsafe { &mut *device.cast::<State>() }.cache_evict(id)
}
