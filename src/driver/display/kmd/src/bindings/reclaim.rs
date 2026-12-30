//! Windows moves pages in use out of a piece it gives up, which is why
//! pieces are single host pages: a larger range seldom goes whole.
use super::{
    adapter::{Adapter, Memory, MemoryPort},
    allocate, free,
    raw::*,
    record,
};
use crate::protocol::registers::MEMORY_WINDOW_PIECES;
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr::null_mut,
};

const TICK: i64 = -10_000_000;
const STEP: u64 = 64 << 20;
const SCAN: u64 = 256 << 20;
const LOW: u64 = 256 << 20;
const RESTORE: u64 = 256 << 20;
const WINDOW_BYTES: u64 = MEMORY_WINDOW_PIECES / 8;
/// SystemPerformanceInformation, whose AvailablePages is at this offset.
const PERFORMANCE: u32 = 2;
const AVAILABLE_PAGES: usize = 0x2c;

pub(super) struct Reclaim {
    thread: *mut c_void,
    state: *mut State,
}

struct State {
    stop: UnsafeCell<KEVENT>,
    port: MemoryPort,
    bitmap: Memory,
    out: u64,
    cursor: u64,
    generation: u64,
    information: u32,
}

impl Reclaim {
    /// Failure is non-fatal: the guest simply keeps its memory.
    pub(super) fn start(adapter: &Adapter) -> Option<Self> {
        let port = adapter.memory_port()?;
        let pieces = port.bytes / port.piece;
        let windows = pieces.div_ceil(MEMORY_WINDOW_PIECES);
        let bitmap = adapter.memory((windows * WINDOW_BYTES) as usize).ok()?;
        let state = allocate(State {
            // SAFETY: KEVENT is plain storage until initialized below.
            stop: UnsafeCell::new(unsafe { zeroed() }),
            port,
            bitmap,
            out: 0,
            cursor: pieces,
            generation: port.generation(),
            information: 0,
        })
        .ok()?;
        // SAFETY: The state is live nonpaged storage at its final address;
        // the thread borrows it until this owner has waited for its exit.
        unsafe {
            KeInitializeEvent((*state).stop.get(), THUFUR_EVENT, 0);
            let mut attributes: OBJECT_ATTRIBUTES = zeroed();
            attributes.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
            attributes.Attributes = OBJ_KERNEL_HANDLE;
            let mut handle = null_mut();
            let mut thread = null_mut();
            let mut status = PsCreateSystemThread(
                &mut handle,
                THUFUR_THREAD_ACCESS,
                &mut attributes,
                null_mut(),
                null_mut(),
                Some(run),
                state.cast(),
            );
            if status == THUFUR_SUCCESS {
                status = ObReferenceObjectByHandle(
                    handle,
                    THUFUR_THREAD_ACCESS,
                    *PsThreadType,
                    THUFUR_KERNEL_MODE,
                    &mut thread,
                    null_mut(),
                );
                if status != THUFUR_SUCCESS {
                    // Without its object the thread cannot be waited for, so
                    // it ends at once and the state is left to it.
                    KeSetEvent((*state).stop.get(), 0, 0);
                }
                ZwClose(handle);
            } else {
                free(state);
            }
            record("ReclaimThreadStatus", status as u32);
            (status == THUFUR_SUCCESS).then_some(Self { thread, state })
        }
    }
}

impl Drop for Reclaim {
    fn drop(&mut self) {
        // SAFETY: PASSIVE teardown. The thread adds every piece back, tells
        // the host and exits; its registers stay mapped until after this.
        unsafe {
            KeSetEvent((*self.state).stop.get(), 0, 0);
            KeWaitForSingleObject(
                self.thread,
                THUFUR_EXECUTIVE,
                THUFUR_KERNEL_MODE,
                0,
                null_mut(),
            );
            ObfDereferenceObject(self.thread);
            free(self.state);
        }
    }
}

unsafe extern "C" fn run(context: *mut c_void) {
    // SAFETY: The owner keeps the state until this thread has exited, and
    // touches only its stop event meanwhile.
    let state = unsafe { &mut *context.cast::<State>() };
    let mut tick = LARGE_INTEGER { QuadPart: TICK };
    // SAFETY: A PASSIVE wait on the state's own event.
    while unsafe {
        KeWaitForSingleObject(
            state.stop.get().cast(),
            THUFUR_EXECUTIVE,
            THUFUR_KERNEL_MODE,
            0,
            &mut tick,
        )
    } == THUFUR_WAIT_TIMEOUT
    {
        state.tick();
    }
    state.restore(u64::MAX);
}

impl State {
    fn tick(&mut self) {
        let generation = self.port.generation();
        if generation != self.generation {
            self.generation = generation;
            self.report(0, self.windows());
        }
        let Some(available) = self.available() else {
            return;
        };
        let target = self.port.target().min(self.port.bytes) / self.port.piece * self.port.piece;
        // What Windows keeps for itself: enough that taking memory never
        // pushes it into paging what it uses.
        let reserve = (512 << 20).max(self.port.bytes / 100 * 15);
        if self.out > target {
            self.restore(self.out - target);
        } else if available < LOW {
            self.restore(RESTORE);
        } else if self.out < target && available > reserve + STEP {
            self.remove(STEP.min(target - self.out));
        }
    }

