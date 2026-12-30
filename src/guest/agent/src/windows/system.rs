use crate::text::Text;
use std::{
    ffi::{CStr, c_void},
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LocalFree, WPARAM},
    Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME},
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY,
        TOKEN_USER, TokenElevation, TokenUser,
    },
    System::{
        LibraryLoader::{GetModuleHandleW, GetProcAddress},
        Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_NOTIFY, KEY_READ, REG_DWORD,
            REG_NOTIFY_CHANGE_LAST_SET, REG_NOTIFY_CHANGE_NAME, REG_SZ, RRF_RT_REG_DWORD,
            RRF_RT_REG_MULTI_SZ, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegCloseKey, RegDeleteKeyW,
            RegDeleteTreeW, RegEnumKeyExW, RegGetValueW, RegNotifyChangeKeyValue, RegOpenKeyExW,
            RegSetKeyValueW,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, TerminateProcess,
            WaitForSingleObject,
        },
    },
    UI::{
        Controls::{
            LIM_LARGE, LIM_SMALL, LoadIconMetric, TASKDIALOG_BUTTON,
            TASKDIALOG_COMMON_BUTTON_FLAGS, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG,
            TD_ERROR_ICON, TD_INFORMATION_ICON, TDCBF_CANCEL_BUTTON, TDCBF_OK_BUTTON,
            TDF_ALLOW_DIALOG_CANCELLATION, TDF_ENABLE_HYPERLINKS,
            TDM_SET_BUTTON_ELEVATION_REQUIRED_STATE, TDN_CREATED, TDN_HYPERLINK_CLICKED,
            TaskDialogIndirect,
        },
        Shell::ShellExecuteW,
        WindowsAndMessaging::{
            HWND_TOPMOST, ICON_BIG, ICON_SMALL, IDOK, SW_SHOWNORMAL, SWP_NOMOVE, SWP_NOSIZE,
            SendMessageW, SetForegroundWindow, SetWindowPos, WM_SETICON,
        },
    },
};
use windows_sys::core::{HRESULT, PCWSTR};

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Takes a handle from a call that fails with null or INVALID_HANDLE_VALUE.
///
/// # Safety
///
/// Unless it is one of those failures, `handle` is open and nothing else
/// owns it.
pub unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    match handle.is_null() || handle == INVALID_HANDLE_VALUE {
        true => Err(io::Error::last_os_error()),
        // SAFETY: The caller hands over an open handle.
        false => Ok(unsafe { OwnedHandle::from_raw_handle(handle) }),
    }
}

pub fn check(result: i32) -> io::Result<()> {
    match result {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// `function` of `library`, a system DLL the process links, where this
/// Windows has it. What later Windows added is looked up, not linked, so
/// that the agent loads on the Windows before.
///
/// # Safety
///
/// `F` is the function's pointer type.
pub unsafe fn procedure<F: Copy>(library: &str, function: &CStr) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: A terminated name; the module stays loaded, as the process links it.
    let module = unsafe { GetModuleHandleW(wide(library).as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: A terminated name in a loaded module.
    let address = unsafe { GetProcAddress(module, function.as_ptr().cast()) }?;
    // SAFETY: The caller names the function's type, a pointer as the address is.
    Some(unsafe { std::mem::transmute_copy(&address) })
}

fn process_token() -> Option<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: The current process's pseudo-handle and an out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    // SAFETY: The call opened the token for this process alone.
    Some(unsafe { OwnedHandle::from_raw_handle(token) })
}

pub fn user_sid() -> Option<String> {
    let token = process_token()?;
    let mut length = 0;
    // SAFETY: A size query with no buffer, which fails as it names the size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut length) };
    // Whole words, so the structure at its start is aligned.
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    // SAFETY: A buffer of the size the query named.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast::<c_void>(),
            length,
            &mut length,
        )
    };
    if read == 0 {
        return None;
    }
    // SAFETY: The call wrote a TOKEN_USER at the buffer's start, whose SID
    // lies in the same buffer.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = null_mut();
    // SAFETY: A valid SID and an out pointer for the string the call
    // allocates.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    // SAFETY: The call returned a terminated string, read up to its end and
    // then freed once.
    unsafe {
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Some(sid)
    }
}

pub fn elevated() -> bool {
    let Some(token) = process_token() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut length = 0;
    // SAFETY: The buffer is the structure the class names, with its size.
    let read = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&raw mut elevation).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut length,
        )
    };
    read != 0 && elevation.TokenIsElevated != 0
}

pub enum Value<'a> {
    Text(&'a str),
    Number(u32),
}

pub fn set(key: &str, name: &str, value: Value) -> io::Result<()> {
    set_in(HKEY_LOCAL_MACHINE, key, name, value)
}

