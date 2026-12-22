//! A guest window's picture: the part of a frame that shows the window.
use gtk::{gdk, glib, graphene, gsk, prelude::*, subclass::prelude::*};
use std::cell::{Cell, RefCell};

type Resized = Box<dyn Fn(i32, i32)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Pane {
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        pub(super) part: Cell<Option<graphene::Rect>>,
        pub(super) scale: Cell<f64>,
        pub(super) smooth: Cell<bool>,
        pub(super) resized: RefCell<Option<Resized>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Pane {
        const NAME: &'static str = "ThufurPane";
        type Type = super::Pane;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Pane {
        fn constructed(&self) {
            self.parent_constructed();
            let pane = self.obj();
            pane.set_focusable(true);
            pane.set_overflow(gtk::Overflow::Hidden);
        }
    }

    impl WidgetImpl for Pane {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            // The guest's menus are popovers on the pane.
            let mut child = self.obj().first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                if let Some(popover) = widget.downcast_ref::<gtk::Popover>() {
                    popover.present();
                }
            }
            if let Some(resized) = self.resized.borrow().as_ref() {
                resized(width, height);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let pane = self.obj();
            let texture = self.texture.borrow();
            let (Some(texture), Some(part), Some(scale)) =
                (texture.as_ref(), self.part.get(), pane.scale())
            else {
                return;
            };
            let [across, down] = scale.map(|scale| scale as f32);
            let filter = if self.smooth.get() {
                gsk::ScalingFilter::Linear
            } else {
                gsk::ScalingFilter::Nearest
            };
            snapshot.append_scaled_texture(
                texture,
                filter,
                &graphene::Rect::new(
                    -part.x() * across,
                    -part.y() * down,
                    texture.width() as f32 * across,
                    texture.height() as f32 * down,
                ),
            );
        }
    }
}

glib::wrapper! {
    pub struct Pane(ObjectSubclass<imp::Pane>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Pane {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Calls `resized` with the widget's size in points whenever GTK lays
    /// it out.
    pub fn on_resize(&self, resized: impl Fn(i32, i32) + 'static) {
        *self.imp().resized.borrow_mut() = Some(Box::new(resized));
    }

    /// Shows `part` of `texture`, each pixel taking `scale` points.
    pub fn show(&self, texture: &gdk::Texture, part: graphene::Rect, scale: f64, smooth: bool) {
        let imp = self.imp();
        let same = imp.texture.borrow().as_ref() == Some(texture)
            && imp.part.get() == Some(part)
            && imp.scale.get() == scale
            && imp.smooth.get() == smooth;
        if !same {
            imp.texture.replace(Some(texture.clone()));
            imp.part.set(Some(part));
            imp.scale.set(scale);
            imp.smooth.set(smooth);
            self.queue_draw();
        }
    }

    /// The points each of the guest's pixels takes. The picture keeps its
    /// scale, so its pixels stay sharp, but fills the widget while the guest
    /// has yet to take a new size.
    fn scale(&self) -> Option<[f64; 2]> {
        let part = self.imp().part.get()?;
        let own = self.imp().scale.get();
        let sides = [(self.width(), part.width()), (self.height(), part.height())]
            .map(|(points, pixels)| (f64::from(points), f64::from(pixels)));
        let fits = (sides.iter()).all(|(points, pixels)| (points - pixels * own).abs() < 1.0);
        Some(if fits {
            [own; 2]
        } else {
            sides.map(|(points, pixels)| points / pixels)
        })
    }

    /// The widget's point (`x`, `y`) in the guest's pixels from the part's
    /// corner.
    pub fn pixel(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let [across, down] = self.scale()?;
        Some([x / across, y / down])
    }

    /// Where the pixel (`x`, `y`) from the part's corner shows, in points.
    pub fn point(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let [across, down] = self.scale()?;
        Some([x * across, y * down])
    }
}
