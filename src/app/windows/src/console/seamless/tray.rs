//! The guest's notification-area icons in this PC's.
use super::{
    Seamless, send,
    window::{self, Icon},
};
use crate::{app::shared, shell::wide};
use std::{ffi::c_void, rc::Rc, sync::LazyLock};
use thufur_manager::{GuestTrayIcon, Request, guest::TrayClick};
use windows_sys::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, WPARAM},
    UI::{
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
            Shell_NotifyIconW,
        },
        WindowsAndMessaging::{
            GetCursorPos, RegisterWindowMessageW, SetForegroundWindow, WM_ACTIVATE, WM_APP,
            WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP,
        },
    },
};

/// What the taskbar sends the icons' window: an icon's number, then the
/// pointer's message.
const CLICKED: u32 = WM_APP;
/// Sent to each window as Explorer starts, which no longer has the icons.
static RESTARTED: LazyLock<u32> = LazyLock::new(|| {
    // SAFETY: The name ends in a nul and outlives the call.
    unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) }
});

/// The icons with the hidden window that takes their clicks.
pub struct Tray {
    pub window: usize,
    icons: Vec<(u32, Icon)>,
}

impl Tray {
    pub fn new(handler: window::Handler) -> Option<Self> {
        Some(Self {
            window: window::create(window::Kind::Owned, handler)?,
            icons: Vec::new(),
        })
    }

    /// Shows `icons`, as this PC's user chose for each.
    pub fn show(&mut self, icons: &[GuestTrayIcon]) {
        for (id, _) in &self.icons {
            if !icons.iter().any(|icon| icon.id == *id) {
                self.notify(NIM_DELETE, &self.data(*id));
            }
        }
        self.icons = (icons.iter())
            .filter_map(|icon| {
                let image = Icon::new(icon.image.as_deref()?)?;
                let mut data = self.data(icon.id);
                data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                data.uCallbackMessage = CLICKED;
                data.hIcon = image.0;
                let end = data.szTip.len() - 1;
                for (to, from) in data.szTip[..end].iter_mut().zip(icon.tip.encode_utf16()) {
                    *to = from;
                }
                if !self.notify(NIM_MODIFY, &data) {
                    self.notify(NIM_ADD, &data);
                }
                Some((icon.id, image))
            })
            .collect();
    }

    fn data(&self, id: u32) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window as *mut c_void,
            uID: id,
            ..Default::default()
        }
    }

    fn notify(&self, message: u32, data: &NOTIFYICONDATAW) -> bool {
        // SAFETY: The structure is of the size it gives.
        unsafe { Shell_NotifyIconW(message, data) != 0 }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.show(&[]);
        window::destroy(self.window);
    }
}

impl Seamless {
    /// Follows the guest's notification-area icons, whose state has `number`.
    pub fn follow_tray(self: &Rc<Self>, number: u64) {
        if !self.on() || self.icons.replace(number) == number {
            return;
        }
        let mut tray = self.tray.take().or_else(|| {
            let seamless = Rc::downgrade(self);
            Tray::new(Box::new(move |message, wparam, lparam| {
                seamless.upgrade()?.handle_tray(message, wparam, lparam)
            }))
        });
        if let Some(tray) = &mut tray {
            tray.show(&shared().manager.tray(self.id));
        }
        self.tray.replace(tray);
    }

    pub(super) fn tray_window(&self) -> Option<usize> {
        self.tray.borrow().as_ref().map(|tray| tray.window)
    }

    fn handle_tray(
        self: &Rc<Self>,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        match message {
            CLICKED => {
                let click = match lparam as u32 {
                    WM_LBUTTONUP if !self.double.take() => TrayClick::Left,
                    WM_LBUTTONDBLCLK => {
                        self.double.set(true);
                        TrayClick::Double
                    }
                    WM_RBUTTONUP => TrayClick::Right,
                    _ => return Some(0),
                };
                self.click_tray(wparam as u32, click);
            }
            WM_ACTIVATE => {
                let active = wparam & 0xffff != 0;
                self.activate(self.tray_window()?, active, lparam as usize);
                if !active && !self.holds(lparam as usize) {
                    send(Request::TrayDismiss { id: self.id });
                }
            }
            message if message == *RESTARTED => {
                let number = self.icons.take();
                self.follow_tray(number);
            }
            _ => return self.key(message, wparam, lparam),
        }
        Some(0)
    }

    /// Clicks an icon, whose program shows what it opens at the pointer.
    fn click_tray(&self, icon: u32, click: TrayClick) {
        let mut at = POINT::default();
        // SAFETY: The result is live, and a window that has gone makes the
        // call fail.
        unsafe {
            GetCursorPos(&mut at);
            // A click elsewhere takes the focus from it, which closes the menu.
            SetForegroundWindow(self.tray_window().unwrap_or(0) as *mut c_void);
        }
        if let Some((head, x, y)) = self.head_at((at.x, at.y)) {
            send(Request::TrayClick {
                id: self.id,
                icon,
                click,
                head,
                x,
                y,
            });
        }
    }
}