fn set_in(root: HKEY, key: &str, name: &str, value: Value) -> io::Result<()> {
    let (kind, data): (u32, Vec<u8>) = match value {
        Value::Text(text) => (REG_SZ, bytes(&wide(text))),
        Value::Number(number) => (REG_DWORD, number.to_le_bytes().to_vec()),
    };
    let (key, name) = (wide(key), wide(name));
    // SAFETY: Terminated strings and a buffer of the stated size.
    let status = unsafe {
        RegSetKeyValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            kind,
            data.as_ptr().cast(),
            data.len() as u32,
        )
    };
    result(status)
}

fn bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

fn result(status: u32) -> io::Result<()> {
    match status {
        ERROR_SUCCESS => Ok(()),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

pub fn get(key: &str, name: &str) -> Option<Vec<String>> {
    get_in(HKEY_LOCAL_MACHINE, key, name)
}

pub fn get_user(key: &str, name: &str) -> Option<Vec<String>> {
    get_in(HKEY_CURRENT_USER, key, name)
}

fn get_in(root: HKEY, key: &str, name: &str) -> Option<Vec<String>> {
    let (key, name) = (wide(key), wide(name));
    // The image's Setup is x86, and reads what the native agent wrote.
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_MULTI_SZ | RRF_SUBKEY_WOW6464KEY;
    let mut size = 0u32;
    // SAFETY: A size query with no buffer.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            flags,
            null_mut(),
            null_mut(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut units = vec![0u16; size as usize / 2 + 1];
    let mut size = (units.len() * 2) as u32;
    // SAFETY: A buffer of the size given.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            flags,
            null_mut(),
            units.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    units.truncate(size as usize / 2);
    Some(
        units
            .split(|&unit| unit == 0)
            .filter(|item| !item.is_empty())
            .map(String::from_utf16_lossy)
            .collect(),
    )
}

pub fn delete(key: &str) -> io::Result<()> {
    let key = wide(key);
    // SAFETY: A terminated key name.
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, key.as_ptr()) } {
        2 => Ok(()),
        status => result(status),
    }
}

pub fn delete_empty(key: &str) {
    let key = wide(key);
    // SAFETY: A terminated key name; a key with subkeys is refused.
    unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, key.as_ptr()) };
}

pub fn number(key: &str, name: &str) -> Option<u32> {
    number_in(HKEY_LOCAL_MACHINE, key, name)
}

fn number_in(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let (key, name) = (wide(key), wide(name));
    let mut number = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: Terminated strings and a buffer of the size given.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            null_mut(),
            (&raw mut number).cast(),
            &mut size,
        )
    };
    (status == ERROR_SUCCESS).then_some(number)
}

pub struct UserKey(HKEY);

impl UserKey {
    pub fn open(key: &str) -> Option<Self> {
        let key = wide(key);
        let mut handle = null_mut();
        // SAFETY: A terminated key name; the handle is closed on drop.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                0,
                KEY_READ | KEY_NOTIFY,
                &mut handle,
            )
        };
        (status == ERROR_SUCCESS).then_some(Self(handle))
    }

    pub fn subkeys(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut name = [0u16; 256];
        for index in 0.. {
            let mut length = name.len() as u32;
            // SAFETY: A buffer of its length; the rest is not asked for.
            let status = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut length,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&name[..length as usize]));
        }
        names
    }

    pub fn text(&self, key: &str, name: &str) -> Option<String> {
        get_in(self.0, key, name)?.into_iter().next()
    }

    pub fn number(&self, key: &str, name: &str) -> Option<u32> {
        number_in(self.0, key, name)
    }

    pub fn notify(&self, event: &OwnedHandle) -> bool {
        // SAFETY: The key and an event that outlive the request, which the
        // key's closing cancels.
        let status = unsafe {
            RegNotifyChangeKeyValue(
                self.0,
                1,
                REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                event.as_raw_handle(),
                1,
            )
        };
        status == ERROR_SUCCESS
    }
}

impl Drop for UserKey {
    fn drop(&mut self) {
        // SAFETY: The key this owns.
        unsafe { RegCloseKey(self.0) };
    }
}

/// An event that resets as a wait sees it.
pub fn event() -> Option<OwnedHandle> {
    // SAFETY: An unnamed event this owns from here.
    let event = unsafe { CreateEventW(null_mut(), 0, 0, null_mut()) };
    // SAFETY: The handle just made.
    (!event.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(event) })
}

pub fn ended(process: &OwnedHandle) {
    // SAFETY: A process handle the caller owns.
    unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) };
}

pub fn terminate(process: &OwnedHandle) {
    // SAFETY: The borrowed handle stays open through the call.
    unsafe { TerminateProcess(process.as_raw_handle(), 1) };
}

