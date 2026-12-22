//! This PC's monitors.
use std::ffi::c_void;
use windows_sys::Win32::{
    Foundation::{LPARAM, RECT},
    Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW,
        GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
        MonitorFromWindow,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::MONITORINFOF_PRIMARY,
    },
};

pub struct Monitor {
    /// In pixels.
    pub size: [u32; 2],
    /// What the taskbar leaves of it: its corner, then its size, in pixels.
    pub work: [i32; 4],
    pub scale: f64,
    /// In millihertz, for a monitor that tells it.
    pub refresh: Option<u32>,
    primary: bool,
}

/// The monitor that shows most of `window`.
pub fn of(window: usize) -> Option<Monitor> {
    // SAFETY: Only names a window.
    describe(unsafe { MonitorFromWindow(window as *mut c_void, MONITOR_DEFAULTTONEAREST) })
}

/// This PC's monitors, the main one first.
pub fn all() -> Vec<Monitor> {
    unsafe extern "system" fn add(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        list: LPARAM,
    ) -> windows_sys::core::BOOL {
        // SAFETY: The list of the call below.
        let list = unsafe { &mut *(list as *mut Vec<Monitor>) };
        list.extend(describe(monitor));
        1
    }
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: The list outlives the call.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(add),
            &raw mut list as LPARAM,
        )
    };
    list.sort_by_key(|monitor| !monitor.primary);
    list
}

fn describe(screen: HMONITOR) -> Option<Monitor> {
    let mut monitor = MONITORINFOEXW::default();
    monitor.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let mut dpi = [96; 2];
    // SAFETY: Both structures are of the sizes they give.
    let read = unsafe {
        let [x, y] = &mut dpi;
        GetDpiForMonitor(screen, MDT_EFFECTIVE_DPI, x, y);
        GetMonitorInfoW(screen, (&raw mut monitor).cast()) != 0
            && EnumDisplaySettingsW(monitor.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
                != 0
    };
    let work = monitor.monitorInfo.rcWork;
    read.then(|| Monitor {
        size: [mode.dmPelsWidth, mode.dmPelsHeight],
        work: [
            work.left,
            work.top,
            work.right - work.left,
            work.bottom - work.top,
        ],
        scale: f64::from(dpi[0]) / 96.0,
        primary: monitor.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        // Zero and one stand for the hardware's default.
        refresh: (mode.dmDisplayFrequency > 1).then(|| mode.dmDisplayFrequency * 1000),
    })
}
