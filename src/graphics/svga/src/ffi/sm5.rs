use std::ffi::c_char;

#[unsafe(no_mangle)]
pub extern "C" fn thufur_indirect_source() -> *const c_char {
    thufur_shader::metal::library::INDIRECT.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn thufur_indirect_header_source() -> *const c_char {
    thufur_shader::metal::library::INDIRECT_HEADER.as_ptr()
}

/// The backend's sampler record, ThufurSM5Sampler.
#[repr(C)]
pub struct Sampler {
    pub(super) u: u32,
    pub(super) v: u32,
    pub(super) w: u32,
    pub(super) mip: u32,
    pub(super) min: u32,
    pub(super) mag: u32,
    pub(super) lod_bias: f32,
    pub(super) min_lod: f32,
    pub(super) max_lod: f32,
    pub(super) anisotropy: u32,
    pub(super) compare: u32,
    pub(super) border: [f32; 4],
    pub(super) reduction: u32,
    pub(super) flags: u32,
}

impl Sampler {
    fn valid(&self) -> bool {
        crate::draw::Sampler {
            u: self.u,
            v: self.v,
            w: self.w,
            mip: self.mip,
            min: self.min,
            mag: self.mag,
            lod_bias: self.lod_bias,
            min_lod: self.min_lod,
            max_lod: self.max_lod,
            anisotropy: self.anisotropy,
            compare: self.compare,
            ..crate::draw::Sampler::default()
        }
        .valid()
    }
}

/// # Safety
/// `state` is null or points to one readable sampler record.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn thufur_sm5_sampler_valid(state: *const Sampler) -> bool {
    // SAFETY: The caller lends one readable record, or null.
    unsafe { state.as_ref() }.is_some_and(Sampler::valid)
}
