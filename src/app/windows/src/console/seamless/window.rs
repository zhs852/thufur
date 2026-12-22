//! The windows of this PC that show the guest's: Windows gives them their
//! shadow, corners and taskbar buttons, and the guest everything else.
use crate::shell::wide;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{ffi::c_void, ptr::null_mut};
use windows::{
    Win32::{
        Foundation::HWND,
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::Ole::RevokeDragDrop,
        UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
    },
    core::Result,
};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL,
        DwmSetWindowAttribute,
    },
    UI::{
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::Ime::ImmAssociateContext,
        WindowsAndMessaging::{
            CREATESTRUCTW, CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW, DestroyIcon,
            DestroyWindow, GWL_EXSTYLE, GWL_STYLE, GWLP_HWNDPARENT, GWLP_USERDATA,
            GetWindowLongPtrW, GetWindowRect, HICON, HTCLIENT, HWND_NOTOPMOST, HWND_TOPMOST,
            ICON_BIG, ICON_SMALL, MA_NOACTIVATE, NCCALCSIZE_PARAMS, RegisterClassExW,
            SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SendMessageW, SetWindowLongPtrW, SetWindowPos,
            SetWindowTextW, WM_MOUSEACTIVATE, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCCREATE,
            WM_NCDESTROY, WM_NCHITTEST, WM_SETICON, WNDCLASSEXW, WS_CAPTION, WS_EX_APPWINDOW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
            WS_THICKFRAME,
        },
    },
};

/// Answers a message, or leaves it to Windows.
pub type Handler = Box<dyn Fn(u32, WPARAM, LPARAM) -> Option<LRESULT>>;

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Kind {
    /// A window with a taskbar button.
    Main,
    /// A window that belongs to another.
    Owned,
    /// A menu or the like, which leaves the focus where it is.
    Menu,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Edges {
    /// None, as a maximized window.
    None,
    Fixed,
    /// The guest's own edges reach past its window, as Windows' do, so this
    /// one takes the pointer there too.
    Resizable,
}

/// A window of this thread, still hidden.
pub fn create(kind: Kind, handler: Handler) -> Option<usize> {
    let class = wide("Thufur.Seamless");
    let ex = match kind {
        Kind::Main => WS_EX_APPWINDOW,
        Kind::Owned => WS_EX_TOOLWINDOW,
        Kind::Menu => WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
    };
    let handler = Box::into_raw(Box::new(handler));
    // SAFETY: The class' name outlives the calls, a class that is there
    // already stays, and the window owns the handler from WM_NCCREATE on.
    unsafe {
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        });
        let window = CreateWindowExW(
            ex,
            class.as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            handler.cast::<c_void>(),
        );
        // The guest has its own input method.
        ImmAssociateContext(window, null_mut());
        (!window.is_null()).then_some(window as usize)
    }
}

pub fn destroy(window: usize) {
    // SAFETY: A window that has gone makes the calls fail, nothing more.
    unsafe {
        let _ = RevokeDragDrop(HWND(window as *mut c_void));
        DestroyWindow(window as *mut c_void);
    }
}

/// Gives the window its own taskbar button, with its own icon, rather than
/// the app's.
pub fn stand_alone(window: usize, id: &str) {
    let set = || -> Result<()> {
        // SAFETY: The window is this thread's.
        unsafe {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(HWND(window as *mut c_void))?;
            store.SetValue(&PKEY_AppUserModel_ID, &id.into())
        }
    };
    let _ = set();
}

pub fn set_edges(window: usize, edges: Edges) {
    let buttons = WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX;
    let style = match edges {
        Edges::None => buttons,
        Edges::Fixed => buttons | WS_CAPTION,
        Edges::Resizable => buttons | WS_CAPTION | WS_THICKFRAME,
    };
    let window = window as *mut c_void;
    // SAFETY: The window is this thread's.
    unsafe {
        // Windows keeps the bits for visible and minimized here too.
        const KEPT: isize = 0x3000_0000;
        let before = GetWindowLongPtrW(window, GWL_STYLE);
        SetWindowLongPtrW(window, GWL_STYLE, before & KEPT | style as isize);
        let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(window, null_mut(), 0, 0, 0, 0, keep | SWP_FRAMECHANGED);
    }
}

/// Keeps the window above `owner`, with which Windows raises, minimizes and
/// destroys it.
pub fn set_owner(window: usize, owner: usize) {
    // SAFETY: The window is this thread's.
    unsafe { SetWindowLongPtrW(window as *mut c_void, GWLP_HWNDPARENT, owner as isize) };
}

