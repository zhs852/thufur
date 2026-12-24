//! The app's windows, as WinUI leaves them out.
use crate::{
    pointer::{self, Motion},
    shell::wide,
};
use std::ffi::c_void;
use windows::{Foundation::Metadata::ApiInformation, core::h};
use windows_reactor::SystemBackdrop;
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            FindWindowExW, GetForegroundWindow, IsIconic, PostMessageW, SPI_GETCLIENTAREAANIMATION,
            SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow, SystemParametersInfoW,
            WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_ENDSESSION, WM_INPUT, WM_NCDESTROY,
        },
    },
};

/// Mica came with Windows 11, whose API contract is version 14.
pub fn backdrop() -> SystemBackdrop {
    let contract = h!("Windows.Foundation.UniversalApiContract");
    match ApiInformation::IsApiContractPresentByMajor(contract, 14) {
        Ok(true) => SystemBackdrop::Mica,
        _ => SystemBackdrop::Acrylic,
    }
}

pub fn activate(window: usize) {
    let window = window as *mut c_void;
    // SAFETY: A window that has gone makes both calls fail, nothing more.
    unsafe {
        ShowWindow(
            window,
            if IsIconic(window) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            },
        );
        SetForegroundWindow(window);
    }
}

/// The display scale a window is at.
pub fn scale(window: usize) -> f64 {
    // SAFETY: This only asks about the window.
    f64::from(unsafe { GetDpiForWindow(window as *mut c_void) }) / 96.0
}

/// Whether the user has Windows animate what it shows.
pub fn animates() -> bool {
    let mut animates = 1;
    // SAFETY: Windows writes the one integer.
    unsafe {
        let value = (&raw mut animates).cast();
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, value, 0);
    }
    animates != 0
}

pub fn is_active(window: usize) -> bool {
    // SAFETY: Only names a window.
    unsafe { GetForegroundWindow() as usize == window }
}

/// The window within `window` that WinUI draws in, which takes what is
/// dropped there.
pub fn content(window: usize) -> usize {
    let class = wide("Microsoft.UI.Content.DesktopChildSiteBridge");
    // SAFETY: The class' name is terminated and lives through the call.
    unsafe {
        FindWindowExW(
            window as *mut c_void,
            std::ptr::null_mut(),
            class.as_ptr(),
            std::ptr::null(),
        ) as usize
    }
}

/// Keeps a window from the screen, or lets it on: hiding one before WinUI
/// has shown it fails there.
pub fn cloak(window: usize, cloaked: bool) {
    let cloaked = i32::from(cloaked);
    // SAFETY: The attribute is a BOOL of the size given.
    unsafe {
        DwmSetWindowAttribute(
            window as *mut c_void,
            DWMWA_CLOAK as u32,
            (&raw const cloaked).cast(),
            size_of::<i32>() as u32,
        )
    };
}

pub fn hide(window: usize) {
    // SAFETY: A window that has gone makes the call fail, nothing more.
    unsafe { ShowWindow(window as *mut c_void, SW_HIDE) };
}

pub enum Event {
    /// The user asks to close it; it closes only if the handler says so.
    Close,
    /// Windows ends the session, which it does once the handler returns.
    EndSession,
    /// The window became active, or no longer is.
    Active(bool),
    Mouse(Motion),
    /// What `call_back` asked for.
    CallBack,
}

type Handler = Box<dyn Fn(Event) -> bool>;

const SUBCLASS: usize = 0x7468_7566;

const CALL_BACK: u32 = WM_APP + 0x7468;

/// Has `window`'s handler hear `CallBack` once this thread is back in its
/// message loop.
pub fn call_back(window: usize) {
    // SAFETY: A window that has gone makes the call fail, nothing more.
    unsafe { PostMessageW(window as *mut c_void, CALL_BACK, 0, 0) };
}

pub fn intercept(window: *mut c_void, handler: impl Fn(Event) -> bool + 'static) {
    let data = Box::into_raw(Box::new(Box::new(handler) as Handler));
    // SAFETY: The window belongs to this thread, and the procedure frees
    // `data` when the window goes.
    let set = unsafe { SetWindowSubclass(window, Some(procedure), SUBCLASS, data as usize) };
    if set == 0 {
        // SAFETY: The window never took `data`.
        drop(unsafe { Box::from_raw(data) });
    }
}

unsafe extern "system" fn procedure(
    window: *mut c_void,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    let handler = data as *mut Handler;
    match message {
        // SAFETY: `data` lives until the window's last message below.
        WM_CLOSE if !unsafe { (*handler)(Event::Close) } => return 0,
        WM_ENDSESSION if wparam != 0 => {
            // SAFETY: As above.
            unsafe { (*handler)(Event::EndSession) };
        }
        WM_ACTIVATE => {
            let active = wparam as u32 & 0xffff != WA_INACTIVE;
            // SAFETY: As above.
            unsafe { (*handler)(Event::Active(active)) };
        }
        WM_INPUT => {
            if let Some(motion) = pointer::motion(lparam) {
                // SAFETY: As above.
                unsafe { (*handler)(Event::Mouse(motion)) };
            }
        }
        CALL_BACK => {
            // SAFETY: As above.
            unsafe { (*handler)(Event::CallBack) };
            return 0;
        }
        WM_NCDESTROY => {
            // SAFETY: This is the window's last message, after which nothing
            // reads `data`.
            unsafe {
                RemoveWindowSubclass(window, Some(procedure), SUBCLASS);
                drop(Box::from_raw(handler));
            }
        }
        _ => {}
    }
    // SAFETY: The arguments are the window's own message.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}
