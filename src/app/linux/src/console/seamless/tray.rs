//! The menus of the guest's notification area.
use super::Seamless;
use adw::prelude::*;
use std::time::{Duration, Instant};
use thufur_manager::{
    Request,
    guest::{TrayClick, WindowKind},
};

/// How long a notification-area icon's menu may take to come.
const MENU: Duration = Duration::from_secs(3);

/// The menu a click on a notification-area icon opens, shown at the icon.
pub(super) struct TrayMenu {
    pub(super) place: gtk::Widget,
    /// Where the guest was told the click was, on its first display.
    pub(super) at: [i32; 2],
    before: Vec<u64>,
    until: Instant,
    pub(super) window: Option<u64>,
}

impl Seamless {
    /// Clicks an icon of the guest's notification area, in the middle of its
    /// display, where what it opens has room on every side.
    pub(super) fn click_tray(&self, icon: u32, click: TrayClick, place: gtk::Widget) {
        let Some((head, [width, height])) = self.display() else {
            return;
        };
        let (x, y) = (width / 2, height / 2);
        (self.send)(Request::TrayClick {
            id: self.id,
            icon,
            click,
            head,
            x,
            y,
        });
        let before = self.listed.borrow();
        self.tray.replace(Some(TrayMenu {
            at: [x as i32, y as i32 - place.height()],
            place,
            before: before.iter().flatten().map(|window| window.id).collect(),
            until: Instant::now() + MENU,
            window: None,
        }));
    }

    /// Takes the first menu to come after a click on a notification-area
    /// icon, or the first owned window kept on top, as a browser's menu is,
    /// for the icon's.
    pub(super) fn follow_tray(&self) {
        let mut tray = self.tray.borrow_mut();
        let Some(menu) = tray.as_mut() else {
            return;
        };
        let listed = self.listed.borrow();
        let mut windows = listed.iter().flatten();
        let over = match menu.window {
            Some(id) => !windows.any(|window| window.id == id),
            None => {
                menu.window = windows
                    .find(|window| {
                        let menu_like = matches!(window.kind, WindowKind::Menu | WindowKind::Popup);
                        (menu_like || window.topmost && window.owner.is_some())
                            && !menu.before.contains(&window.id)
                    })
                    .map(|window| window.id);
                menu.window.is_none() && Instant::now() >= menu.until
            }
        };
        if over {
            *tray = None;
        }
    }

    /// Closes the menu of a notification-area icon, as a click elsewhere in
    /// the guest would.
    pub fn dismiss_tray(&self) {
        let open = self.tray.take().is_some_and(|menu| menu.window.is_some());
        if open {
            (self.send)(Request::TrayDismiss { id: self.id });
        }
    }
}
