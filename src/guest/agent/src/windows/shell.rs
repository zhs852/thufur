//! Uses a hidden top-level window rather than a message-only window so it
//! receives `WM_SETTINGCHANGE`, `WM_DISPLAYCHANGE`, and `TaskbarCreated`
//! broadcasts.
//!
//! Explorer resets the work area whenever it hears `SPI_SETWORKAREA` changed,
//! so seamless mode sets the whole display without `SPIF_SENDCHANGE` and
//! resizes maximized windows directly; leaving sends `SPIF_SENDCHANGE` so
//! Explorer restores its work area.
use super::{
    seamless::{class, process, visible_frame},
    tray,
};
use std::{
    cell::Cell,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
            MONITORINFO, MonitorFromWindow,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentProcessId},
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::{
                CHILDID_SELF, CreateWindowExW, DefWindowProcW, DispatchMessageW, EVENT_OBJECT_SHOW,
                EnumWindows, FindWindowExW, GetWindowRect, IsWindowVisible, IsZoomed, KillTimer,
                MSG, OBJID_WINDOW, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW,
                RegisterWindowMessageW, SPI_SETWORKAREA, SPIF_SENDCHANGE, SW_HIDE, SW_SHOWNA,
                SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOZORDER,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetTimer, SetWindowPos, ShowWindowAsync,
                SystemParametersInfoW, WINEVENT_OUTOFCONTEXT, WM_APP, WM_DISPLAYCHANGE, WM_QUIT,
                WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{BOOL, w},
};

/// Asks the window to keep the taskbars out (WPARAM 1) or give them back.
const KEEP: u32 = WM_APP;
pub(super) const AGAIN: usize = 1;
const SETTLE: u32 = 100;

static WINDOW: AtomicUsize = AtomicUsize::new(0);
pub(super) static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

thread_local! {
    static HOOK: Cell<Option<HWINEVENTHOOK>> = const { Cell::new(None) };
}

/// Calls `give_back()` on startup in case a previous agent exited while
/// seamless mode was on.
pub fn start() -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("shell".into())
        .spawn(move || {
            let window = create();
            let _ = sender.send(window.is_some());
            if let Some(window) = window {
                WINDOW.store(window.0 as usize, Ordering::Release);
                give_back();
                pump();
            }
        })
        .map_err(|e| format!("cannot start the shell's thread: {e}"))?;
    match receiver.recv() {
        Ok(true) => Ok(()),
        _ => Err("the shell's window could not be created".into()),
    }
}

pub(crate) fn seamless(on: bool) {
    // SAFETY: Posting needs no live window; a stale handle fails.
    unsafe {
        let _ = PostMessageW(Some(window()), KEEP, WPARAM(on.into()), LPARAM(0));
    }
}

pub(super) fn window() -> HWND {
    HWND(WINDOW.load(Ordering::Acquire) as *mut _)
}

fn create() -> Option<HWND> {
    // SAFETY: A class with a static window procedure, and a hidden popup of
    // it, which as a top-level window takes the broadcasts.
    unsafe {
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("ThufurAgentShell");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            class,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()
    }
}