    fn windows(&self) -> u64 {
        (self.port.bytes / self.port.piece).div_ceil(MEMORY_WINDOW_PIECES)
    }

    fn is_out(&self, piece: u64) -> bool {
        self.bitmap.bytes()[(piece / 8) as usize] >> (piece % 8) & 1 != 0
    }

    fn mark(&mut self, piece: u64, out: bool) {
        let byte = &mut self.bitmap.bytes_mut()[(piece / 8) as usize];
        *byte = *byte & !(1 << (piece % 8)) | u8::from(out) << (piece % 8);
    }

    fn report(&self, first: u64, end: u64) {
        for window in first..end {
            self.port.report(
                self.port.base + window * MEMORY_WINDOW_PIECES * self.port.piece,
                self.bitmap.physical + window * WINDOW_BYTES,
            );
        }
    }

    fn range(&self, piece: u64, pieces: u64) -> (PHYSICAL_ADDRESS, LARGE_INTEGER) {
        (
            PHYSICAL_ADDRESS {
                QuadPart: (self.port.base + piece * self.port.piece) as i64,
            },
            LARGE_INTEGER {
                QuadPart: (pieces * self.port.piece) as i64,
            },
        )
    }

    fn remove(&mut self, bytes: u64) {
        let pieces = self.port.bytes / self.port.piece;
        let (mut taken, mut looked) = (0, 0);
        let (mut lowest, mut highest) = (u64::MAX, 0);
        while taken < bytes && looked < (SCAN / self.port.piece).min(pieces) {
            if self.cursor == 0 {
                self.cursor = pieces;
            }
            self.cursor -= 1;
            looked += 1;
            if self.is_out(self.cursor) {
                continue;
            }
            let (mut start, mut size) = self.range(self.cursor, 1);
            // SAFETY: A PASSIVE call on a range of the machine's own memory;
            // Windows refuses a piece it cannot empty.
            if unsafe { MmRemovePhysicalMemory(&mut start, &mut size) } == THUFUR_SUCCESS {
                self.mark(self.cursor, true);
                taken += self.port.piece;
                lowest = lowest.min(self.cursor);
                highest = highest.max(self.cursor);
            }
        }
        if taken != 0 {
            self.out += taken;
            self.report(
                lowest / MEMORY_WINDOW_PIECES,
                highest / MEMORY_WINDOW_PIECES + 1,
            );
        }
    }

    fn restore(&mut self, bytes: u64) {
        let pieces = self.port.bytes / self.port.piece;
        let mut wanted = bytes.min(self.out) / self.port.piece;
        let (mut lowest, mut highest) = (u64::MAX, 0);
        let mut piece = self.cursor % pieces;
        let mut looked = 0;
        while wanted != 0 && looked < pieces {
            if !self.is_out(piece) {
                (piece, looked) = ((piece + 1) % pieces, looked + 1);
                continue;
            }
            let mut run = 1;
            while run < wanted && piece + run < pieces && self.is_out(piece + run) {
                run += 1;
            }
            let (mut start, mut size) = self.range(piece, run);
            // SAFETY: A PASSIVE call on pieces this driver took out, which
            // nothing else has put back.
            let status = unsafe { MmAddPhysicalMemory(&mut start, &mut size) };
            if status == THUFUR_SUCCESS {
                for added in piece..piece + run {
                    self.mark(added, false);
                }
                self.out -= run * self.port.piece;
                wanted -= run;
                lowest = lowest.min(piece);
                highest = highest.max(piece + run - 1);
            } else {
                record("ReclaimAddStatus", status as u32);
            }
            (piece, looked) = ((piece + run) % pieces, looked + run);
            self.cursor = if piece == 0 { pieces } else { piece };
        }
        if lowest != u64::MAX {
            self.report(
                lowest / MEMORY_WINDOW_PIECES,
                highest / MEMORY_WINDOW_PIECES + 1,
            );
        }
    }

    fn available(&mut self) -> Option<u64> {
        let mut information = [0u32; 128];
        // The structure has grown by build and the call takes only its own
        // length, so the first one that answers is kept.
        let lengths = match self.information {
            0 => 312..=(size_of::<[u32; 128]>() as u32),
            length => length..=length,
        };
        for length in lengths.step_by(8) {
            let mut returned = 0;
            // SAFETY: The kernel writes at most `length` bytes of the buffer.
            let status = unsafe {
                ZwQuerySystemInformation(
                    PERFORMANCE,
                    information.as_mut_ptr().cast(),
                    length,
                    &mut returned,
                )
            };
            if status == THUFUR_SUCCESS {
                self.information = length;
                return Some(u64::from(information[AVAILABLE_PAGES / 4]) * 4096);
            }
        }
        None
    }
}

// SAFETY: The thread's handle and state are plain kernel storage that the
// owner hands between PASSIVE callers whole.
unsafe impl Send for Reclaim {}
// SAFETY: A shared owner reads nothing of them.
unsafe impl Sync for Reclaim {}
