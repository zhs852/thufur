use std::{
    ffi::{CStr, CString, c_void},
    ptr::NonNull,
};

/// A loaded library; its entry points live as long as it does.
pub struct Module(NonNull<c_void>);

impl Module {
    pub fn open(path: &CStr) -> Result<Self, CString> {
        // SAFETY: The borrowed name is terminated; eager local binding keeps
        // backend symbols private and reports unresolved imports at open.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if let Some(handle) = NonNull::new(handle) {
            return Ok(Self(handle));
        }
        // SAFETY: dlerror returns a terminated, thread-local diagnostic that
        // is copied before another loader operation can replace it.
        let error = unsafe { libc::dlerror() };
        Err(if error.is_null() {
            c"could not load backend library".to_owned()
        } else {
            // SAFETY: The non-null loader diagnostic is live on this thread.
            unsafe { CStr::from_ptr(error) }.to_owned()
        })
    }

    pub fn symbol(&self, name: &CStr) -> Option<NonNull<c_void>> {
        // SAFETY: The module remains owned and the name is terminated. Entry
        // points remain borrowed until the owner closes this module.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) })
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: This owner releases its original loader reference once;
        // callers must join workers and release borrowed entries beforehand.
        unsafe {
            libc::dlclose(self.0.as_ptr());
        }
    }
}
