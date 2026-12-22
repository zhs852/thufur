//! The Mac: the general pasteboard, file promises for drags leaving the
//! machine's view, the quarantine on what arrives from a guest, and FSEvents
//! on the shared items.
//!
//! Another host adds a module beside this one with the same items: the
//! pasteboard's `TYPES`, `change_count`, `types`, `read` and `offer`, a
//! `received` mark for arriving files, a `watch::Watch` on shared items,
//! and its own way to start a drag out of the view through
//! [`crate::guest_items`] and [`crate::write_guest_item`].
pub(crate) mod now_playing;
pub(crate) mod pasteboard;
mod promise;
pub(crate) mod watch;

use std::{
    ffi::{CString, c_char, c_int, c_void},
    fs::File,
    io,
    os::unix::ffi::OsStrExt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Runs `work` on guest-driven data in a callback from the system, where a
/// panic would end the app, giving `fallback` instead. A panic within the
/// session has already ended its connection.
fn contained<R>(fallback: R, work: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or(fallback)
}

unsafe extern "C" {
    fn setxattr(
        path: *const c_char,
        name: *const c_char,
        value: *const c_void,
        size: usize,
        position: u32,
        options: c_int,
    ) -> c_int;
}

/// Opens a file or folder to change its attributes.
pub(crate) fn attributes(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Marks a file or folder that arrived from a guest with macOS's
/// quarantine, as a download is.
pub(crate) fn received(path: &Path) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let value = format!("0081;{now:08x};Thufur;");
    let path = CString::new(path.as_os_str().as_bytes())?;
    /// Leaves a link at the path unfollowed.
    const XATTR_NOFOLLOW: c_int = 1;
    // SAFETY: Terminated strings and a value of the given length.
    let result = unsafe {
        setxattr(
            path.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            XATTR_NOFOLLOW,
        )
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}
