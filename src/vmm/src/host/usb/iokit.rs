use super::iousblib::PlugInVtbl;
use objc2_core_foundation::{CFRunLoopSource, CFString, CFType, CFUUID};
use std::{
    ffi::{c_char, c_void},
    ptr::NonNull,
};

pub type IOReturn = i32;
pub type IoObject = u32;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    pub fn IOObjectRelease(object: IoObject) -> IOReturn;
    pub fn IOObjectConformsTo(object: IoObject, class: *const c_char) -> u32;
    pub fn IOIteratorNext(iterator: IoObject) -> IoObject;
    pub fn IORegistryEntryGetChildIterator(
        entry: IoObject,
        plane: *const c_char,
        iterator: *mut IoObject,
    ) -> IOReturn;
    pub fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: &CFString,
        allocator: *const c_void,
        options: u32,
    ) -> Option<NonNull<CFType>>;
    pub fn IOCreatePlugInInterfaceForService(
        service: IoObject,
        plug_in_type: &CFUUID,
        interface_type: &CFUUID,
        interface: *mut *mut *mut PlugInVtbl,
        score: *mut i32,
    ) -> IOReturn;
    pub fn IONotificationPortCreate(main: u32) -> *mut c_void;
    pub fn IONotificationPortGetRunLoopSource(port: *mut c_void) -> *mut CFRunLoopSource;
    pub fn IONotificationPortDestroy(port: *mut c_void);
    pub fn IOServiceAddInterestNotification(
        port: *mut c_void,
        service: IoObject,
        interest: *const c_char,
        callback: unsafe extern "C" fn(*mut c_void, IoObject, u32, *mut c_void),
        refcon: *mut c_void,
        notification: *mut IoObject,
    ) -> IOReturn;
}