pub fn set_topmost(window: usize, topmost: bool) {
    let place = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    // SAFETY: The window is this thread's.
    unsafe { SetWindowPos(window as *mut c_void, place, 0, 0, 0, 0, keep) };
}

/// Rounds the window as the guest does, by its corners' radius in points.
pub fn round(window: usize, radius: f64) {
    let corners = match radius {
        6.0.. => DWMWCP_ROUND,
        1.0.. => DWMWCP_ROUNDSMALL,
        _ => DWMWCP_DONOTROUND,
    };
    // SAFETY: The attribute is of the size given.
    unsafe {
        DwmSetWindowAttribute(
            window as *mut c_void,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&raw const corners).cast(),
            size_of_val(&corners) as u32,
        )
    };
}

pub fn set_title(window: usize, title: &str) {
    // SAFETY: The title ends in a nul and outlives the call.
    unsafe { SetWindowTextW(window as *mut c_void, wide(title).as_ptr()) };
}

/// Puts the window's visible frame at `frame`: its corner, then its size.
pub fn place(window: usize, [x, y, width, height]: [i32; 4]) {
    let window = window as *mut c_void;
    // SAFETY: The window is this thread's and the result is live.
    unsafe {
        // Windows draws the frame's last pixel in the edges it hides.
        let edge = (edge(window) - 1).max(0);
        let mut before = RECT::default();
        GetWindowRect(window, &mut before);
        let (left, right, bottom) = (x - edge, x + width + edge, y + height + edge);
        if [before.left, before.top, before.right, before.bottom] != [left, y, right, bottom] {
            let keep = SWP_NOZORDER | SWP_NOACTIVATE;
            SetWindowPos(window, null_mut(), left, y, right - left, bottom - y, keep);
        }
    }
}

/// The invisible edge at a resizable window's sides and bottom.
unsafe fn edge(window: *mut c_void) -> i32 {
    // SAFETY: The window is this thread's.
    unsafe {
        if GetWindowLongPtrW(window, GWL_STYLE) & WS_THICKFRAME as isize == 0 {
            return 0;
        }
        let dpi = GetDpiForWindow(window);
        GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// A window's icon.
pub struct Icon(pub HICON);

impl Icon {
    /// An icon from a PNG in Base64.
    pub fn new(png: &str) -> Option<Self> {
        const VERSION: u32 = 0x0003_0000;
        let png = STANDARD.decode(png).ok()?;
        // SAFETY: The bytes are live and of the length given.
        let icon = unsafe {
            CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, VERSION, 0, 0, 0)
        };
        (!icon.is_null()).then_some(Self(icon))
    }

    pub fn show(&self, window: usize) {
        for size in [ICON_SMALL, ICON_BIG] {
            // SAFETY: The icon lives until another takes its place.
            unsafe {
                SendMessageW(
                    window as *mut c_void,
                    WM_SETICON,
                    size as usize,
                    self.0 as isize,
                )
            };
        }
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: The icon was made here and its window no longer shows it.
        unsafe { DestroyIcon(self.0) };
    }
}

unsafe extern "system" fn procedure(
    window: *mut c_void,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: The structures are those of the messages, and the handler lives
    // from the window's first message to its last.
    unsafe {
        let handler = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut Handler;
        match message {
            WM_NCCREATE => {
                let created = &*(lparam as *const CREATESTRUCTW);
                SetWindowLongPtrW(window, GWLP_USERDATA, created.lpCreateParams as isize);
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                drop(Box::from_raw(handler));
            }
            WM_NCCALCSIZE => {
                // Both forms of the message begin with the window's frame.
                let frame = &mut (*(lparam as *mut NCCALCSIZE_PARAMS)).rgrc[0];
                let edge = edge(window);
                frame.left += edge;
                frame.right -= edge;
                frame.bottom -= edge;
                return 0;
            }
            WM_NCHITTEST => return HTCLIENT as LRESULT,
            WM_MOUSEACTIVATE
                if GetWindowLongPtrW(window, GWL_EXSTYLE) & WS_EX_NOACTIVATE as isize != 0 =>
            {
                return MA_NOACTIVATE as LRESULT;
            }
            WM_NCACTIVATE => return DefWindowProcW(window, message, wparam, -1),
            _ if !handler.is_null() => {
                if let Some(answer) = (*handler)(message, wparam, lparam) {
                    return answer;
                }
            }
            _ => {}
        }
        DefWindowProcW(window, message, wparam, lparam)
    }
}
