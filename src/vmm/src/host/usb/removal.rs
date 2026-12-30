use super::{
    SUCCESS,
    iokit::{
        IONotificationPortCreate, IONotificationPortDestroy, IONotificationPortGetRunLoopSource,
        IOObjectRelease, IOServiceAddInterestNotification, IoObject,
    },
};
use crate::device::usb::passthrough::Gone;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use std::{ffi::c_void, sync::Mutex};

/// `kIOMessageServiceIsTerminated`.
const TERMINATED: u32 = 0xe000_0010;

type Told = Mutex<Option<Gone>>;

unsafe extern "C" fn interest(refcon: *mut c_void, _: IoObject, message: u32, _: *mut c_void) {
    if message != TERMINATED {
        return;
    }
    // SAFETY: `refcon` is the `Told` the watch holds while its notification
    // lives.
    let told = unsafe { &*refcon.cast::<Told>() };
    let gone = told.lock().unwrap().take();
    if let Some(gone) = gone {
        gone();
    }
}

pub(super) struct Removal {
    port: *mut c_void,
    notification: IoObject,
    told: *mut Told,
}

// SAFETY: the watch is used on the worker's thread alone; the mutex around
// it only moves it there.
unsafe impl Send for Removal {}

impl Removal {
    pub(super) fn start(
        service: IoObject,
        run_loop: &CFRunLoop,
        gone: Gone,
    ) -> Result<Self, String> {
        // SAFETY: a port on the default main port, destroyed with the watch.
        let port = unsafe { IONotificationPortCreate(0) };
        if port.is_null() {
            return Err("cannot watch the device".into());
        }
        let told = Box::into_raw(Box::new(Mutex::new(Some(gone))));
        let mut removal = Self {
            port,
            notification: 0,
            told,
        };
        // SAFETY: the port's source lives as long as the port; `told` lives
        // until the notification is released.
        let status = unsafe {
            let source = IONotificationPortGetRunLoopSource(port);
            run_loop.add_source(source.as_ref(), kCFRunLoopDefaultMode);
            IOServiceAddInterestNotification(
                port,
                service,
                c"IOGeneralInterest".as_ptr(),
                interest,
                told.cast(),
                &mut removal.notification,
            )
        };
        match status {
            SUCCESS => Ok(removal),
            status => Err(format!("cannot watch the device ({status:#x})")),
        }
    }
}

impl Drop for Removal {
    fn drop(&mut self) {
        // SAFETY: the watch's last use: the notification goes first, so its
        // callback no longer runs when `told` is freed.
        unsafe {
            if self.notification != 0 {
                IOObjectRelease(self.notification);
            }
            IONotificationPortDestroy(self.port);
            drop(Box::from_raw(self.told));
        }
    }
}
