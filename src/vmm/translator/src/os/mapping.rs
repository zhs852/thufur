use super::Mapping;
use std::{io, ptr};

impl Mapping {
    pub fn new(size: usize, executable: bool) -> io::Result<Self> {
        // SAFETY: An anonymous mapping takes no pointers.
        let base = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE | if executable { libc::PROT_EXEC } else { 0 },
                if executable {
                    super::CODE_FLAGS
                } else {
                    libc::MAP_PRIVATE | libc::MAP_ANON
                },
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: base.cast(),
            size,
        })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: The mapping is this one's, and nothing runs from it once
        // it is dropped.
        unsafe { libc::munmap(self.base.cast(), self.size) };
    }
}
