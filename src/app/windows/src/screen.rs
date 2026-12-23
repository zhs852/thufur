mod upload;

use std::{cell::RefCell, rc::Rc, sync::Arc};
use thufur_manager::display::{Frame, Snapshot};
use upload::Uploads;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows_canvas::{AlphaMode, ColorF, DrawContext, Rect};

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Metrics {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
}

#[derive(Clone, Copy)]
pub struct Viewport {
    pub left: f64,
    pub top: f64,
    pub scale: f64,
    pub desktop: [i64; 4],
}

impl Viewport {
    /// Where a part of the desktop is on the canvas: its left and top, then
    /// its size.
    pub fn placed(&self, [x, y]: [i64; 2], [width, height]: [u32; 2]) -> [f64; 4] {
        let [left, top, ..] = self.desktop;
        [
            self.left + (x - left) as f64 * self.scale,
            self.top + (y - top) as f64 * self.scale,
            f64::from(width) * self.scale,
            f64::from(height) * self.scale,
        ]
    }

    /// The canvas point (`x`, `y`) as 0..=32767 across the desktop.
    pub fn normalized(&self, x: f64, y: f64) -> (u16, u16) {
        let [.., width, height] = self.desktop;
        let across = |point: f64, start: f64, length: i64| {
            ((point - start) / (length as f64 * self.scale) * 32767.0).clamp(0.0, 32767.0) as u16
        };
        (across(x, self.left, width), across(y, self.top, height))
    }

    /// The canvas point (`x`, `y`) in the desktop's pixels.
    fn desktop_point(&self, x: f64, y: f64) -> (i64, i64) {
        let [left, top, ..] = self.desktop;
        let at = |point: f64, start: f64| ((point - start) / self.scale).floor() as i64;
        (left + at(x, self.left), top + at(y, self.top))
    }
}

/// The corner and size of the guest's desktop.
pub fn desktop(snapshot: &Snapshot) -> [i64; 4] {
    let (width, height) = (snapshot.width as i64, snapshot.height as i64);
    [snapshot.x, snapshot.y, width, height]
}

#[derive(Default)]
pub struct Screen {
    pub snapshot: Option<Arc<Snapshot>>,
    pub metrics: Metrics,
    pub viewport: Option<Viewport>,
    scratch: Vec<u8>,
    /// What draws on the GPU alone, unless this PC's refused.
    uploads: Option<Uploads>,
    refused: bool,
}

pub type Shared = Rc<RefCell<Screen>>;

impl Screen {
    fn fit(&self) -> Option<Viewport> {
        let snapshot = self.snapshot.as_ref()?;
        let (width, height) = (snapshot.width as f64, snapshot.height as f64);
        if width == 0.0 || height == 0.0 {
            return None;
        }
        let (canvas_width, canvas_height) = (
            f64::from(self.metrics.width),
            f64::from(self.metrics.height),
        );
        let scale = (canvas_width / width).min(canvas_height / height);
        Some(Viewport {
            left: (canvas_width - width * scale) / 2.0,
            top: (canvas_height - height * scale) / 2.0,
            scale,
            desktop: desktop(snapshot),
        })
    }

    /// Where `frame` is on the canvas: its left and top, then its size.
    pub fn placed(&self, frame: &Frame) -> Option<[f64; 4]> {
        let origin = frame.origin().map(i64::from);
        Some((self.viewport?).placed(origin, [frame.width(), frame.height()]))
    }

    /// The guest's heads by number, with each one's origin and size.
    pub fn heads(&self) -> impl Iterator<Item = (u32, [i64; 2], [i64; 2])> {
        let frames = self.snapshot.iter().flat_map(|snapshot| &snapshot.frames);
        frames.filter(|frame| frame.width() > 0).map(|frame| {
            let size = [frame.width(), frame.height()].map(i64::from);
            (frame.head(), frame.origin().map(i64::from), size)
        })
    }

    /// The guest head nearest the canvas point (`x`, `y`), with the point in
    /// that head's pixels, kept within it.
    pub fn head_position(&self, x: f64, y: f64) -> Option<(u32, u32, u32)> {
        self.head_through(&self.viewport?, x, y)
    }