fn pump() {
    let mut message = MSG::default();
    loop {
        tray::wait();
        // SAFETY: A plain message loop on the windows' thread.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            if message.message == WM_QUIT {
                return;
            }
            // SAFETY: A message this thread took.
            unsafe { DispatchMessageW(&message) };
        }
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    tray::message(message, wparam);
    let out = HOOK.get().is_some();
    match message {
        KEEP => {
            let on = wparam.0 != 0;
            // The stand-in goes before the work area is given back, which
            // tells every window.
            tray::keep(on);
            if on {
                if !out {
                    // SAFETY: An out-of-context hook, whose calls come to
                    // this thread's message loop.
                    let hook = unsafe {
                        SetWinEventHook(
                            EVENT_OBJECT_SHOW,
                            EVENT_OBJECT_SHOW,
                            None,
                            Some(shown),
                            0,
                            0,
                            WINEVENT_OUTOFCONTEXT,
                        )
                    };
                    HOOK.set(Some(hook));
                }
                keep();
            } else if let Some(hook) = HOOK.take() {
                // SAFETY: The hook and timer this thread set.
                unsafe {
                    let _ = UnhookWinEvent(hook);
                    let _ = KillTimer(Some(window), AGAIN);
                }
                give_back();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == AGAIN => {
            // SAFETY: The timer this thread set.
            let _ = unsafe { KillTimer(Some(window), AGAIN) };
            if out {
                keep();
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE if out && wparam.0 == SPI_SETWORKAREA.0 as usize => again(window),
        WM_DISPLAYCHANGE if out => again(window),
        _ if out && TASKBAR_CREATED.get() == Some(&message) => again(window),
        // SAFETY: The window's own message, passed on.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// Keeps the taskbars out again once Explorer has settled: a new Explorer
/// sets the work area several times as it starts, and answering each at
/// once would race it.
fn again(window: HWND) -> LRESULT {
    // SAFETY: A timer on this thread's window, set again on each call.
    unsafe { SetTimer(Some(window), AGAIN, SETTLE, None) };
    LRESULT(0)
}

unsafe extern "system" fn shown(
    _: HWINEVENTHOOK,
    _: u32,
    shown: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if object == OBJID_WINDOW.0 && child == CHILDID_SELF as i32 && tray(shown) {
        again(window());
    }
}

fn keep() {
    for tray in trays() {
        // SAFETY: Hiding a window by handle, which fails harmlessly once it
        // is gone, without waiting for Explorer.
        unsafe {
            if IsWindowVisible(tray).as_bool() {
                let _ = ShowWindowAsync(tray, SW_HIDE);
            }
        }
    }
    for (whole, work) in displays() {
        // Telling of it would have Explorer set its own again.
        if whole != work && set_work_area(whole, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) {
            grow(whole);
        }
    }
}

/// Computes the target rect from `whole` and each window's border offsets,
/// since Windows may still be moving a window from an earlier display size.
fn grow(whole: RECT) {
    unsafe extern "system" fn each(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the list `grow` passed.
        let windows = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        // SAFETY: Reading a window's state.
        if unsafe { IsWindowVisible(window).as_bool() && IsZoomed(window).as_bool() } {
            windows.push(window);
        }
        true.into()
    }
    let mut maximized: Vec<HWND> = Vec::new();
    // SAFETY: The callback fills the list, which outlives the call.
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&raw mut maximized as isize));
    }
    for window in maximized {
        let mut rect = RECT::default();
        // SAFETY: Reading a window's place, which fails harmlessly once it
        // is gone.
        let placed = unsafe {
            areas(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST))
                .is_some_and(|(display, _)| display == whole)
                && GetWindowRect(window, &mut rect).is_ok()
        };
        let Some(frame) = placed.then(|| visible_frame(window)).flatten() else {
            continue;
        };
        let grown = RECT {
            left: whole.left - (frame.left - rect.left),
            top: whole.top - (frame.top - rect.top),
            right: whole.right + (rect.right - frame.right),
            bottom: whole.bottom + (rect.bottom - frame.bottom),
        };
        if grown != rect {
            // SAFETY: Moving a window by handle, which fails harmlessly once
            // it is gone, without waiting for its thread.
            let _ = unsafe {
                SetWindowPos(
                    window,
                    None,
                    grown.left,
                    grown.top,
                    grown.right - grown.left,
                    grown.bottom - grown.top,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                )
            };
        }
    }
}

/// Computes the work area excluding taskbars because `SPI_SETWORKAREA` with
/// the current area does not broadcast `WM_SETTINGCHANGE`.
fn give_back() {
    let trays = trays();
    let hidden = trays.iter().any(|&tray| {
        // SAFETY: Reading a window's state.
        !unsafe { IsWindowVisible(tray) }.as_bool()
    });
    if !hidden {
        return;
    }
    let mut places = Vec::new();
    for &tray in &trays {
        let mut rect = RECT::default();
        // SAFETY: Reading a window's place, and showing it by handle without
        // activating it or waiting for Explorer.
        unsafe {
            if GetWindowRect(tray, &mut rect).is_ok() {
                places.push(rect);
            }
            let _ = ShowWindowAsync(tray, SW_SHOWNA);
        }
    }
    for (whole, _) in displays() {
        set_work_area(without(whole, &places), SPIF_SENDCHANGE);
    }
}

fn without(whole: RECT, trays: &[RECT]) -> RECT {
    let mut area = whole;
    for tray in trays {
        let across = tray.left <= whole.left && tray.right >= whole.right;
        let along = tray.top <= whole.top && tray.bottom >= whole.bottom;
        if across && tray.bottom >= whole.bottom && tray.top > whole.top {
            area.bottom = area.bottom.min(tray.top);
        } else if across && tray.top <= whole.top && tray.bottom < whole.bottom {
            area.top = area.top.max(tray.bottom);
        } else if along && tray.right >= whole.right && tray.left > whole.left {
            area.right = area.right.min(tray.left);
        } else if along && tray.left <= whole.left && tray.right < whole.right {
            area.left = area.left.max(tray.right);
        }
    }
    area
}

fn set_work_area(mut area: RECT, flags: SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS) -> bool {
    // SAFETY: A rectangle the call reads.
    unsafe { SystemParametersInfoW(SPI_SETWORKAREA, 0, Some((&raw mut area).cast()), flags) }
        .is_ok()
}

/// Explorer's primary taskbar: the front-most window of its class that is
/// not the agent's own, which [`super::tray`] puts in its place.
pub(super) fn primary() -> Option<HWND> {
    let mut after = None;
    loop {
        // SAFETY: A terminated class name; finding top-level windows.
        let tray = unsafe { FindWindowExW(None, after, w!("Shell_TrayWnd"), None) }.ok()?;
        // SAFETY: Reading this process's identity.
        if process(tray) != unsafe { GetCurrentProcessId() } {
            return Some(tray);
        }
        after = Some(tray);
    }
}

fn trays() -> Vec<HWND> {
    let Some(primary) = primary() else {
        return Vec::new();
    };
    // SAFETY: A terminated class name; finding top-level windows.
    unsafe {
        let mut trays = vec![primary];
        while let Ok(tray) = FindWindowExW(
            None,
            trays.last().copied(),
            w!("Shell_SecondaryTrayWnd"),
            None,
        ) {
            trays.push(tray);
        }
        trays
    }
}

pub(super) fn tray(window: HWND) -> bool {
    matches!(
        class(window).as_str(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

fn displays() -> Vec<(RECT, RECT)> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` is the list `displays` passed.
        let displays = unsafe { &mut *(data.0 as *mut Vec<(RECT, RECT)>) };
        displays.extend(areas(monitor));
        true.into()
    }
    let mut displays = Vec::new();
    // SAFETY: The callback fills the list, which outlives the call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut displays as isize));
    }
    displays
}

fn areas(monitor: HMONITOR) -> Option<(RECT, RECT)> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: A sized structure Windows fills.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some((info.rcMonitor, info.rcWork))
}
