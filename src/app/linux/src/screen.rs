//! A machine's picture: each head's frame where the guest places it on its
//! desktop, the desktop fitted into the widget and centered, and the guest's
//! pointer as the widget's cursor. A frame's texture wraps the lease's own
//! memory, so the lease goes back to the machine once GTK lets the texture go.
mod pointer;

use gtk::{gdk, glib, graphene, gsk, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    os::fd::AsRawFd,
    sync::Arc,
};
use thufur_manager::display::{Frame, Pointer, Snapshot};

struct FrameLease(Arc<Frame>);

impl AsRef<[u8]> for FrameLease {
    fn as_ref(&self) -> &[u8] {
        self.0.pixels()
    }
}

/// A frame's picture, which reads the lease's own memory: on the GPU where
/// both ends share it.
pub fn texture(frame: &Arc<Frame>) -> gdk::Texture {
    if let Some(texture) = gpu_texture(frame) {
        return texture;
    }
    gdk::MemoryTexture::new(
        frame.width() as i32,
        frame.height() as i32,
        gdk::MemoryFormat::B8g8r8x8,
        &glib::Bytes::from_owned(FrameLease(Arc::clone(frame))),
        frame.stride() as usize,
    )
    .upcast()
}

fn gpu_texture(frame: &Arc<Frame>) -> Option<gdk::Texture> {
    /// DRM's `XR24`, whose fourth byte means nothing, in plain rows.
    const FORMAT: (u32, u64) = (u32::from_le_bytes(*b"XR24"), 0);
    let memory = frame.surface()?.dmabuf()?;
    let display = gdk::Display::default()?;
    if !display.dmabuf_formats().contains(FORMAT.0, FORMAT.1) {
        return None;
    }
    let texture = gdk::DmabufTextureBuilder::new()
        .set_display(&display)
        .set_width(frame.width())
        .set_height(frame.height())
        .set_fourcc(FORMAT.0)
        .set_modifier(FORMAT.1)
        .set_n_planes(1)
        .set_offset(0, 0)
        .set_stride(0, frame.stride());
    // SAFETY: The texture keeps the frame, and so its file, until it goes.
    let texture = unsafe { texture.set_fd(0, memory.as_raw_fd()).build() }.ok()?;
    let frame = Arc::clone(frame);
    texture.add_weak_ref_notify(move || drop(frame));
    Some(texture)
}

type Resized = Box<dyn Fn(i32, i32)>;

struct Head {
    number: u32,
    /// Its picture, or none while the guest has it off.
    texture: Option<gdk::Texture>,
    origin: [i64; 2],
    size: [u32; 2],
}

/// Whose pointer the widget shows over the picture.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub enum Cursor {
    #[default]
    Guest,
    /// The host's own, while the pictures show the guest's.
    Host,
    /// None, while the console holds the pointer.
    Hidden,
}

/// The desktop's place in the widget: where its top-left corner falls and
/// how many widget points each of its pixels takes.
#[derive(Clone, Copy)]
pub struct Viewport {
    left: f64,
    top: f64,
    scale: f64,
    desktop: [i64; 4],
}

impl Viewport {
    fn place(&self, origin: [i64; 2], size: [u32; 2]) -> graphene::Rect {
        let [x, y, ..] = self.desktop;
        graphene::Rect::new(
            (self.left + (origin[0] - x) as f64 * self.scale) as f32,
            (self.top + (origin[1] - y) as f64 * self.scale) as f32,
            (f64::from(size[0]) * self.scale) as f32,
            (f64::from(size[1]) * self.scale) as f32,
        )
    }

