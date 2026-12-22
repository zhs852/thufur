//! Linux: ALSA's default device through libasound, which the system routes
//! to PipeWire, PulseAudio or a sound card. libasound is loaded when a
//! stream first opens, so a host without it runs its guests silent instead
//! of failing to start them. Each stream is a thread that writes or reads
//! 10 ms periods of 48 kHz stereo float, blocking on the device, and looks
//! for its stop between periods.
use super::{RATE, Ring};
use crate::{
    Error, Result,
    report::{self, Source},
};
use std::{
    ffi::{CStr, c_char, c_int, c_long, c_uint, c_ulong, c_void},
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type Pcm = *mut c_void;

const PLAYBACK: c_int = 0;
const CAPTURE: c_int = 1;
const FORMAT_FLOAT_LE: c_int = 14;
const ACCESS_RW_INTERLEAVED: c_int = 3;
const PERIOD: usize = RATE as usize / 100;
/// The device's buffer in microseconds, four periods, as long as the rings'
/// prebuffer and more.
const LATENCY: c_uint = 40_000;
const REOPEN: Duration = Duration::from_secs(1);

struct Library {
    open: unsafe extern "C" fn(*mut Pcm, *const c_char, c_int, c_int) -> c_int,
    set_params: unsafe extern "C" fn(Pcm, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int,
    writei: unsafe extern "C" fn(Pcm, *const c_void, c_ulong) -> c_long,
    readi: unsafe extern "C" fn(Pcm, *mut c_void, c_ulong) -> c_long,
    recover: unsafe extern "C" fn(Pcm, c_int, c_int) -> c_int,
    close: unsafe extern "C" fn(Pcm) -> c_int,
    strerror: unsafe extern "C" fn(c_int) -> *const c_char,
}

impl Library {
    fn get() -> Result<&'static Self> {
        static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
        (LIBRARY.get_or_init(Self::load).as_ref())
            .ok_or_else(|| Error::Config("libasound.so.2 is not installed".into()))
    }

    fn load() -> Option<Self> {
        /// # Safety
        /// `name` must be a function of type `T` in `library`.
        unsafe fn symbol<T: Copy>(library: *mut c_void, name: &CStr) -> Option<T> {
            const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
            // SAFETY: dlsym only reads the library's symbol table.
            let address = unsafe { libc::dlsym(library, name.as_ptr()) };
            // SAFETY: the caller names a function of type `T`, a function
            // pointer as wide as the address.
            (!address.is_null()).then(|| unsafe { std::mem::transmute_copy(&address) })
        }
        // SAFETY: loading libasound runs only its own initializers; it stays
        // loaded for the process.
        let library = unsafe { libc::dlopen(c"libasound.so.2".as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return None;
        }
        // SAFETY: each type is the function's in alsa-lib's pcm.h.
        unsafe {
            Some(Self {
                open: symbol(library, c"snd_pcm_open")?,
                set_params: symbol(library, c"snd_pcm_set_params")?,
                writei: symbol(library, c"snd_pcm_writei")?,
                readi: symbol(library, c"snd_pcm_readi")?,
                recover: symbol(library, c"snd_pcm_recover")?,
                close: symbol(library, c"snd_pcm_close")?,
                strerror: symbol(library, c"snd_strerror")?,
            })
        }
    }

    fn check(&self, call: &str, code: c_int) -> Result<()> {
        if code >= 0 {
            return Ok(());
        }
        // SAFETY: snd_strerror gives a static string for any code.
        let text = unsafe { CStr::from_ptr((self.strerror)(code)) };
        Err(Error::Config(format!("{call}: {}", text.to_string_lossy())))
    }
}

/// An open PCM on the default device, closed when dropped.
struct Device {
    pcm: Pcm,
    library: &'static Library,
}

// SAFETY: a PCM may move between threads; only its stream's thread uses it.
unsafe impl Send for Device {}

impl Device {
    fn open(stream: c_int) -> Result<Self> {
        let library = Library::get()?;
        let mut pcm = ptr::null_mut();
        // SAFETY: the name is a C string and the handle a live local.
        let code = unsafe { (library.open)(&mut pcm, c"default".as_ptr(), stream, 0) };
        library.check("snd_pcm_open", code)?;
        let device = Self { pcm, library };
        // SAFETY: the PCM is open.
        let code = unsafe {
            (library.set_params)(
                pcm,
                FORMAT_FLOAT_LE,
                ACCESS_RW_INTERLEAVED,
                2,
                RATE,
                1,
                LATENCY,
            )
        };
        library.check("snd_pcm_set_params", code)?;
        Ok(device)
    }

    /// Writes `frames` and returns how many went, or recovers from an
    /// underrun or a suspend, which writes none; `None` once the stream
    /// cannot go on.
    fn write(&self, frames: &[[f32; 2]]) -> Option<usize> {
        // SAFETY: the PCM is open and the frames are live and interleaved
        // stereo float, its format.
        let written =
            unsafe { (self.library.writei)(self.pcm, frames.as_ptr().cast(), frames.len() as _) };
        self.done(written)
    }

    /// Reads into `frames` as `write` writes.
    fn read(&self, frames: &mut [[f32; 2]]) -> Option<usize> {
        // SAFETY: as in `write`, with room for the frames.
        let read = unsafe {
            (self.library.readi)(self.pcm, frames.as_mut_ptr().cast(), frames.len() as _)
        };
        self.done(read)
    }

    fn done(&self, frames: c_long) -> Option<usize> {
        if frames >= 0 {
            return Some(frames as usize);
        }
        // SAFETY: the PCM is open; recovery restarts it in place.
        let code = unsafe { (self.library.recover)(self.pcm, frames as c_int, 1) };
        match self.library.check("snd_pcm_recover", code) {
            Ok(()) => Some(0),
            Err(error) => {
                report::warning(Source::Vmm, format!("The host's audio stopped: {error}"));
                None
            }
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the PCM is open, and nothing uses it after.
        unsafe { (self.library.close)(self.pcm) };
    }
}

/// A stream's thread, stopped and joined when dropped. A device that fails
/// later, as when the sound server restarts, is opened again once it can be.
struct Stream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stream {
    fn spawn(
        name: &str,
        stream: c_int,
        mut period: impl FnMut(&Device) -> Option<()> + Send + 'static,
    ) -> Result<Self> {
        let mut device = Some(Device::open(stream)?);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    match &device {
                        Some(open) if period(open).is_some() => {}
                        Some(_) => device = None,
                        None => {
                            thread::park_timeout(REOPEN);
                            device = Device::open(stream).ok();
                        }
                    }
                }
            })
            .map_err(|error| Error::Config(format!("no audio thread: {error}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Plays the rings, mixed, on the default device until dropped.
pub struct Output {
    _stream: Stream,
}

impl super::Output for Output {
    fn start(rings: Vec<Arc<Ring>>) -> Result<Self> {
        let mut frames = vec![[0.0; 2]; PERIOD];
        Stream::spawn("audio-out", PLAYBACK, move |device| {
            frames.fill([0.0; 2]);
            for ring in &rings {
                ring.mix(&mut frames);
            }
            let mut written = 0;
            while written < frames.len() {
                written += device.write(&frames[written..])?;
            }
            Some(())
        })
        .map(|stream| Self { _stream: stream })
    }
}

/// Records the default device into the ring until dropped.
pub struct Input {
    _stream: Stream,
}

impl super::Input for Input {
    fn start(ring: Arc<Ring>) -> Result<Self> {
        let mut frames = vec![[0.0; 2]; PERIOD];
        Stream::spawn("audio-in", CAPTURE, move |device| {
            let read = device.read(&mut frames)?;
            for &frame in &frames[..read] {
                ring.push(frame);
            }
            Some(())
        })
        .map(|stream| Self { _stream: stream })
    }
}
