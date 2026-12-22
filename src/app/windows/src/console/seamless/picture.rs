//! Where the guest's desktop lies on this PC's screen, and what each of its
//! windows shows there.
use super::Seamless;
use crate::{
    monitor::{self, Monitor},
    screen::{Viewport, desktop},
};
use std::{ffi::c_void, sync::Arc};
use thufur_manager::{display::Frame, guest::Window};
use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLORONCOLOR, ClientToScreen,
        DIB_RGB_COLORS, EndPaint, HALFTONE, PAINTSTRUCT, SRCCOPY, SetStretchBltMode, StretchDIBits,
    },
};

/// A head's number, origin and size.
type Head = (u32, [i64; 2], [i64; 2]);

impl Seamless {
    /// The guest's heads, each with the monitor it stands for.
    pub(super) fn displays(&self) -> impl Iterator<Item = (Head, Monitor)> {
        let mut heads: Vec<_> = self.screen.borrow().heads().collect();
        heads.sort_unstable();
        heads.into_iter().zip(monitor::all())
    }

    /// The guest's desktop as it lies over each monitor that shows one of its
    /// heads.
    pub(super) fn viewports(&self) -> Vec<(u32, Monitor, Viewport)> {
        let screen = self.screen.borrow();
        let Some(snapshot) = &screen.snapshot else {
            return Vec::new();
        };
        (self.displays())
            .map(|((head, origin, size), monitor)| {
                let [left, top, width, height] = monitor.work.map(f64::from);
                let scale = (width / size[0] as f64).min(height / size[1] as f64);
                let viewport = Viewport {
                    left: left - (origin[0] - snapshot.x) as f64 * scale,
                    top: top - (origin[1] - snapshot.y) as f64 * scale,
                    scale,
                    desktop: desktop(snapshot),
                };
                (head, monitor, viewport)
            })
            .collect()
    }

    /// The guest's desktop over the monitor nearest a point of the screen.
    pub(super) fn viewport_at(&self, x: f64, y: f64) -> Option<Viewport> {
        let away = |at: f64, start: i32, length: i32| {
            let start = f64::from(start);
            (at - at.clamp(start, start + f64::from(length) - 1.0)).abs()
        };
        (self.viewports().into_iter())
            .map(|(_, monitor, viewport)| {
                let [left, top, width, height] = monitor.work;
                (away(x, left, width) + away(y, top, height), viewport)
            })
            .min_by(|(near, _), (far, _)| near.total_cmp(far))
            .map(|(_, viewport)| viewport)
    }

    pub(super) fn head_at(&self, point: (i32, i32)) -> Option<(u32, u32, u32)> {
        let (x, y) = (f64::from(point.0), f64::from(point.1));
        let viewport = self.viewport_at(x, y)?;
        self.screen.borrow().head_through(&viewport, x, y)
    }

    /// The frame that shows `guest`, and the window's place in it: its own,
    /// or else its display's.
    pub(super) fn picture(&self, guest: &Window) -> Option<(Arc<Frame>, [i64; 4])> {
        let screen = self.screen.borrow();
        let snapshot = screen.snapshot.as_ref()?;
        let find = |head: u32| {
            let mut frames = snapshot.windows.iter().chain(&snapshot.frames);
            let frame = frames.find(|frame| frame.head() == head)?;
            (!frame.off() && frame.surface().is_some()).then(|| Arc::clone(frame))
        };
        if let Some(surface) = guest.surface {
            let frame = find(surface)?;
            let size = [frame.width(), frame.height()].map(i64::from);
            return Some((frame, [0, 0, size[0], size[1]]));
        }
        let frame = find(guest.head)?;
        let rect = guest.frame;
        let part = [rect.x, rect.y, rect.width as i32, rect.height as i32].map(i64::from);
        // A window with no edges the size of its display, as a desktop pet's
        // may be, would show the guest's whole desktop.
        let covers = guest.radius == 0
            && !guest.maximized
            && part[2] >= i64::from(frame.width())
            && part[3] >= i64::from(frame.height());
        (!covers).then_some((frame, part))
    }

    /// Where `guest` is on this PC's screen: its corner, then its size.
    pub(super) fn frame(&self, guest: &Window, viewport: &Viewport) -> [i32; 4] {
        let screen = self.screen.borrow();
        let origin = (screen.heads())
            .find(|(head, ..)| *head == guest.head)
            .map_or([0; 2], |(_, origin, _)| origin);
        let rect = guest.frame;
        let corner = [origin[0] + i64::from(rect.x), origin[1] + i64::from(rect.y)];
        (viewport.placed(corner, [rect.width, rect.height])).map(|pixels| pixels.round() as i32)
    }

    pub(super) fn paint(&self, id: u64, window: usize) {
        let guest = (self.windows.borrow().get(&id)).and_then(|shown| shown.guest.clone());
        let picture = guest.as_ref().and_then(|guest| self.picture(guest));
        let viewports = self.viewports();
        let handle = window as *mut c_void;
        let mut paint = PAINTSTRUCT::default();
        // SAFETY: The window is this thread's, and the frame's pixels outlive
        // the call that reads the rows named.
        unsafe {
            let target = BeginPaint(handle, &mut paint);
            if let (Some(guest), Some((frame, [x, y, width, height]))) = (guest, picture)
                && let Some((.., viewport)) =
                    viewports.iter().find(|(head, ..)| *head == guest.head)
            {
                let mut corner = POINT::default();
                ClientToScreen(handle, &mut corner);
                let [left, top, across, down] = self.frame(&guest, viewport);
                // What reaches past the display has no picture.
                let (from_x, from_y) = (x.max(0), y.max(0));
                let to_x = (x + width).min(frame.width().into());
                let to_y = (y + height).min(frame.height().into());
                let along = |pixels: i64, whole: i64, points: i32| {
                    (pixels * i64::from(points) / whole.max(1)) as i32
                };
                let [dx, dy] = [
                    along(from_x - x, width, across),
                    along(from_y - y, height, down),
                ];
                let same = i64::from(across) == width && i64::from(down) == height;
                SetStretchBltMode(target, if same { COLORONCOLOR } else { HALFTONE });
                let first = from_y as usize * frame.stride() as usize + from_x as usize * 4;
                let info = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: (frame.stride() / 4) as i32,
                        biHeight: -((to_y - from_y) as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                if to_x > from_x && to_y > from_y {
                    StretchDIBits(
                        target,
                        left + dx - corner.x,
                        top + dy - corner.y,
                        along(to_x - x, width, across) - dx,
                        along(to_y - y, height, down) - dy,
                        0,
                        0,
                        (to_x - from_x) as i32,
                        (to_y - from_y) as i32,
                        frame.pixels()[first..].as_ptr().cast(),
                        &info,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
            }
            EndPaint(handle, &paint);
        }
    }
}
