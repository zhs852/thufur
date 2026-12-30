use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSString};
use std::{
    ffi::{CStr, c_char, c_void},
    path::PathBuf,
};

type Callback = unsafe extern "C" fn(
    stream: *const c_void,
    info: *mut c_void,
    count: usize,
    paths: *const *const c_char,
    flags: *const u32,
    ids: *const u64,
);

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    describe: *const c_void,
}

const SINCE_NOW: u64 = u64::MAX;
/// Coalesces bursts, such as a copy of many files, into one report.
const LATENCY: f64 = 0.3;
const NO_DEFER: u32 = 0x2;
const WATCH_ROOT: u32 = 0x4;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: Callback,
        context: *const Context,
        paths: *const c_void,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> *mut c_void;
    fn FSEventStreamSetDispatchQueue(stream: *mut c_void, queue: *mut c_void);
    fn FSEventStreamStart(stream: *mut c_void) -> bool;
    fn FSEventStreamStop(stream: *mut c_void);
    fn FSEventStreamInvalidate(stream: *mut c_void);
    fn FSEventStreamRelease(stream: *mut c_void);
    fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
}

type Report = Box<dyn Fn(Vec<PathBuf>) + Send + Sync>;

pub(crate) struct Watch {
    stream: *mut c_void,
}

/// Frees a stream's report once FSEvents lets go of the stream, after any
/// report still queued.
unsafe extern "C" fn release(info: *const c_void) {
    // SAFETY: The report `start` leaked for this stream.
    drop(unsafe { Box::from_raw(info.cast_mut().cast::<Report>()) });
}

// SAFETY: The stream is only started and stopped through this handle, and
// FSEvents calls back on its own queue.
unsafe impl Send for Watch {}
// SAFETY: As above; the handle has no methods that touch the stream.
unsafe impl Sync for Watch {}

unsafe extern "C" fn changed(
    _stream: *const c_void,
    info: *mut c_void,
    count: usize,
    paths: *const *const c_char,
    _flags: *const u32,
    _ids: *const u64,
) {
    // SAFETY: FSEvents passes `count` terminated paths and the context's
    // report, which outlives the stream.
    let (report, paths) = unsafe {
        let report = &*info.cast::<Report>();
        let paths = std::slice::from_raw_parts(paths, count);
        let paths = paths
            .iter()
            .map(|path| PathBuf::from(CStr::from_ptr(*path).to_string_lossy().into_owned()))
            .collect();
        (report, paths)
    };
    super::contained((), || report(paths));
}

impl Watch {
    pub(crate) fn start(paths: &[PathBuf], report: Report) -> Option<Self> {
        let names: Vec<Retained<NSString>> = paths
            .iter()
            .map(|path| NSString::from_str(&path.to_string_lossy()))
            .collect();
        let names = NSArray::from_retained_slice(&names);
        let report = Box::into_raw(Box::new(report));
        let context = Context {
            version: 0,
            info: report.cast(),
            retain: std::ptr::null(),
            release: Some(release),
            describe: std::ptr::null(),
        };
        // SAFETY: An array of strings, which CFArray bridges, a context the
        // stream copies, and a queue of its own; the report lives until the
        // stream is released.
        unsafe {
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                changed,
                &context,
                Retained::as_ptr(&names).cast(),
                SINCE_NOW,
                LATENCY,
                NO_DEFER | WATCH_ROOT,
            );
            if stream.is_null() {
                drop(Box::from_raw(report));
                return None;
            }
            // The stream owns the report from here on.
            let queue = dispatch_queue_create(c"thufur.sharing".as_ptr(), std::ptr::null());
            FSEventStreamSetDispatchQueue(stream, queue);
            if !FSEventStreamStart(stream) {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                return None;
            }
            Some(Self { stream })
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: The stream this handle started; its release frees the
        // report.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
        }
    }
}
