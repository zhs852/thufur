mod input;

use super::{RATE, Ring};
use crate::{Error, Result};
pub use input::Input;
use std::{ffi::c_void, ptr, sync::Arc};

#[repr(C)]
struct StreamDescription {
    sample_rate: f64,
    format: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

impl StreamDescription {
    const HOST: Self = Self {
        sample_rate: RATE as f64,
        format: u32::from_be_bytes(*b"lpcm"),
        format_flags: 1 | 8,
        bytes_per_packet: 8,
        frames_per_packet: 1,
        bytes_per_frame: 8,
        channels: 2,
        bits: 32,
        reserved: 0,
    };
}

fn check(call: &'static str, code: i32) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::Config(format!("{call} failed with {code}")))
    }
}

#[repr(C)]
struct ComponentDescription {
    kind: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    flags_mask: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [Buffer; 1],
}

type Render = extern "C" fn(*mut c_void, *mut u32, *const c_void, u32, u32, *mut BufferList) -> i32;

#[repr(C)]
struct RenderCallback {
    render: Render,
    context: *mut c_void,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(
        after: *mut c_void,
        description: *const ComponentDescription,
    ) -> *mut c_void;
    fn AudioComponentInstanceNew(component: *mut c_void, unit: *mut *mut c_void) -> i32;
    fn AudioComponentInstanceDispose(unit: *mut c_void) -> i32;
    fn AudioUnitSetProperty(
        unit: *mut c_void,
        property: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> i32;
    fn AudioUnitInitialize(unit: *mut c_void) -> i32;
    fn AudioUnitUninitialize(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStart(unit: *mut c_void) -> i32;
    fn AudioOutputUnitStop(unit: *mut c_void) -> i32;
}

const fn code(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

const STREAM_FORMAT: u32 = 8;
const SET_RENDER_CALLBACK: u32 = 23;
const SCOPE_INPUT: u32 = 1;

extern "C" fn render(
    context: *mut c_void,
    _flags: *mut u32,
    _time: *const c_void,
    _bus: u32,
    frames: u32,
    buffers: *mut BufferList,
) -> i32 {
    // SAFETY: The context is the output's boxed rings, which outlive the
    // unit, and the unit hands over one interleaved buffer of `frames`
    // stereo float frames in the format set on it.
    let (rings, output) = unsafe {
        let rings = &*context.cast::<Vec<Arc<Ring>>>();
        let buffer = &(*buffers).buffers[0];
        let len = (frames as usize).min(buffer.size as usize / 8);
        (
            rings,
            std::slice::from_raw_parts_mut(buffer.data.cast::<[f32; 2]>(), len),
        )
    };
    output.fill([0.0; 2]);
    for ring in rings {
        ring.mix(output);
    }
    0
}

pub struct Output {
    unit: *mut c_void,
    #[expect(
        clippy::box_collection,
        reason = "the callback holds the vector's address"
    )]
    _rings: Box<Vec<Arc<Ring>>>,
}

impl super::Output for Output {
    fn start(rings: Vec<Arc<Ring>>) -> Result<Self> {
        let description = ComponentDescription {
            kind: code(b"auou"),
            subtype: code(b"def "),
            manufacturer: code(b"appl"),
            flags: 0,
            flags_mask: 0,
        };
        // SAFETY: The description is a live local.
        let component = unsafe { AudioComponentFindNext(ptr::null_mut(), &description) };
        if component.is_null() {
            return Err(Error::Config("no default audio output".into()));
        }
        let mut unit = ptr::null_mut();
        // SAFETY: The component came from the lookup and the output is a
        // live local.
        check("AudioComponentInstanceNew", unsafe {
            AudioComponentInstanceNew(component, &mut unit)
        })?;
        let mut output = Self {
            unit,
            _rings: Box::new(rings),
        };
        let callback = RenderCallback {
            render,
            context: ptr::from_mut(&mut *output._rings).cast(),
        };
        // SAFETY: The unit is live, each property gets a live value of its
        // documented type, and the callback's context lives in the output.
        unsafe {
            check(
                "AudioUnitSetProperty",
                AudioUnitSetProperty(
                    unit,
                    STREAM_FORMAT,
                    SCOPE_INPUT,
                    0,
                    ptr::from_ref(&StreamDescription::HOST).cast(),
                    size_of::<StreamDescription>() as u32,
                ),
            )?;
            check(
                "AudioUnitSetProperty",
                AudioUnitSetProperty(
                    unit,
                    SET_RENDER_CALLBACK,
                    SCOPE_INPUT,
                    0,
                    ptr::from_ref(&callback).cast(),
                    size_of::<RenderCallback>() as u32,
                ),
            )?;
            check("AudioUnitInitialize", AudioUnitInitialize(unit))?;
            check("AudioOutputUnitStart", AudioOutputUnitStart(unit))?;
        }
        Ok(output)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: The unit is live and stops calling back before it goes.
        unsafe {
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}
