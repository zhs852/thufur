use std::{
    mem::MaybeUninit,
    time::{SystemTime, UNIX_EPOCH},
};

pub fn utc_offset() -> i64 {
    local_time().map_or(0, |time| time.tm_gmtoff)
}

pub fn local_time() -> Option<libc::tm> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs()
        .try_into()
        .ok()?;
    let mut local = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: Both pointers are live; localtime_r fills `local` unless it
    // returns null.
    if unsafe { libc::localtime_r(&now, local.as_mut_ptr()) }.is_null() {
        return None;
    }
    // SAFETY: localtime_r succeeded, so `local` is initialized.
    Some(unsafe { local.assume_init() })
}
