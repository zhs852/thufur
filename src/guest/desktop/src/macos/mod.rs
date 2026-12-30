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

/// Catches panics in system callbacks where unwinding would abort the app.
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

pub(crate) fn attributes(path: &Path) -> io::Result<File> {
    File::open(path)
}

pub(crate) fn received(path: &Path) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let value = format!("0081;{now:08x};Thufur;");
    let path = CString::new(path.as_os_str().as_bytes())?;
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
