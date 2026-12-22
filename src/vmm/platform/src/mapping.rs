use rustix::{
    fs::{
        MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, fstat, fstatfs, ftruncate,
        memfd_create,
    },
    io::retry_on_intr,
    ioctl::{Setter, ioctl, opcode},
    mm::{MapFlags, ProtFlags, mmap, munmap},
};
use std::{
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    ptr::{self, NonNull},
};

/// A file whose pages nobody can take away: a reader would fault on them.
const SEALS: SealFlags = SealFlags::SHRINK.union(SealFlags::SEAL);
const DMA_BUF_MAGIC: u64 = 0x444d_4142;
const DMA_BUF_SYNC_RW: u64 = 3;
const DMA_BUF_SYNC_END: u64 = 4;

/// Memory shared with another process: a memfd that keeps its size, or a
/// GPU's dma-buf, which always does.
pub struct Mapping {
    address: NonNull<u8>,
    bytes: usize,
    file: OwnedFd,
    dmabuf: bool,
}

// SAFETY: A mapping is process-wide. Access through the pointer stays unsafe.
unsafe impl Send for Mapping {}
// SAFETY: A shared reference neither writes the memory nor unmaps it.
unsafe impl Sync for Mapping {}

impl Mapping {
    pub fn create(bytes: usize) -> Option<Self> {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let file = memfd_create(c"thufur-display", flags).ok()?;
        ftruncate(&file, bytes as u64).ok()?;
        fcntl_add_seals(&file, SEALS | SealFlags::GROW).ok()?;
        Self::open(file, true)
    }

    /// Maps the whole of `file`, if it keeps its size.
    pub fn open(file: OwnedFd, write: bool) -> Option<Self> {
        let dmabuf = fstatfs(&file).ok()?.f_type as u64 == DMA_BUF_MAGIC;
        if !dmabuf && !fcntl_get_seals(&file).ok()?.contains(SEALS) {
            return None;
        }
        let bytes = usize::try_from(fstat(&file).ok()?.st_size).ok()?;
        let access = if write {
            ProtFlags::READ | ProtFlags::WRITE
        } else {
            ProtFlags::READ
        };
        // SAFETY: A new shared mapping of a file that never shrinks, removed
        // in `drop`; the kernel refuses an empty one.
        let address =
            unsafe { mmap(ptr::null_mut(), bytes, access, MapFlags::SHARED, &file, 0) }.ok()?;
        Some(Self {
            address: NonNull::new(address.cast())?,
            bytes,
            file,
            dmabuf,
        })
    }

    /// Tells one shared file from another while either is open.
    pub fn identity(file: impl AsFd) -> Option<(u64, u64)> {
        let status = fstat(file).ok()?;
        Some((status.st_dev as u64, status.st_ino as u64))
    }

    pub fn pixels(&self) -> *mut u8 {
        self.address.as_ptr()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn file(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    /// The file, if a GPU can read it.
    pub fn dmabuf(&self) -> Option<BorrowedFd<'_>> {
        self.dmabuf.then(|| self.file())
    }

    /// Runs `access`, which reads what the GPU wrote before and writes what
    /// it and other processes read later.
    pub fn access<R>(&self, access: impl FnOnce() -> R) -> R {
        let sync = |flags: u64| {
            if !self.dmabuf {
                return;
            }
            // SAFETY: A dma-buf takes DMA_BUF_IOCTL_SYNC, which reads the
            // address of 64-bit flags.
            let _ = retry_on_intr(|| unsafe {
                let sync = Setter::<{ opcode::write::<u64>(b'b', 0) }, u64>::new(flags);
                ioctl(&self.file, sync)
            });
        };
        sync(DMA_BUF_SYNC_RW);
        let result = access();
        sync(DMA_BUF_SYNC_RW | DMA_BUF_SYNC_END);
        result
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: The mapping is this one's, made in `open`.
        let _ = unsafe { munmap(self.pixels().cast(), self.bytes) };
    }
}
