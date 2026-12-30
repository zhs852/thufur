use block2::RcBlock;
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, CFType, kCFRunLoopDefaultMode,
};
use std::{
    ffi::c_void,
    ptr,
    sync::{Mutex, mpsc},
    thread,
};

pub(super) struct Worker(CFRetained<CFRunLoop>);

// SAFETY: a run loop takes blocks, wake-ups and stops from any thread.
unsafe impl Send for Worker {}
// SAFETY: as above.
unsafe impl Sync for Worker {}

unsafe extern "C-unwind" fn nothing(_: *mut c_void) {}

impl Worker {
    pub(super) fn start() -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("usb".into())
            .spawn(move || {
                let run_loop = CFRunLoop::current().expect("a thread has a run loop");
                // A source that never fires keeps the loop running while no
                // interface is open.
                let mut context = CFRunLoopSourceContext {
                    version: 0,
                    info: ptr::null_mut(),
                    retain: None,
                    release: None,
                    copyDescription: None,
                    equal: None,
                    hash: None,
                    schedule: None,
                    cancel: None,
                    perform: Some(nothing),
                };
                // SAFETY: the context outlives the call, which copies it.
                let source = unsafe { CFRunLoopSource::new(None, 0, &mut context) };
                // SAFETY: the default mode is a constant of CoreFoundation's.
                run_loop.add_source(source.as_deref(), unsafe { kCFRunLoopDefaultMode });
                let _ = sender.send(Worker(run_loop));
                CFRunLoop::run();
            })
            .map_err(|e| e.to_string())?;
        receiver.recv().map_err(|e| e.to_string())
    }

    pub(super) fn run_loop(&self) -> &CFRunLoop {
        &self.0
    }

    pub(super) fn stop(&self) {
        self.0.stop();
    }

    pub(super) fn run(&self, job: impl FnOnce() + Send + 'static) {
        let job = Mutex::new(Some(job));
        let block = RcBlock::new(move || {
            if let Some(job) = job.lock().unwrap().take() {
                job();
            }
        });
        // SAFETY: the default mode is a constant of CoreFoundation's, and
        // the block is copied by the run loop.
        unsafe {
            let mode: Option<&CFType> = kCFRunLoopDefaultMode.map(|mode| mode.as_ref());
            self.0.perform_block(mode, Some(&block));
        }
        self.0.wake_up();
    }
}
