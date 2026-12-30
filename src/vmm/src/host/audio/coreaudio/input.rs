use super::{StreamDescription, check};
use crate::{
    Result,
    host::audio::{self, RATE, Ring},
};
use std::{ffi::c_void, ptr, sync::Arc};

#[repr(C)]
struct QueueBuffer {
    capacity: u32,
    data: *mut c_void,
    size: u32,
    user_data: *mut c_void,
    descriptions_capacity: u32,
    descriptions: *mut c_void,
    descriptions_count: u32,
}

type Callback =
    extern "C" fn(*mut c_void, *mut c_void, *mut QueueBuffer, *const c_void, u32, *const c_void);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewInput(
        format: *const StreamDescription,
        callback: Callback,
        context: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        queue: *mut *mut c_void,
    ) -> i32;
    fn AudioQueueAllocateBuffer(
        queue: *mut c_void,
        size: u32,
        buffer: *mut *mut QueueBuffer,
    ) -> i32;
    fn AudioQueueEnqueueBuffer(
        queue: *mut c_void,
        buffer: *mut QueueBuffer,
        descriptions: u32,
        description: *const c_void,
    ) -> i32;
    fn AudioQueueStart(queue: *mut c_void, time: *const c_void) -> i32;
    fn AudioQueueDispose(queue: *mut c_void, immediate: u8) -> i32;
}

const BUFFER_FRAMES: u32 = RATE / 100;
const BUFFERS: usize = 3;

extern "C" fn recorded(
    context: *mut c_void,
    queue: *mut c_void,
    buffer: *mut QueueBuffer,
    _time: *const c_void,
    _descriptions: u32,
    _description: *const c_void,
) {
    // SAFETY: The context is the input's ring, which outlives the
    // queue, and the queue hands back one of its buffers holding `size`
    // bytes of stereo float frames in the format it was made with.
    let (ring, frames) = unsafe {
        let buffer = &*buffer;
        let frames = std::slice::from_raw_parts(
            buffer.data.cast::<[f32; 2]>(),
            buffer.size as usize / size_of::<[f32; 2]>(),
        );
        (&*context.cast::<Ring>(), frames)
    };
    for &frame in frames {
        ring.push(frame);
    }
    // SAFETY: The queue and its buffer are live; a stopping queue refuses it.
    unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) };
}

pub struct Input {
    queue: *mut c_void,
    /// The callback's context, which the shared ring keeps at one address.
    _ring: Arc<Ring>,
}

// SAFETY: An audio queue may be disposed of from any thread.
unsafe impl Send for Input {}

impl audio::Input for Input {
    fn start(ring: Arc<Ring>) -> Result<Self> {
        let mut queue = ptr::null_mut();
        // SAFETY: The format is a constant, the context lives in the input
        // and a null run loop gives the queue a thread of its own.
        check("AudioQueueNewInput", unsafe {
            AudioQueueNewInput(
                &StreamDescription::HOST,
                recorded,
                Arc::as_ptr(&ring).cast_mut().cast(),
                ptr::null(),
                ptr::null(),
                0,
                &mut queue,
            )
        })?;
        let input = Self { queue, _ring: ring };
        for _ in 0..BUFFERS {
            let mut buffer = ptr::null_mut();
            // SAFETY: The queue is live and owns the buffer it allocates.
            unsafe {
                check(
                    "AudioQueueAllocateBuffer",
                    AudioQueueAllocateBuffer(queue, BUFFER_FRAMES * 8, &mut buffer),
                )?;
                check(
                    "AudioQueueEnqueueBuffer",
                    AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()),
                )?;
            }
        }
        // SAFETY: The queue is live.
        check("AudioQueueStart", unsafe {
            AudioQueueStart(queue, ptr::null())
        })?;
        Ok(input)
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: Disposing at once stops the callbacks before the ring goes.
        unsafe { AudioQueueDispose(self.queue, 1) };
    }
}