    /// As `head_position`, for the point (`x`, `y`) of `viewport`.
    pub fn head_through(&self, viewport: &Viewport, x: f64, y: f64) -> Option<(u32, u32, u32)> {
        let (x, y) = viewport.desktop_point(x, y);
        let within = |at: i64, start: i64, size: i64| (at - start).clamp(0, size - 1);
        let distance = |&(_, [left, top], [width, height]): &(u32, [i64; 2], [i64; 2])| {
            let away = |at: i64, start, size| (at - start - within(at, start, size)).pow(2);
            away(x, left, width) + away(y, top, height)
        };
        let (head, [left, top], [width, height]) = self.heads().min_by_key(distance)?;
        Some((
            head,
            within(x, left, width) as u32,
            within(y, top, height) as u32,
        ))
    }

    /// Whether the canvas point (`x`, `y`) is on the guest's picture.
    pub fn shows(&self, x: f64, y: f64) -> bool {
        self.viewport.is_some_and(|viewport| {
            let (x, y) = viewport.desktop_point(x, y);
            self.heads().any(|(_, [left, top], [width, height])| {
                (left..left + width).contains(&x) && (top..top + height).contains(&y)
            })
        })
    }

    /// How many of this PC's pixels one of the guest's covers.
    pub fn magnification(&self) -> f64 {
        self.viewport.map_or(1.0, |v| v.scale) * f64::from(self.metrics.scale)
    }

    /// Returns whether the canvas's size changed since the last draw.
    pub fn draw(&mut self, context: &DrawContext<'_>) -> windows_canvas::Result<bool> {
        let metrics = Metrics {
            width: context.width,
            height: context.height,
            scale: context.scale(),
        };
        let resized = metrics != self.metrics;
        self.metrics = metrics;
        context.clear(ColorF::new(0.0, 0.0, 0.0, 1.0));
        self.viewport = self.fit();
        let Some(snapshot) = self.snapshot.clone() else {
            return Ok(resized);
        };
        self.prepare(context, &snapshot);
        for frame in &snapshot.frames {
            if frame.off() || frame.surface().is_none() || frame.width() == 0 {
                continue;
            }
            let Some(placed) = self.placed(frame) else {
                continue;
            };
            let [left, top, across, down] = placed;
            let [left, top, right, bottom] =
                [left, top, left + across, top + down].map(|edge| edge as f32);
            if let Some(uploads) = &mut self.uploads {
                let target = D2D_RECT_F {
                    left,
                    top,
                    right,
                    bottom,
                };
                if uploads.draw(context, frame, &target).is_ok() {
                    continue;
                }
                self.uploads = None;
                self.refused = true;
            }
            let (width, height, stride) = (frame.width(), frame.height(), frame.stride());
            let row = width as usize * 4;
            let pixels = if stride as usize == row {
                frame.pixels()
            } else {
                self.scratch.clear();
                for line in frame.pixels().chunks(stride as usize).take(height as usize) {
                    self.scratch.extend_from_slice(&line[..row]);
                }
                &self.scratch
            };
            let bitmap =
                context.create_bitmap_with_alpha(pixels, width, height, AlphaMode::Ignore)?;
            context.draw_bitmap(&bitmap, &Rect::new(left, top, right, bottom), 1.0);
        }
        Ok(resized)
    }

    /// Readies the GPU's own copies for the canvas's device.
    fn prepare(&mut self, context: &DrawContext<'_>, snapshot: &Snapshot) {
        if (self.uploads.as_ref()).is_some_and(|uploads| !uploads.serve(context)) {
            self.uploads = None;
        }
        if self.uploads.is_none() && !self.refused {
            self.uploads = Uploads::new(context).ok();
            self.refused = self.uploads.is_none();
        }
        if let Some(uploads) = &mut self.uploads {
            uploads.keep(|head| snapshot.frames.iter().any(|frame| frame.head() == head));
        }
    }
}
