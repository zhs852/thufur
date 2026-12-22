//! Functions that the libraries the app links have only in some builds or
//! versions, looked up at run time.
use std::ffi::{CStr, c_void};

/// # Safety
/// `name` must be a C function of type `T`.
pub unsafe fn symbol<T: Copy>(name: &CStr) -> Option<T> {
    const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
    // SAFETY: dlsym only reads the loaded objects' symbol tables.
    let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    // SAFETY: the caller names a function of type `T`, a function pointer as
    // wide as the address.
    (!address.is_null()).then(|| unsafe { std::mem::transmute_copy(&address) })
}
