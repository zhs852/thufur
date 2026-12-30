use gtk::{gdk, glib, prelude::*};
use std::{cell::RefCell, ffi::c_void, rc::Rc, time::Duration};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_pointer::WlPointer, wl_registry::WlRegistry, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    pointer_constraints::zv1::client::{
        zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
        zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
    },
    relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
    },
};

/// How often a held pointer's motion goes to the guest: a mouse's usual
/// report rate.
const DISPATCH: Duration = Duration::from_millis(4);

unsafe extern "C" {
    fn gdk_wayland_display_get_wl_display(display: *mut gdk::ffi::GdkDisplay) -> *mut c_void;
    fn gdk_wayland_surface_get_wl_surface(surface: *mut gdk::ffi::GdkSurface) -> *mut c_void;
    fn gdk_wayland_device_get_wl_pointer(device: *mut gdk::ffi::GdkDevice) -> *mut c_void;
}

#[derive(Default)]
struct Events {
    dx: f64,
    dy: f64,
    ended: bool,
}

struct Held {
    locked: ZwpLockedPointerV1,
    relative: ZwpRelativePointerV1,
    watch: glib::SourceId,
}

pub struct Lock {
    connection: Connection,
    queue: RefCell<EventQueue<Events>>,
    events: RefCell<Events>,
    constraints: ZwpPointerConstraintsV1,
    manager: ZwpRelativePointerManagerV1,
    held: RefCell<Option<Held>>,
}

impl Lock {
    pub fn new(display: &gdk::Display) -> Option<Rc<Self>> {
        if display.type_().name() != "GdkWaylandDisplay" {
            return None;
        }
        // SAFETY: The display is a GdkWaylandDisplay, whose wl_display lives
        // as long as it, which outlives every window on it.
        let connection = unsafe {
            let display = gdk_wayland_display_get_wl_display(display.as_ptr());
            Connection::from_backend(Backend::from_foreign_display(display.cast()))
        };
        let (globals, queue) = registry_queue_init::<Events>(&connection).ok()?;
        let handle = queue.handle();
        let constraints = globals.bind(&handle, 1..=1, ()).ok()?;
        let manager = globals.bind(&handle, 1..=1, ()).ok()?;
        Some(Rc::new(Self {
            connection,
            queue: RefCell::new(queue),
            events: RefCell::default(),
            constraints,
            manager,
            held: RefCell::default(),
        }))
    }

    pub fn hold(
        self: &Rc<Self>,
        widget: &impl IsA<gtk::Widget>,
        moved: impl Fn(i32, i32) + 'static,
        ended: impl Fn() + 'static,
    ) -> bool {
        if self.held.borrow().is_some() {
            return true;
        }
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
        // SAFETY: Both are GDK's Wayland objects, whose proxies live while
        // the surface and seat do; the lock ends before either goes.
        let (surface, pointer) = unsafe {
            let surface = gdk_wayland_surface_get_wl_surface(surface.as_ptr());
            let pointer = gdk_wayland_device_get_wl_pointer(device.as_ptr());
            if surface.is_null() || pointer.is_null() {
                return false;
            }
            let surface = ObjectId::from_ptr(WlSurface::interface(), surface.cast());
            let pointer = ObjectId::from_ptr(WlPointer::interface(), pointer.cast());
            match (surface, pointer) {
                (Ok(surface), Ok(pointer)) => (surface, pointer),
                _ => return false,
            }
        };
        let (Ok(surface), Ok(pointer)) = (
            WlSurface::from_id(&self.connection, surface),
            WlPointer::from_id(&self.connection, pointer),
        ) else {
            return false;
        };
        let handle = self.queue.borrow().handle();
        let locked =
            self.constraints
                .lock_pointer(&surface, &pointer, None, Lifetime::Oneshot, &handle, ());
        let relative = self.manager.get_relative_pointer(&pointer, &handle, ());
        *self.events.borrow_mut() = Events::default();
        let _ = self.connection.flush();
        // GDK reads the socket, into this queue as well, so this only
        // dispatches what it read.
        let lock = Rc::downgrade(self);
        let watch = glib::timeout_add_local(DISPATCH, move || {
            let Some(lock) = lock.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let mut events = lock.events.borrow_mut();
            let _ = lock.queue.borrow_mut().dispatch_pending(&mut events);
            let (dx, dy) = (events.dx.trunc(), events.dy.trunc());
            events.dx -= dx;
            events.dy -= dy;
            let end = std::mem::take(&mut events.ended);
            drop(events);
            if dx != 0.0 || dy != 0.0 {
                moved(dx as i32, dy as i32);
            }
            if end {
                ended();
            }
            glib::ControlFlow::Continue
        });
        self.held.replace(Some(Held {
            locked,
            relative,
            watch,
        }));
        true
    }

    pub fn release(&self) {
        if let Some(held) = self.held.take() {
            held.watch.remove();
            held.relative.destroy();
            held.locked.destroy();
            let _ = self.connection.flush();
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.release();
        self.manager.destroy();
        self.constraints.destroy();
        let _ = self.connection.flush();
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Unaccelerated, as a guest applies its own acceleration.
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            events.dx += dx_unaccel;
            events.dy += dy_unaccel;
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_locked_pointer_v1::Event::Unlocked = event {
            events.ended = true;
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Events: ignore ZwpPointerConstraintsV1);
delegate_noop!(Events: ignore ZwpRelativePointerManagerV1);
