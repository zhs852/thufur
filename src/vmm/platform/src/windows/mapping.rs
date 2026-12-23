use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE},
    System::Memory::*,
};

pub struct Mapping {
    pub id: u128,
    pub bytes: usize,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    handle: OwnedHandle,
}

// SAFETY: A mapped view is process-wide. Access through the pointer stays unsafe.
unsafe impl Send for Mapping {}
// SAFETY: A shared reference neither writes the view nor unmaps it.
unsafe impl Sync for Mapping {}

impl Mapping {
    pub fn create(id: u128, bytes: usize) -> Option<Self> {
        Self::map(id, bytes, true)
    }

    pub fn open(id: u128, bytes: usize) -> Option<Self> {
        Self::map(id, bytes, false)
    }

    fn map(id: u128, bytes: usize, create: bool) -> Option<Self> {
        // GPUs take host memory in pages of up to this size.
        let bytes = bytes.next_multiple_of(1 << 16);
        let name: Vec<_> = format!("Local\\Thufur-{id:032x}\0")
            .encode_utf16()
            .collect();
        let size = u32::try_from(bytes).ok()?;
        if size == 0 || id == 0 {
            return None;
        }
        // SAFETY: The name is terminated and both calls give us a new handle on success.
        let (raw, access) = unsafe {
            if create {
                (
                    CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        ptr::null(),
                        PAGE_READWRITE,
                        0,
                        size,
                        name.as_ptr(),
                    ),
                    FILE_MAP_WRITE,
                )
            } else {
                (
                    // Direct3D takes the memory only with every right.
                    OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, name.as_ptr()),
                    FILE_MAP_READ,
                )
            }
        };
        if raw.is_null() {
            return None;
        }
        // SAFETY: This handle has a single owner and closes with CloseHandle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: No system calls intervene after CreateFileMappingW.
        if create && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return None;
        }
        // SAFETY: The view covers exactly the requested length or fails.
        let view = unsafe { MapViewOfFile(raw, access, 0, 0, bytes) };
        if view.Value.is_null() {
            return None;
        }
        Some(Self {
            id,
            bytes,
            view,
            handle,
        })
    }

    pub fn pixels(&self) -> *mut u8 {
        self.view.Value.cast()
    }
}

impl AsRawHandle for Mapping {
    fn as_raw_handle(&self) -> RawHandle {
        self.handle.as_raw_handle()
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: Each mapping owns one view until it drops.
        unsafe { UnmapViewOfFile(self.view) };
    }
}
