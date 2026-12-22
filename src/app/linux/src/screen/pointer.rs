//! The guest's pointer as the desktop's own, each of its pixels as large as
//! the picture's.
use crate::symbol::symbol;
use gtk::{gdk, glib, graphene, gsk, prelude::*};
use std::{
    ffi::{c_int, c_void},
    sync::{Arc, LazyLock},
};
use thufur_manager::display::Pointer;

struct Pixels(Arc<Pointer>);

impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        self.0.pixels()
    }
}

struct Image {
    texture: gdk::Texture,
    size: [c_int; 2],
    hot: [c_int; 2],
}

type Texture = unsafe extern "C" fn(
    *mut gdk::ffi::GdkCursor,
    c_int,
    f64,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_void,
) -> *mut gdk::ffi::GdkTexture;

/// `gdk_cursor_new_from_callback`, which GTK has since 4.16.
type FromCallback = unsafe extern "C" fn(
    Texture,
    *mut c_void,
    glib::ffi::GDestroyNotify,
    *mut gdk::ffi::GdkCursor,
) -> *mut gdk::ffi::GdkCursor;

/// # Safety
/// GTK calls this with the [`Image`] the cursor was made with.
unsafe extern "C" fn texture(
    _: *mut gdk::ffi::GdkCursor,
    _: c_int,
    _: f64,
    width: *mut c_int,
    height: *mut c_int,
    hot_x: *mut c_int,
    hot_y: *mut c_int,
    data: *mut c_void,
) -> *mut gdk::ffi::GdkTexture {
    // SAFETY: The image lives as long as the cursor, and the rest are
    // GTK's own outputs.
    unsafe {
        let image = &*data.cast::<Image>();
        [*width, *height] = image.size;
        [*hot_x, *hot_y] = image.hot;
        glib::translate::ToGlibPtr::to_glib_full(&image.texture)
    }
}

/// # Safety
/// `data` is a boxed [`Image`] nothing uses any more.
unsafe extern "C" fn drop_image(data: *mut c_void) {
    // SAFETY: As the caller promises.
    drop(unsafe { Box::from_raw(data.cast::<Image>()) });
}

/// The cursor that shows `pointer` over `screen` with `scale` points to a
/// pixel.
pub fn cursor(screen: &super::Screen, pointer: &Arc<Pointer>, scale: f64) -> gdk::Cursor {
    static FROM_CALLBACK: LazyLock<Option<FromCallback>> = LazyLock::new(|| {
        // SAFETY: The type is the function's in gdkcursor.h.
        unsafe { symbol(c"gdk_cursor_new_from_callback") }
    });
    let texture: gdk::Texture = gdk::MemoryTexture::new(
        pointer.width() as i32,
        pointer.height() as i32,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &glib::Bytes::from_owned(Pixels(Arc::clone(pointer))),
        pointer.stride() as usize,
    )
    .upcast();
    let points = |pixels: u32| (f64::from(pixels) * scale).round() as i32;
    let size = [pointer.width(), pointer.height()].map(|side| points(side).max(1));
    let [hot_x, hot_y] = pointer.hot();
    let hot = [
        points(hot_x).min(size[0] - 1),
        points(hot_y).min(size[1] - 1),
    ];
    if let Some(new) = *FROM_CALLBACK {
        let image = Box::into_raw(Box::new(Image { texture, size, hot }));
        // SAFETY: The callbacks take the image, which GTK drops with the
        // cursor.
        return unsafe {
            glib::translate::from_glib_full(new(
                self::texture,
                image.cast(),
                Some(drop_image),
                std::ptr::null_mut(),
            ))
        };
    }
    let snapshot = gtk::Snapshot::new();
    let area = graphene::Rect::new(0.0, 0.0, size[0] as f32, size[1] as f32);
    snapshot.append_scaled_texture(&texture, gsk::ScalingFilter::Trilinear, &area);
    let renderer = screen.native().and_then(|native| native.renderer());
    let scaled = (snapshot.to_node().zip(renderer))
        .map(|(node, renderer)| renderer.render_texture(node, Some(&area)));
    match scaled {
        Some(scaled) => gdk::Cursor::from_texture(&scaled, hot[0], hot[1], None),
        None => gdk::Cursor::from_texture(&texture, hot_x as i32, hot_y as i32, None),
    }
}
