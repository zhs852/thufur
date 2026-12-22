//! The pointer hold under X11: an XInput 2 grab keeps the pointer's events
//! on the console's window, and the pointer goes back to the console's
//! middle whenever it nears an edge, so its motion is the difference between
//! the positions GTK reports. That motion carries the host's acceleration,
//! which GTK gives no way around under X11. GTK links Xlib and Xi only when
//! built for X11, so their functions are looked up at run time.
use crate::symbol::symbol;
use gtk::{gdk, glib, graphene, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::{c_int, c_uint, c_ulong, c_void},
    rc::Rc,
};

type XDisplay = *mut c_void;
type Window = c_ulong;

/// Xi's `XIEventMask`.
#[repr(C)]
struct EventMask {
    device: c_int,
    length: c_int,
    mask: *mut u8,
}

const GRAB_MODE_ASYNC: c_int = 1;
const CURRENT_TIME: c_ulong = 0;
/// The XI2 events the grab takes: button press and release, motion, enter
/// and leave.
const GRABBED: [usize; 5] = [4, 5, 6, 7, 8];

#[derive(Clone, Copy)]
struct Xlib {
    xdisplay: unsafe extern "C" fn(*mut gdk::ffi::GdkDisplay) -> XDisplay,
    window: unsafe extern "C" fn(*mut gdk::ffi::GdkSurface) -> Window,
    device: unsafe extern "C" fn(*mut gdk::ffi::GdkDevice) -> c_int,
    #[allow(clippy::type_complexity)]
    grab: unsafe extern "C" fn(
        XDisplay,
        c_int,
        Window,
        c_ulong,
        c_ulong,
        c_int,
        c_int,
        c_int,
        *mut EventMask,
    ) -> c_int,
    ungrab: unsafe extern "C" fn(XDisplay, c_int, c_ulong) -> c_int,
    #[allow(clippy::type_complexity)]
    warp: unsafe extern "C" fn(
        XDisplay,
        Window,
        Window,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_int,
        c_int,
    ) -> c_int,
    flush: unsafe extern "C" fn(XDisplay) -> c_int,
}

impl Xlib {
    fn load() -> Option<Self> {
        // SAFETY: each type is the function's in GDK's, Xlib's and Xi's
        // headers.
        unsafe {
            Some(Self {
                xdisplay: symbol(c"gdk_x11_display_get_xdisplay")?,
                window: symbol(c"gdk_x11_surface_get_xid")?,
                device: symbol(c"gdk_x11_device_get_id")?,
                grab: symbol(c"XIGrabDevice")?,
                ungrab: symbol(c"XIUngrabDevice")?,
                warp: symbol(c"XWarpPointer")?,
                flush: symbol(c"XFlush")?,
            })
        }
    }
}

struct Held {
    device: c_int,
    widget: glib::WeakRef<gtk::Widget>,
    motion: gtk::EventControllerMotion,
}

pub struct Lock {
    x: Xlib,
    display: XDisplay,
    held: RefCell<Option<Held>>,
}

impl Lock {
    pub fn new(display: &gdk::Display) -> Option<Rc<Self>> {
        if display.type_().name() != "GdkX11Display" {
            return None;
        }
        let x = Xlib::load()?;
        // SAFETY: the display is a GdkX11Display, whose Xlib display lives
        // as long as it, which outlives every window on it.
        let xdisplay = unsafe { (x.xdisplay)(display.as_ptr()) };
        Some(Rc::new(Self {
            x,
            display: xdisplay,
            held: RefCell::default(),
        }))
    }

    pub fn hold(&self, widget: &impl IsA<gtk::Widget>, moved: impl Fn(i32, i32) + 'static) -> bool {
        if self.held.borrow().is_some() {
            return true;
        }
        let widget = widget.as_ref().clone();
        let Some(surface) = widget.native().and_then(|native| native.surface()) else {
            return false;
        };
        let Some(device) = widget
            .display()
            .default_seat()
            .and_then(|seat| seat.pointer())
        else {
            return false;
        };
        let (x, display) = (self.x, self.display);
        // SAFETY: both are GDK's X11 objects, alive here.
        let (window, id) = unsafe { ((x.window)(surface.as_ptr()), (x.device)(device.as_ptr())) };
        let mut bits = [0u8; 4];
        for event in GRABBED {
            bits[event / 8] |= 1 << (event % 8);
        }
        let mut mask = EventMask {
            device: id,
            length: bits.len() as c_int,
            mask: bits.as_mut_ptr(),
        };
        // SAFETY: the display, device and window are live, and the call
        // only reads the mask.
        let status = unsafe {
            (x.grab)(
                display,
                id,
                window,
                CURRENT_TIME,
                0,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                1,
                &mut mask,
            )
        };
        if status != 0 {
            return false;
        }
        let motion = gtk::EventControllerMotion::new();
        let last = Cell::new(None::<(f64, f64)>);
        let rest = Cell::new((0.0, 0.0));
        let weak = widget.downgrade();
        motion.connect_motion(move |_, px, py| {
            let Some(widget) = weak.upgrade() else {
                return;
            };
            if let Some((lx, ly)) = last.get() {
                let (rx, ry) = rest.get();
                let (dx, dy) = (px - lx + rx, py - ly + ry);
                let (wx, wy) = (dx.trunc(), dy.trunc());
                rest.set((dx - wx, dy - wy));
                if wx != 0.0 || wy != 0.0 {
                    moved(wx as i32, wy as i32);
                }
            }
            last.set(Some((px, py)));
            let (width, height) = (f64::from(widget.width()), f64::from(widget.height()));
            let near =
                px < width / 4.0 || px > width * 0.75 || py < height / 4.0 || py > height * 0.75;
            // The warp's own motion then measures from the middle.
            if near && let Some(middle) = center(&x, display, window, &widget) {
                last.set(Some(middle));
            }
        });
        widget.add_controller(motion.clone());
        self.held.replace(Some(Held {
            device: id,
            widget: widget.downgrade(),
            motion,
        }));
        true
    }

    pub fn release(&self) {
        let Some(held) = self.held.take() else {
            return;
        };
        // SAFETY: the display lives as long as this lock.
        unsafe {
            (self.x.ungrab)(self.display, held.device, CURRENT_TIME);
            (self.x.flush)(self.display);
        }
        if let Some(widget) = held.widget.upgrade() {
            widget.remove_controller(&held.motion);
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Moves the pointer to `widget`'s middle, which it returns in the widget's
/// coordinates.
fn center(x: &Xlib, display: XDisplay, window: Window, widget: &gtk::Widget) -> Option<(f64, f64)> {
    let native = widget.native()?;
    let scale = f64::from(native.surface()?.scale_factor());
    let middle = (
        f64::from(widget.width()) / 2.0,
        f64::from(widget.height()) / 2.0,
    );
    let point = widget.compute_point(
        &native,
        &graphene::Point::new(middle.0 as f32, middle.1 as f32),
    )?;
    let (left, top) = native.surface_transform();
    let to = (
        ((f64::from(point.x()) + left) * scale).round() as c_int,
        ((f64::from(point.y()) + top) * scale).round() as c_int,
    );
    // SAFETY: the display and window are live while the hold is.
    unsafe {
        (x.warp)(display, 0, window, 0, 0, 0, 0, to.0, to.1);
        (x.flush)(display);
    }
    Some(middle)
}
