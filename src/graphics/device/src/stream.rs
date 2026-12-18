//! The device's saved state: bytes it writes, or reads back, in order,
//! with the first error kept.
use crate::{
    abi::ThufurStateStream,
    base::{Io, status},
};
use std::{
    ffi::{c_int, c_void},
    slice,
};

enum Direction<'a> {
    Save(&'a mut Vec<u8>),
    Load { input: &'a [u8], at: usize },
}

pub struct Stream<'a> {
    direction: Direction<'a>,
    error: i32,
}

impl<'a> Stream<'a> {
    pub fn save(output: &'a mut Vec<u8>) -> Self {
        Self {
            direction: Direction::Save(output),
            error: 0,
        }
    }

    pub fn load(input: &'a [u8]) -> Self {
        Self {
            direction: Direction::Load { input, at: 0 },
            error: 0,
        }
    }

    pub fn loading(&self) -> bool {
        matches!(self.direction, Direction::Load { .. })
    }

    pub fn remaining(&self) -> usize {
        match self.direction {
            Direction::Load { input, at } => input.len() - at,
            Direction::Save(_) => 0,
        }
    }

    pub fn take(&mut self, bytes: usize) -> Option<&'a [u8]> {
        if self.error != 0 {
            return None;
        }
        match &mut self.direction {
            Direction::Load { input, at } if input.len() - *at >= bytes => {
                let data = &input[*at..*at + bytes];
                *at += bytes;
                Some(data)
            }
            _ => {
                self.error = -libc::EIO;
                None
            }
        }
    }

    pub fn read(&mut self, data: &mut [u8]) {
        if let Some(input) = self.take(data.len()) {
            data.copy_from_slice(input);
        }
    }

    pub fn write(&mut self, data: &[u8]) {
        if self.error != 0 {
            return;
        }
        match &mut self.direction {
            Direction::Save(output) => output.extend_from_slice(data),
            Direction::Load { .. } => self.error = -libc::EIO,
        }
    }

    /// Zero after an error.
    pub fn get(&mut self, bytes: usize) -> u64 {
        self.take(bytes)
            .unwrap_or_default()
            .iter()
            .fold(0, |value, &byte| value << 8 | u64::from(byte))
    }

    pub fn put(&mut self, value: u64, bytes: usize) {
        self.write(&value.to_be_bytes()[8 - bytes..]);
    }

    pub fn get32(&mut self) -> u32 {
        self.get(4) as u32
    }

    pub fn status(&self) -> Io {
        status(self.error)
    }

    /// Fails the stream: what it holds is invalid.
    pub fn invalid(&mut self) {
        if self.error == 0 {
            self.error = -libc::EINVAL;
        }
    }

    /// Lends the stream to a call through the C stream interface, keeping
    /// the first error of the stream, the call's stream or its result.
    pub fn lend(&mut self, call: impl FnOnce(&mut ThufurStateStream) -> c_int) -> Io {
        extern "C" fn read(stream: *mut c_void, data: *mut u8, bytes: usize) -> c_int {
            // SAFETY: The stream `lend` passes, and the caller's buffer.
            let (stream, data) = unsafe {
                (
                    &mut *stream.cast::<Stream>(),
                    slice::from_raw_parts_mut(data, bytes),
                )
            };
            stream.read(data);
            stream.error
        }
        extern "C" fn write(stream: *mut c_void, data: *const u8, bytes: usize) -> c_int {
            // SAFETY: As for `read`.
            let (stream, data) = unsafe {
                (
                    &mut *stream.cast::<Stream>(),
                    slice::from_raw_parts(data, bytes),
                )
            };
            stream.write(data);
            stream.error
        }
        let mut raw = ThufurStateStream {
            opaque: std::ptr::from_mut(self).cast(),
            read: Some(read),
            write: Some(write),
            loading: self.loading(),
            error: self.error,
        };
        let result = call(&mut raw);
        if self.error == 0 {
            self.error = [raw.error, result]
                .into_iter()
                .find(|&error| error != 0)
                .unwrap_or(0);
        }
        self.status()
    }

    /// Saves a field, or loads it in place.
    pub fn field<T: Field + ?Sized>(&mut self, value: &mut T) {
        value.transfer(self);
    }
}

/// A field a state stream saves, and loads in place.
pub trait Field {
    fn transfer(&mut self, f: &mut Stream<'_>);
}

macro_rules! integer_fields {
    ($($kind:ty as $bits:ty),*) => {$(
        impl Field for $kind {
            fn transfer(&mut self, f: &mut Stream<'_>) {
                if f.error != 0 {
                    return;
                }
                if f.loading() {
                    let value = f.get(size_of::<$kind>()) as $bits;
                    if f.error == 0 {
                        *self = value as $kind;
                    }
                } else {
                    f.put((*self as $bits).into(), size_of::<$kind>());
                }
            }
        }
    )*};
}

integer_fields!(u16 as u16, u32 as u32, i32 as u32, u64 as u64);

impl Field for f32 {
    fn transfer(&mut self, f: &mut Stream<'_>) {
        let mut bits = self.to_bits();
        bits.transfer(f);
        *self = f32::from_bits(bits);
    }
}

impl Field for bool {
    fn transfer(&mut self, f: &mut Stream<'_>) {
        if f.error != 0 {
            return;
        }
        if !f.loading() {
            return f.put((*self).into(), 1);
        }
        match f.get(1) {
            _ if f.error != 0 => {}
            encoded @ (0 | 1) => *self = encoded == 1,
            _ => f.invalid(),
        }
    }
}

impl<T: Field> Field for [T] {
    fn transfer(&mut self, f: &mut Stream<'_>) {
        for value in self {
            value.transfer(f);
        }
    }
}

impl<T: Field, const N: usize> Field for [T; N] {
    fn transfer(&mut self, f: &mut Stream<'_>) {
        self.as_mut_slice().transfer(f);
    }
}
