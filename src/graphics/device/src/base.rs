pub use crate::{
    abi::*,
    backend::{Queue, Status},
    protocol::*,
    state::*,
    stream::{Field, Stream},
    trace::*,
};
use std::ffi::CStr;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes};

pub type R<T = ()> = Result<T, &'static CStr>;

/// Hashes the IDs that name the device's objects. Every command looks several
/// up, and the tables are bounded by the device's own limits, so the keys
/// need no defense against collisions a guest could choose.
#[derive(Clone, Copy, Default)]
pub struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u32(&mut self, id: u32) {
        self.0 = u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

pub type IdMap<V> = std::collections::HashMap<u32, V, std::hash::BuildHasherDefault<IdHasher>>;

pub type Io<T = ()> = Result<T, i32>;

pub trait Zeroed: FromZeros + Sized {
    fn zeroed() -> Self {
        Self::new_zeroed()
    }

    fn boxed() -> Box<Self> {
        Self::new_box_zeroed().expect("memory for a zeroed record")
    }
}

impl<T: FromZeros> Zeroed for T {}

pub fn status(status: i32) -> Io {
    if status == 0 { Ok(()) } else { Err(status) }
}

pub fn words_of<T: IntoBytes + Immutable>(value: &T) -> &[u32] {
    const { assert!(align_of::<T>() >= 4 && size_of::<T>().is_multiple_of(4)) };
    <[u32]>::ref_from_bytes(value.as_bytes()).expect("a record of whole words")
}

pub fn words_of_mut<T: FromBytes + IntoBytes>(value: &mut T) -> &mut [u32] {
    const { assert!(align_of::<T>() >= 4 && size_of::<T>().is_multiple_of(4)) };
    <[u32]>::mut_from_bytes(value.as_mut_bytes()).expect("a record of whole words")
}

pub fn ld32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

pub fn ld64(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

pub fn st32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

pub fn st64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

impl State {
    pub fn surface_capacity(&self) -> u32 {
        self.surfaces.len() as u32
    }

    pub fn surface(&self, slot: u32) -> &Surface {
        &self.surfaces[slot as usize].surface
    }

    pub fn surface_mut(&mut self, slot: u32) -> &mut Surface {
        &mut self.surfaces[slot as usize].surface
    }

    pub fn surface_at(&self, slot: u32) -> Option<&Surface> {
        self.surfaces.get(slot as usize).map(|slot| &slot.surface)
    }

    pub fn defined(&self, slot: u32) -> Option<&Surface> {
        self.surface_at(slot).filter(|surface| surface.defined)
    }

    pub fn storage(&self, slot: u32) -> &Storage {
        &self.surfaces[slot as usize].storage
    }

    pub fn storage_mut(&mut self, slot: u32) -> &mut Storage {
        &mut self.surfaces[slot as usize].storage
    }

    pub fn buffer(&self, slot: u32) -> &Buffer {
        &self.storage(slot).buffer
    }

    pub fn buffer_bytes(&self, slot: u32) -> Option<&[u8]> {
        self.surfaces[slot as usize].buffer_bytes()
    }

    pub fn buffer_bytes_mut(&mut self, slot: u32) -> Option<&mut [u8]> {
        self.surfaces[slot as usize].buffer_bytes_mut()
    }

    pub fn mips(&self, slot: u32) -> Option<&[u8]> {
        self.storage(slot).mips.as_deref()
    }

    pub fn mips_mut(&mut self, slot: u32) -> Option<&mut [u8]> {
        self.storage_mut(slot).mips.as_deref_mut()
    }

    pub fn context(&self, slot: u32) -> &Context {
        &self.contexts[slot as usize]
    }

    pub fn context_mut(&mut self, slot: u32) -> &mut Context {
        &mut self.contexts[slot as usize]
    }

    /// Runs `call` with a context out of its slot, so that the call borrows
    /// the context and the device apart. Nothing reaches the slot meanwhile.
    pub fn with_context<T>(
        &mut self,
        slot: u32,
        call: impl FnOnce(&mut Self, &mut Context) -> T,
    ) -> T {
        let mut context = self.contexts.take(slot as usize);
        let result = call(self, &mut context);
        self.contexts.put(slot as usize, context);
        result
    }
}

pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    !data.iter().fold(crc, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            crc >> 1 ^ (0x82f6_3b78 & (crc & 1).wrapping_neg())
        })
    })
}

/// The clock of trace times in nanoseconds, shared with the backend's profile
/// records and a guest's clock bracket: the clock the platform's GPU
/// timestamps are calibrated against.
#[cfg(unix)]
pub fn trace_clock() -> i64 {
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    let clock = libc::CLOCK_MONOTONIC_RAW;
    clock_ns(clock)
}

#[cfg(unix)]
pub fn thread_cpu_ns() -> i64 {
    clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
}

#[cfg(unix)]
fn clock_ns(clock: libc::clockid_t) -> i64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is writable.
    unsafe { libc::clock_gettime(clock, &mut time) };
    time.tv_sec * 1_000_000_000 + time.tv_nsec
}

#[cfg(windows)]
pub fn trace_clock() -> i64 {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let (mut count, mut frequency) = (0, 0);
    // SAFETY: Both outputs are writable; neither call fails on Windows XP or
    // later.
    unsafe {
        QueryPerformanceCounter(&mut count);
        QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(count) * 1_000_000_000 / i128::from(frequency)) as i64
}

#[cfg(windows)]
pub fn thread_cpu_ns() -> i64 {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentThread, GetThreadTimes},
    };
    let mut times = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    let [creation, exit, kernel, user] = &mut times;
    // SAFETY: The pseudo handle names this thread and every output is
    // writable.
    unsafe { GetThreadTimes(GetCurrentThread(), creation, exit, kernel, user) };
    let ticks =
        |time: &FILETIME| i64::from(time.dwHighDateTime) << 32 | i64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) * 100
}
