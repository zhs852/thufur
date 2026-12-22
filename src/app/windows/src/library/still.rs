//! The still of the selected machine's screen on its page.
use super::{Library, Message};
use crate::app::shared;
use std::time::Duration;
use thufur_manager::{config::bundle, session::Status};
use uuid::Uuid;
use windows_reactor::*;

/// How often the still follows a running machine's screen. The console
/// shows it live; the still only tells the machines apart.
const STILL: Duration = Duration::from_secs(10);
const FIRST_STILL: Duration = Duration::from_secs(1);
const STILL_HEIGHT: f32 = 360.0;
const STILL_RADIUS: f32 = 4.0;

#[derive(Default)]
pub(super) enum Still {
    #[default]
    None,
    Saved(Uuid, EncodedImage),
    Live(Uuid, Option<EncodedImage>),
}

impl Library {
    pub(super) fn follow_still(&mut self, context: &ComponentContext<Self>) {
        let Some(view) = self.selected_machine() else {
            self.still = Still::None;
            self.capture = None;
            return;
        };
        let (id, status, path) = (
            view.machine.config.id,
            view.state.status,
            view.machine.path.clone(),
        );
        match status {
            Status::Saved => {
                if !matches!(self.still, Still::Saved(shown, _) if shown == id) {
                    self.still = std::fs::read(path.join(bundle::SAVED_PREVIEW))
                        .ok()
                        .and_then(|png| rounded(&png))
                        .map_or_default(|png| Still::Saved(id, EncodedImage::new(png)));
                }
                self.capture = None;
            }
            status if status.active() => {
                if !matches!(self.still, Still::Live(shown, _) if shown == id) {
                    self.still = Still::Live(id, None);
                    self.take_still(context);
                }
            }
            _ => {
                self.still = Still::None;
                self.capture = None;
            }
        }
    }

    pub(super) fn take_still(&mut self, context: &ComponentContext<Self>) {
        let Still::Live(id, _) = self.still else {
            return;
        };
        if self.capturing {
            return;
        }
        self.capturing = true;
        self.capture = None;
        let _ = context.spawn_background(move |_| {
            let preview = shared().manager.preview(id);
            let png = preview.filter(|p| p.width > 0 && p.height > 0);
            let png = png.and_then(|preview| preview.png().ok());
            Message::Captured(id, png.and_then(|png| rounded(&png)))
        });
    }

    pub(super) fn captured(
        &mut self,
        id: Uuid,
        preview: Option<Vec<u8>>,
        context: &ComponentContext<Self>,
    ) {
        self.capturing = false;
        if !matches!(self.still, Still::Live(shown, _) if shown == id) {
            // The machine shown now found the capture busy.
            self.take_still(context);
            return;
        }
        let next = if preview.is_some() {
            STILL
        } else {
            FIRST_STILL
        };
        if let Some(png) = preview {
            self.still = Still::Live(id, Some(EncodedImage::new(png)));
        }
        self.capture = Some(context.set_timeout(next, Message::Capture));
    }

    pub(super) fn still_view(&self, status: Status) -> Option<View> {
        let (Still::Saved(_, png) | Still::Live(_, Some(png))) = &self.still else {
            return None;
        };
        let still = Image::new()
            .source_data(png.clone())
            .stretch(Stretch::Uniform)
            .max_height(f64::from(STILL_HEIGHT))
            .opacity(if matches!(status, Status::Paused | Status::Saved) {
                0.6
            } else {
                1.0
            });
        Some(still.into())
    }
}

/// The still with its corners cut away, since a Border does not clip an
/// Image to its rounded corners.
fn rounded(png: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    let samples = info.color_type.samples();
    if samples < 3 {
        return None;
    }
    let (width, height) = (info.width as f32, info.height as f32);
    let radius = height * STILL_RADIUS / STILL_HEIGHT;
    let mut rgba = Vec::with_capacity(info.width as usize * info.height as usize * 4);
    for (i, pixel) in pixels[..info.buffer_size()]
        .chunks_exact(samples)
        .enumerate()
    {
        let x = (i % info.width as usize) as f32 + 0.5;
        let y = (i / info.width as usize) as f32 + 0.5;
        let dx = (radius - x).max(x - width + radius).max(0.0);
        let dy = (radius - y).max(y - height + radius).max(0.0);
        let alpha = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], (alpha * 255.0) as u8]);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, info.width, info.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}
