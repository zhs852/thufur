//! Batches and the engines' completion timelines. Both engines record on
//! the one queue, in the order the device submits their work; ending a
//! batch or a host submission queues what was recorded, and a sealed token
//! completes with it.
use super::{
    INVALID, RENDERER, Vulkan,
    reads::{Display, Read, Wakeup},
};
use crate::backend::*;
use std::{ffi::c_void, slice};
use thufur_svga::transfer;

/// An engine's timeline. The copy engine's holds the value its last copy
/// signals, and lends the staging that the read it started lands in.
pub(super) struct Node {
    pub engine: u32,
    pub last: u64,
    pub pixels: Vec<u8>,
    pub read: Option<Read>,
    /// The bytes of `pixels` that `read` fills.
    pub bytes: usize,
}

/// A sealed submission: the value it signals, or the backend's error.
struct Token(Result<u64, i32>);

impl Vulkan {
    fn queue(&self) -> i32 {
        if self.submit() { 0 } else { RENDERER }
    }
}

impl Completion for Vulkan {
    fn destroy(&self, node: Handle) {
        if !node.is_null() {
            // SAFETY: `node` made the node, which the device destroys once.
            let node = unsafe { Box::from_raw(node.cast::<Node>()) };
            if let Some(read) = node.read {
                self.discard_read(read);
            }
        }
    }

    fn begin(&self, node: Handle, _serial: u64) -> bool {
        !node.is_null()
    }

    fn poll(&self, token: Handle) -> i32 {
        // SAFETY: `seal` made the token, which lives until `release`.
        match unsafe { token.cast::<Token>().as_ref() } {
            Some(&Token(Ok(value))) => self.progress(value),
            Some(&Token(Err(failure))) => failure,
            None => INVALID,
        }
    }

    fn release(&self, token: Handle) {
        if !token.is_null() {
            // SAFETY: `seal` made the token, which the device releases once.
            drop(unsafe { Box::from_raw(token.cast::<Token>()) });
        }
    }

    fn node(&self, node: u32, _serial: u64) -> Handle {
        if node > THUFUR_COPY_ENGINE {
            return std::ptr::null_mut();
        }
        let node = Node {
            engine: node,
            last: 0,
            pixels: Vec::new(),
            read: None,
            bytes: 0,
        };
        Box::into_raw(Box::new(node)).cast()
    }

    fn seal(
        &self,
        node: Handle,
        token: &mut Handle,
        wake: Option<Wake>,
        data: *mut c_void,
    ) -> bool {
        if node.is_null() {
            return false;
        }
        let sealed = match self.queue() {
            0 => Ok(self.commands.borrow().submitted()),
            failure => Err(failure),
        };
        *token = Box::into_raw(Box::new(Token(sealed))).cast();
        if let Some(wake) = wake {
            self.wake_at(sealed.unwrap_or(0), wake, data);
        }
        true
    }
}

impl Batch for Vulkan {
    fn begin(&self) -> i32 {
        if self.failed.get() { RENDERER } else { 0 }
    }

    fn finish(&self) -> i32 {
        if self.flush() { 0 } else { RENDERER }
    }
}

impl AsyncBatch for Vulkan {
    fn submit(&self) -> i32 {
        self.queue()
    }

    fn poll(&self) -> i32 {
        if self.builds.waiting() || self.checking() {
            return 1;
        }
        let submitted = self.commands.borrow().submitted();
        match self.progress(submitted) {
            0 if self.failed.get() => RENDERER,
            progress => progress,
        }
    }

    fn pause(&self) -> i32 {
        self.queue()
    }
}

/// Draws record before the call returns, or ask to be called again once
/// their pipelines are built.
impl AsyncOps for Vulkan {
    fn discard(&self) {
        if let Some(read) = self.reading.take().read {
            self.discard_read(read);
        }
    }

    fn poll(&self) -> Status {
        if self.checking() {
            Status::Pending
        } else {
            Status::Done
        }
    }

    fn queued(&self) -> Queue {
        Queue::Empty
    }

    fn shader_define(
        &self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        wake: Wake,
        data: *mut c_void,
    ) -> Status {
        self.define_shader(slot, stage, tokens, Some(Wakeup(wake, data)))
    }

    fn shader_prefetch(&self, stage: u32, tokens: &[u8], wake: Wake, data: *mut c_void) -> Status {
        // Its definition reports a failure.
        match self.checked(stage, tokens, Some(Wakeup(wake, data))) {
            Some(_) => Status::Done,
            None => Status::Pending,
        }
    }

    fn read_begin(
        &self,
        slot: u32,
        face: u32,
        level: u32,
        plan: &transfer::Plan,
        count: u32,
        bytes: usize,
        wake: Wake,
        data: *mut c_void,
    ) -> Status {
        let mut reading = self.reading.borrow_mut();
        let Display { read, pixels } = &mut *reading;
        let more = bytes.saturating_sub(pixels.len());
        if read.is_some() || pixels.try_reserve(more).is_err() {
            return Status::Failed(INVALID);
        }
        pixels.resize(bytes, 0);
        match self.start_read(slot, face, level, slice::from_ref(plan), count, pixels) {
            Ok(started) => {
                let value = started.value;
                *read = Some(started);
                drop(reading);
                self.wake_at(value, wake, data);
                Status::Done
            }
            Err(failure) => Status::Failed(failure),
        }
    }

    fn read_poll(&self) -> (Status, *const u8) {
        let Display { read, pixels } = &mut *self.reading.borrow_mut();
        (self.finish_read(read, pixels), pixels.as_ptr())
    }

    fn draw(&self, draw: &ThufurDraw, _wake: Wake, _data: *mut c_void) -> Option<Status> {
        self.draws(|| self.legacy(draw))
    }
}

impl Recovery for Vulkan {
    fn recover(&self) -> i32 {
        self.flush();
        i32::from(self.failed.replace(false))
    }
}