pub fn languages() -> Vec<String> {
    let (mut count, mut length) = (0u32, 0u32);
    // SAFETY: A size query with no buffer.
    let sized = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, null_mut(), &mut length)
    };
    if sized == 0 || length == 0 {
        return Vec::new();
    }
    let mut units = vec![0u16; length as usize];
    // SAFETY: A buffer of the length given.
    let read = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            units.as_mut_ptr(),
            &mut length,
        )
    };
    if read == 0 {
        return Vec::new();
    }
    units
        .split(|&unit| unit == 0)
        .filter(|tag| !tag.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Windows 11 keeps "Windows 10" in `ProductName`, so build >= 22000 tells them apart.
pub fn product() -> String {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let value = |name| get(key, name).and_then(|values| values.into_iter().next());
    let mut name = value("ProductName").unwrap_or_else(|| "Windows".into());
    if build() >= 22000
        && let Some(edition) = name.strip_prefix("Windows 10")
    {
        name = format!("Windows 11{edition}");
    }
    match value("DisplayVersion") {
        Some(version) => format!("{name} {version}"),
        None => name,
    }
}

pub fn build() -> u32 {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    get(key, "CurrentBuildNumber")
        .and_then(|values| values.into_iter().next())
        .and_then(|number| number.parse().ok())
        .unwrap_or_default()
}

/// Thufur's icon in this executable, the build's `resource::ICON`.
const ICON: usize = 1;

const ACTION: i32 = 100;

pub fn ask(heading: &str, text: &str, action: &str) -> bool {
    let icon = TD_INFORMATION_ICON;
    dialog(heading, text, Some(action), TDCBF_CANCEL_BUTTON, icon)
}

pub fn inform(heading: &str, text: &str) {
    let finish = Some(Text::Finish.get());
    dialog(heading, text, finish, 0, TD_INFORMATION_ICON);
}

pub fn error(error: &str) {
    dialog("", error, None, TDCBF_OK_BUTTON, TD_ERROR_ICON);
}

fn dialog(
    heading: &str,
    text: &str,
    action: Option<&str>,
    common: TASKDIALOG_COMMON_BUTTON_FLAGS,
    icon: PCWSTR,
) -> bool {
    let title = wide(Text::ProductName.get());
    let (heading, text) = (wide(heading), wide(text));
    let label = action.map(wide);
    let buttons: Vec<_> = (label.iter())
        .map(|label| TASKDIALOG_BUTTON {
            nButtonID: ACTION,
            pszButtonText: label.as_ptr(),
        })
        .collect();
    let question = common == TDCBF_CANCEL_BUTTON;
    let nonempty = |text: &[u16]| match text.len() {
        1 => null(),
        _ => text.as_ptr(),
    };
    let mut config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_ENABLE_HYPERLINKS,
        dwCommonButtons: common,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: nonempty(&heading),
        pszContent: nonempty(&text),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: if action.is_some() { ACTION } else { IDOK },
        pfCallback: Some(notified),
        lpCallbackData: isize::from(question && !elevated()),
        ..Default::default()
    };
    config.Anonymous1.pszMainIcon = icon;
    let mut pressed = 0;
    // SAFETY: The configuration's strings and buttons outlive the dialog.
    unsafe { TaskDialogIndirect(&config, &mut pressed, null_mut(), null_mut()) };
    pressed == ACTION
}

/// Raises the dialog above the launching Explorer window (e.g., the mounted image).
unsafe extern "system" fn notified(
    window: HWND,
    notification: u32,
    _: WPARAM,
    link: LPARAM,
    elevates: isize,
) -> HRESULT {
    match notification as TASKDIALOG_NOTIFICATIONS {
        // SAFETY: The dialog's own window, on this thread, and this
        // executable's own icon.
        TDN_CREATED => unsafe {
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            SetForegroundWindow(window);
            let module = GetModuleHandleW(null());
            for (metric, kind) in [(LIM_SMALL, ICON_SMALL), (LIM_LARGE, ICON_BIG)] {
                let mut icon = null_mut();
                if LoadIconMetric(module, ICON as _, metric, &mut icon) == 0 {
                    SendMessageW(window, WM_SETICON, kind as WPARAM, icon as LPARAM);
                }
            }
            if elevates != 0 {
                let state = TDM_SET_BUTTON_ELEVATION_REQUIRED_STATE as u32;
                SendMessageW(window, state, ACTION as WPARAM, 1);
            }
        },
        TDN_HYPERLINK_CLICKED => {
            let open = wide("open");
            // SAFETY: The dialog passes the link's terminated address, which
            // lives through the call.
            unsafe {
                ShellExecuteW(
                    window,
                    open.as_ptr(),
                    link as PCWSTR,
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                )
            };
        }
        _ => {}
    }
    0
}

pub fn post(window: usize, message: u32) {
    // SAFETY: Posting needs no live window; a stale handle fails.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(window as _, message, 0, 0)
    };
}
