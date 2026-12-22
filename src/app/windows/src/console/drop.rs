//! Files dragged from this PC over the guest, which Thufur Tools take.
use super::drag::send;
use crate::{app::shared, screen};
use std::cell::Cell;
use thufur_agent::windows::dropped;
use thufur_manager::Drag;
use uuid::Uuid;
use windows::{
    Win32::{
        Foundation::{HWND, POINT, POINTL, RECT},
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::IDataObject,
            Ole::{
                DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
                RegisterDragDrop, RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::WindowsAndMessaging::GetClientRect,
    },
    core::{Ref, Result, implement},
};

/// Where a point of this PC's screen is on the guest's heads.
type Place = Box<dyn Fn(POINT) -> Option<(u32, u32, u32)>>;

/// As `accept`, for a window whose lower part `screen` fills.
pub fn accept_on_screen(id: Uuid, window: usize, screen: screen::Shared) {
    accept(id, window, move |mut point| {
        let window = HWND(window as *mut _);
        let mut client = RECT::default();
        // SAFETY: Both results are live.
        unsafe {
            ScreenToClient(window, &mut point).ok().ok()?;
            GetClientRect(window, &mut client).ok()?;
        }
        let screen = screen.borrow();
        let scale = f64::from(screen.metrics.scale);
        let top = f64::from(client.bottom) / scale - f64::from(screen.metrics.height);
        let y = f64::from(point.y) / scale - top;
        (y >= 0.0).then(|| screen.head_position(f64::from(point.x) / scale, y))?
    });
}

/// Takes files dropped on `window` into the guest of machine `id` while its
/// Tools are connected.
pub fn accept(id: Uuid, window: usize, place: impl Fn(POINT) -> Option<(u32, u32, u32)> + 'static) {
    let window = HWND(window as *mut _);
    let target: IDropTarget = Target {
        id,
        place: Box::new(place),
        entered: Cell::new(false),
    }
    .into();
    // SAFETY: The window belongs to this thread, which WinUI made an OLE
    // apartment, and releases the target as it goes.
    unsafe {
        let _ = RevokeDragDrop(window);
        let _ = RegisterDragDrop(window, &target);
    }
}

#[implement(IDropTarget)]
struct Target {
    id: Uuid,
    place: Place,
    /// Whether the guest was told that files entered.
    entered: Cell<bool>,
}

impl Target {
    fn position(&self, point: &POINTL) -> Option<(u32, u32, u32)> {
        (self.place)(POINT {
            x: point.x,
            y: point.y,
        })
    }

    fn leave(&self) {
        if self.entered.replace(false) {
            send(self.id, Drag::Leave);
        }
    }

    fn show(&self, effect: *mut DROPEFFECT) {
        let shown = if self.entered.get() {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        // SAFETY: The caller's out effect.
        unsafe { *effect = shown };
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let connected = shared()
            .view(self.id)
            .is_some_and(|view| view.state.tools.is_some());
        let paths = data
            .as_ref()
            .filter(|_| connected)
            .map(dropped)
            .unwrap_or_default();
        if let Some((head, x, y)) = self.position(point).filter(|_| !paths.is_empty()) {
            send(self.id, Drag::Enter { paths, head, x, y });
            self.entered.set(true);
        }
        self.show(effect);
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        if self.entered.get()
            && let Some((head, x, y)) = self.position(point)
        {
            send(self.id, Drag::Move { head, x, y });
        }
        self.show(effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.leave();
        Ok(())
    }

    fn Drop(
        &self,
        _: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.show(effect);
        if self.position(point).is_none() {
            self.leave();
        } else if self.entered.replace(false) {
            send(self.id, Drag::Drop);
        }
        Ok(())
    }
}
