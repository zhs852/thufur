use std::{
    ffi::c_void,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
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
        ERROR_ALREADY_EXISTS, FILETIME, FreeLibrary, GetLastError, SYSTEMTIME, WAIT_OBJECT_0,
    },
    Globalization::{GetDateFormatEx, GetTimeFormatEx},
    System::{
        LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
        Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    },
    UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW,
    },
};
use windows_sys::core::{s, w};

pub fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

pub fn show_error(text: &str) {
    let text = wide(text);
    // SAFETY: The string ends in a nul and outlives the call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            std::ptr::null(),
            MB_OK | MB_ICONERROR,
        )
    };
}

pub fn needs_package() -> bool {
    if package_family().is_some() {
        return false;
    }
    // Windows 10 resolves the DLL but lacks the exports Reactor uses when unpackaged.
    let name = w!("api-ms-win-appmodel-runtime-l1-1-5.dll");
    // SAFETY: The names are terminated and the module stays loaded for both lookups.
    unsafe {
        let module = LoadLibraryExW(name, std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return true;
        }
        let missing = GetProcAddress(module, s!("TryCreatePackageDependency")).is_none()
            || GetProcAddress(module, s!("AddPackageDependency")).is_none();
        FreeLibrary(module);
        missing
    }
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

pub struct Instance(OwnedHandle);

impl Instance {
    /// Nothing when the app runs already, which then shows its window if
    /// `present`.
    pub fn claim(present: bool) -> Result<Option<Self>, String> {
        // SAFETY: The name is terminated and a successful call gives us one handle.
        unsafe {
            let event = CreateEventW(std::ptr::null(), 0, 0, w!("Local\\moe.zhs.Thufur"));
            if event.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let existing = GetLastError() == ERROR_ALREADY_EXISTS;
            let instance = Self(OwnedHandle::from_raw_handle(event));
            if !existing {
                return Ok(Some(instance));
            }
            if present {
                AllowSetForegroundWindow(ASFW_ANY);
                instance.signal();
            }
        }
        Ok(None)
    }

    pub fn signal(&self) {
        // SAFETY: The event is open for the call.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    pub fn wait(&self) -> bool {
        // SAFETY: The event stays open throughout the wait.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), INFINITE) == WAIT_OBJECT_0 }
    }
}

/// Stable path across packaged app versions; `None` when unpackaged.
pub fn execution_alias(name: &str) -> Option<PathBuf> {
    package_family()?;
    let data = known_folder(&FOLDERID_LocalAppData)?;
    Some(data.join(r"Microsoft\WindowsApps").join(name))
}

pub fn app_id() -> Option<String> {
    Some(format!("{}!App", package_family()?))
}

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
