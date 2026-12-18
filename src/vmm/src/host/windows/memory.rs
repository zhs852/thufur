//! The system mapping in vm-memory cannot borrow a device's pages.
use crate::{Error, Result};
use vm_memory::{
    GuestAddress, GuestMemoryError, GuestMemoryRegion, GuestMemoryRegionBytes, GuestMemoryResult,
    GuestRegionCollection, MemoryRegionAddress, MmapRegion, VolatileSlice,
};

pub type Memory = GuestRegionCollection<Region>;

enum Pages {
    Owned(MmapRegion<()>),
    Borrowed(usize),
}

pub struct Region {
    address: GuestAddress,
    size: usize,
    pages: Pages,
}

fn region(address: u64, size: usize, pages: Pages) -> Result<Region> {
    if size == 0 || address.checked_add(size as u64).is_none() {
        return Err(Error::Config("invalid guest memory range".into()));
    }
    Ok(Region {
        address: GuestAddress(address),
        size,
        pages,
    })
}

pub fn new(ranges: &[(u64, usize)]) -> Result<Memory> {
    let regions = ranges
        .iter()
        .map(|&(address, size)| {
            let mapping =
                MmapRegion::new(size).map_err(|e| Error::Config(format!("guest memory: {e}")))?;
            region(address, size, Pages::Owned(mapping))
        })
        .collect::<Result<Vec<_>>>()?;
    Memory::from_regions(regions).map_err(|e| Error::Config(format!("guest memory: {e}")))
}

/// # Safety
/// The caller keeps the pages mapped for every access through this memory.
pub unsafe fn borrowed(host: *mut u8, bytes: u64, address: u64) -> Result<Memory> {
    let region = region(address, bytes as usize, Pages::Borrowed(host as usize))?;
    Memory::from_regions(vec![region])
        .map_err(|e| Error::Config(format!("placing host pages: {e}")))
}

impl Region {
    pub fn as_ptr(&self) -> *mut u8 {
        match &self.pages {
            Pages::Owned(mapping) => mapping.as_ptr(),
            Pages::Borrowed(host) => *host as *mut u8,
        }
    }
}

impl GuestMemoryRegion for Region {
    type B = ();

    fn len(&self) -> u64 {
        self.size as u64
    }

    fn start_addr(&self) -> GuestAddress {
        self.address
    }

    fn bitmap(&self) {}

    fn get_host_address(&self, offset: MemoryRegionAddress) -> GuestMemoryResult<*mut u8> {
        self.check_address(offset)
            .map(|at| self.as_ptr().wrapping_add(at.0 as usize))
            .ok_or(GuestMemoryError::InvalidBackendAddress)
    }

    fn get_slice(
        &self,
        offset: MemoryRegionAddress,
        count: usize,
    ) -> GuestMemoryResult<VolatileSlice<'_>> {
        // SAFETY: The region or the lending device keeps these pages mapped.
        let bytes = unsafe { VolatileSlice::new(self.as_ptr(), self.size) };
        Ok(bytes.subslice(offset.0 as usize, count)?)
    }
}

impl GuestMemoryRegionBytes for Region {}
