use std::{
    ffi::c_void,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
};
use thufur_platform::{package_family, plain_path};
use windows::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    },
    core::GUID,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, FILETIME, GetLastError, SYSTEMTIME, WAIT_OBJECT_0,
    },
    Globalization::{GetDateFormatEx, GetTimeFormatEx},
    System::{
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
        Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    },
    UI::{
        Shell::SetCurrentProcessExplicitAppUserModelID,
        WindowsAndMessaging::{
            ASFW_ANY, AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW,
        },
    },
};

pub fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

pub fn message_box(title: &str, text: &str) {
    let (title, text) = (wide(title), wide(text));
    // SAFETY: Both strings end in a nul and outlive the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}

pub fn show_in_explorer(path: &Path) {
    let mut command = std::process::Command::new("explorer.exe");
    command.raw_arg(format!("/select,\"{}\"", plain_path(path).display()));
    let _ = command.spawn();
}

pub fn known_folder(id: &GUID) -> Option<PathBuf> {
    // SAFETY: Windows allocates the path, which is read once and freed.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let folder = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const c_void));
        folder
    }
}

/// The app's hold on being the only one in this session.
pub struct Instance(*mut c_void);

impl Instance {
    /// Nothing when the app runs already, which then shows its window if
    /// `present`.
    pub fn claim(present: bool) -> Option<Self> {
        let name = wide("Local\\moe.zhs.Thufur");
        // SAFETY: The name ends in a nul and outlives the call, and only
        // this thread reads its last error.
        unsafe {
            let event = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
            if GetLastError() != ERROR_ALREADY_EXISTS {
                return Some(Self(event));
            }
            if present {
                AllowSetForegroundWindow(ASFW_ANY);
                SetEvent(event);
            }
            CloseHandle(event);
        }
        None
    }

    /// Calls `present` for each later start of the app. The event stays
    /// until the process ends.
    pub fn watch(self, present: impl Fn() + Send + 'static) {
        let event = self.0 as usize;
        std::thread::spawn(move || {
            // SAFETY: The event is never closed.
            while unsafe { WaitForSingleObject(event as *mut c_void, INFINITE) } == WAIT_OBJECT_0 {
                present();
            }
        });
    }
}

/// Where a packaged app's command `name` keeps its path from version to
/// version; nothing when the app is not packaged.
pub fn execution_alias(name: &str) -> Option<PathBuf> {
    package_family()?;
    let data = known_folder(&FOLDERID_LocalAppData)?;
    Some(data.join(r"Microsoft\WindowsApps").join(name))
}

/// The packaged app's identity, which `thufur-mcp` replaces with its own
/// when it starts the app.
pub fn app_id() -> Option<String> {
    Some(format!("{}!App", package_family()?))
}

/// Groups the app's windows under its own icon.
pub fn claim_identity() {
    if let Some(id) = app_id() {
        // SAFETY: The name ends in a nul and outlives the call.
        unsafe { SetCurrentProcessExplicitAppUserModelID(wide(&id).as_ptr()) };
    }
}

/// `milliseconds` since 1970 as the user writes a date and time.
pub fn local_time(milliseconds: f64) -> Option<String> {
    const EPOCH: u64 = 11_644_473_600_000;
    let ticks = (milliseconds as u64 + EPOCH) * 10_000;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    let (mut date, mut time) = ([0u16; 80], [0u16; 80]);
    // SAFETY: Every buffer is live and of the length given.
    let lengths = unsafe {
        if FileTimeToSystemTime(&file, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return None;
        }
        let null = std::ptr::null();
        (
            GetDateFormatEx(null, 0, &local, null, date.as_mut_ptr(), 80, null),
            GetTimeFormatEx(null, 0, &local, null, time.as_mut_ptr(), 80),
        )
    };
    let text = |buffer: &[u16], length: i32| {
        String::from_utf16_lossy(&buffer[..usize::try_from(length - 1).unwrap_or_default()])
    };
    Some(format!(
        "{} {}",
        text(&date, lengths.0),
        text(&time, lengths.1)
    ))
}