    /// The widget's point (`x`, `y`) as 0..=32767 across the desktop.
    pub fn normalized(&self, x: f64, y: f64) -> (u16, u16) {
        let [.., width, height] = self.desktop;
        let across = |point: f64, start: f64, length: i64| {
            ((point - start) / (length as f64 * self.scale) * 32767.0).clamp(0.0, 32767.0) as u16
        };
        (across(x, self.left, width), across(y, self.top, height))
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Screen {
        pub(super) heads: RefCell<Vec<Head>>,
        pub(super) desktop: Cell<[i64; 4]>,
        pub(super) pointer: RefCell<Option<Arc<Pointer>>>,
        /// The pointer the cursor shows: its sequence, whether the guest
        /// shows it, and the points each of its pixels takes.
        pub(super) pointed: Cell<Option<(u64, bool, f64)>>,
        pub(super) cursor: Cell<Cursor>,
        pub(super) smooth: Cell<bool>,
        pub(super) resized: RefCell<Option<Resized>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Screen {
        const NAME: &'static str = "ThufurScreen";
        type Type = super::Screen;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Screen {
        fn constructed(&self) {
            self.parent_constructed();
            let screen = self.obj();
            screen.set_focusable(true);
            screen.set_hexpand(true);
            screen.set_vexpand(true);
        }
    }

    impl WidgetImpl for Screen {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().point();
            if let Some(resized) = self.resized.borrow().as_ref() {
                resized(width, height);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let screen = self.obj();
            let area = graphene::Rect::new(0.0, 0.0, screen.width() as f32, screen.height() as f32);
            snapshot.append_color(&gdk::RGBA::BLACK, &area);
            let Some(viewport) = screen.viewport() else {
                return;
            };
            let filter = if self.smooth.get() {
                gsk::ScalingFilter::Linear
            } else {
                gsk::ScalingFilter::Nearest
            };
            for head in self.heads.borrow().iter() {
                if let Some(texture) = &head.texture {
                    let place = viewport.place(head.origin, head.size);
                    snapshot.append_scaled_texture(texture, filter, &place);
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct Screen(ObjectSubclass<imp::Screen>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Screen {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Calls `resized` with the widget's size in points whenever GTK lays
    /// it out.
    pub fn on_resize(&self, resized: impl Fn(i32, i32) + 'static) {
        *self.imp().resized.borrow_mut() = Some(Box::new(resized));
    }

    pub fn show(&self, snapshot: &Snapshot) {
        let heads = snapshot
            .frames
            .iter()
            .filter(|frame| frame.surface().is_some())
            .map(|frame| Head {
                number: frame.head(),
                texture: (!frame.off()).then(|| texture(frame)),
                origin: frame.origin().map(i64::from),
                size: [frame.width(), frame.height()],
            })
            .collect();
        let imp = self.imp();
        *imp.heads.borrow_mut() = heads;
        imp.desktop.set([
            snapshot.x,
            snapshot.y,
            snapshot.width as i64,
            snapshot.height as i64,
        ]);
        if snapshot.pointer.is_some() {
            imp.pointer.replace(snapshot.pointer.clone());
        }
        self.point();
        self.queue_draw();
    }

    pub fn set_smooth(&self, smooth: bool) {
        if self.imp().smooth.replace(smooth) != smooth {
            self.queue_draw();
        }
    }

    /// Shows the pointer as `cursor` says; the guest's shows again from its
    /// next picture.
    pub fn show_cursor(&self, cursor: Cursor) {
        let imp = self.imp();
        if imp.cursor.replace(cursor) != cursor {
            imp.pointed.set(None);
            self.set_cursor_from_name((cursor == Cursor::Hidden).then_some("none"));
        }
    }

    /// Shows the guest's pointer at the picture's scale.
    fn point(&self) {
        let imp = self.imp();
        let pointer = imp.pointer.borrow();
        let (Some(pointer), Some(viewport), Cursor::Guest) =
            (pointer.as_ref(), self.viewport(), imp.cursor.get())
        else {
            return;
        };
        let pointed = Some((pointer.sequence(), pointer.visible(), viewport.scale));
        if viewport.scale <= 0.0 || imp.pointed.replace(pointed) == pointed {
            return;
        }
        if pointer.visible() {
            self.set_cursor(Some(&pointer::cursor(self, pointer, viewport.scale)));
        } else {
            self.set_cursor_from_name(Some("none"));
        }
    }

    /// The guest's heads, each with its size and whether it is off.
    pub fn heads(&self) -> Vec<(u32, [u32; 2], bool)> {
        (self.imp().heads.borrow().iter())
            .map(|head| (head.number, head.size, head.texture.is_none()))
            .collect()
    }

    /// The size of the desktop its heads make.
    pub fn desktop(&self) -> [i64; 2] {
        let [.., width, height] = self.imp().desktop.get();
        [width, height]
    }

    /// Where head `number` shows in the widget.
    pub fn place(&self, number: u32) -> Option<graphene::Rect> {
        let viewport = self.viewport()?;
        let heads = self.imp().heads.borrow();
        let head = heads.iter().find(|head| head.number == number)?;
        Some(viewport.place(head.origin, head.size))
    }

    /// The guest head nearest the widget's point (`x`, `y`), with the point
    /// in that head's pixels, kept within it.
    pub fn head_position(&self, x: f64, y: f64) -> Option<(u32, u32, u32)> {
        let (x, y) = self.desktop_point(x, y)?;
        let heads = self.imp().heads.borrow();
        let distance = |head: &&Head| {
            let away = |at: i64, start: i64, size: u32| {
                (start - at).max(at - (start + i64::from(size) - 1)).max(0)
            };
            let (dx, dy) = (
                away(x, head.origin[0], head.size[0]),
                away(y, head.origin[1], head.size[1]),
            );
            dx * dx + dy * dy
        };
        let head = heads
            .iter()
            .filter(|head| head.texture.is_some() && head.size[0] > 0 && head.size[1] > 0)
            .min_by_key(distance)?;
        let within =
            |at: i64, start: i64, size: u32| (at - start).clamp(0, i64::from(size) - 1) as u32;
        Some((
            head.number,
            within(x, head.origin[0], head.size[0]),
            within(y, head.origin[1], head.size[1]),
        ))
    }

    /// Whether a guest head shows at the widget's point (`x`, `y`).
    pub fn shows(&self, x: f64, y: f64) -> bool {
        let Some((x, y)) = self.desktop_point(x, y) else {
            return false;
        };
        self.imp().heads.borrow().iter().any(|head| {
            head.texture.is_some()
                && (0..i64::from(head.size[0])).contains(&(x - head.origin[0]))
                && (0..i64::from(head.size[1])).contains(&(y - head.origin[1]))
        })
    }

    /// The widget's point (`x`, `y`) in the guest desktop's pixels.
    fn desktop_point(&self, x: f64, y: f64) -> Option<(i64, i64)> {
        let viewport = self.viewport()?;
        let [left, top, ..] = viewport.desktop;
        let at = |point: f64, start: f64, origin: i64| {
            ((point - start) / viewport.scale).floor() as i64 + origin
        };
        Some((at(x, viewport.left, left), at(y, viewport.top, top)))
    }

    pub fn viewport(&self) -> Option<Viewport> {
        let desktop = self.imp().desktop.get();
        let [.., width, height] = desktop;
        if width <= 0 || height <= 0 {
            return None;
        }
        let (room_width, room_height) = (f64::from(self.width()), f64::from(self.height()));
        let scale = (room_width / width as f64).min(room_height / height as f64);
        Some(Viewport {
            left: (room_width - width as f64 * scale) / 2.0,
            top: (room_height - height as f64 * scale) / 2.0,
            scale,
            desktop,
        })
    }
}

impl Default for Screen {
    fn default() -> Self {
        Self::new()
    }
}
