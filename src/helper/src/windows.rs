//! Only the process holding the Hyper-V switch port or a lent USB device
//! needs elevation.
use std::io;
use windows_sys::Win32::{
    Foundation::RPC_E_CHANGED_MODE,
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
};

mod adapter;
mod channel;
mod switches;
pub mod usb;

pub use channel::{connect, run, worker};
pub use switches::interfaces;

fn with_com<T>(f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    // SAFETY: An existing apartment belongs to the caller. Only balance our own initialization.
    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if hr < 0 && hr != RPC_E_CHANGED_MODE {
        return Err(io::Error::from_raw_os_error(hr));
    }
    let result = f();
    if hr >= 0 {
        // SAFETY: The closure's COM objects have dropped on this thread.
        unsafe { CoUninitialize() };
    }
    result
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
