//! macOS 27+ USB passthrough via AccessoryAccess (`IOUSBHostDevice` for the
//! default pipe and configuration) and legacy IOUSBLib for interfaces
//! (permitted by the app sandbox's USB entitlement).
mod accessory;
mod iokit;
mod iousblib;
mod removal;
mod worker;

pub use accessory::Accessory;

use crate::device::usb::passthrough::Failure;
use iokit::IOReturn;

const SUCCESS: IOReturn = 0;
const NO_DEVICE: IOReturn = 0xe000_02c0_u32 as i32;
const NOT_READY: IOReturn = 0xe000_02d8_u32 as i32;
const NOT_ATTACHED: IOReturn = 0xe000_02d9_u32 as i32;
const UNDERRUN: IOReturn = 0xe000_02e7_u32 as i32;
const PIPE_STALLED: IOReturn = 0xe000_404f_u32 as i32;

fn failure(status: IOReturn) -> Failure {
    match status {
        PIPE_STALLED => Failure::Stall,
        NO_DEVICE | NOT_ATTACHED => Failure::Gone,
        _ => Failure::Error,
    }
}
