use crate::base64;
use serde_json::{Value, json};
use std::borrow::Cow;

/// Packed RGB pixels.
pub struct Picture {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Coordinates {
    pub display: (u32, u32),
    image: (u32, u32),
}

const NEED_SCREENSHOT: &str = "Take a full-screen screenshot on this connection.";

pub fn pixels(last: Option<Coordinates>) -> Result<(u32, u32), String> {
    Ok(last.ok_or(NEED_SCREENSHOT)?.image)
}

/// Vision models scale larger images down, which would shift reported click
/// coordinates.
const SIDE: f64 = 1568.0;
const PIXELS: f64 = 1_150_000.0;

fn fit(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width), f64::from(height));
    let scale = (SIDE / w.max(h)).min((PIXELS / (w * h)).sqrt()).min(1.0);
    let side = |length: f64| ((length * scale).round() as u32).max(1);
    (side(w), side(h))
}

pub(crate) fn resample(
    picture: &Picture,
    source: (u32, u32, u32, u32),
    size: (u32, u32),
) -> Vec<u8> {
    let (left, top, width, height) = source;
    let span = |index: u32, count: u32, length: u32, start: u32| {
        let at =
            |index: u32| start + (u64::from(index) * u64::from(length) / u64::from(count)) as u32;
        let first = at(index);
        first..at(index + 1).max(first + 1)
    };
    let stride = picture.width as usize * 3;
    let mut rgb = Vec::with_capacity(size.0 as usize * size.1 as usize * 3);
    for y in 0..size.1 {
        let rows = span(y, size.1, height, top);
        for x in 0..size.0 {
            let columns = span(x, size.0, width, left);
            let mut sum = [0u64; 3];
            for row in rows.clone() {
                let line = &picture.rgb[row as usize * stride..][..stride];
                for pixel in line[columns.start as usize * 3..columns.end as usize * 3].chunks(3) {
                    for (total, &value) in sum.iter_mut().zip(pixel) {
                        *total += u64::from(value);
                    }
                }
            }
            let count = u64::from(rows.end - rows.start) * u64::from(columns.end - columns.start);
            rgb.extend(sum.map(|total| (total / count) as u8));
        }
    }
    rgb
}

fn sent(
    picture: &Picture,
    source: (u32, u32, u32, u32),
    size: (u32, u32),
    note: &str,
) -> Vec<Value> {
    let rgb = match source == (0, 0, picture.width, picture.height)
        && size == (picture.width, picture.height)
    {
        true => Cow::Borrowed(&picture.rgb),
        false => Cow::Owned(resample(picture, source, size)),
    };
    let png = thufur_vmm_protocol::png::from_rgb(&rgb, size.0, size.1);
    vec![
        json!({"type": "image", "data": base64::encode(&png), "mimeType": "image/png"}),
        json!({"type": "text", "text": format!("{}×{} pixels{note}.", size.0, size.1)}),
    ]
}

pub fn screenshot(
    picture: &Picture,
    arguments: &Value,
    last: Option<Coordinates>,
) -> Result<(Vec<Value>, Coordinates), String> {
    let scale = match arguments["scale"].as_f64() {
        None => 1.0,
        Some(scale) if (0.25..=1.0).contains(&scale) => scale,
        Some(_) => return Err("scale must be from 0.25 to 1".into()),
    };
    let fit = |width, height| {
        let (width, height) = fit(width, height);
        let side = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
        (side(width), side(height))
    };
    let (width, height) = (picture.width, picture.height);
    let display = (width, height);
    if arguments["region"].is_null() {
        let image = fit(width, height);
        let note = if image == display {
            String::new()
        } else {
            format!(", scaled from {width}×{height}")
        };
        let content = sent(picture, (0, 0, width, height), image, &note);
        return Ok((content, Coordinates { display, image }));
    }
    let last = last
        .filter(|c| c.display == display)
        .ok_or(NEED_SCREENSHOT)?;
    let [x0, y0, x1, y1] = serde_json::from_value::<[f64; 4]>(arguments["region"].clone())
        .map_err(|_| "region requires four numbers (left, top, right, bottom)")?;
    let bounds = |start, end, length: u32, pixels: u32| {
        let length = f64::from(length);
        let place = |v: f64| (v * length / f64::from(pixels)).clamp(0.0, length) as u32;
        (place(start), place(end))
    };
    let (left, right) = bounds(x0, x1, width, last.image.0);
    let (top, bottom) = bounds(y0, y1, height, last.image.1);
    if right <= left || bottom <= top {
        return Err("region must cover at least one display pixel".into());
    }
    let source = (left, top, right - left, bottom - top);
    let note = format!(
        " of region {x0},{y0} to {x1},{y1}. Pointer coordinates use {}×{} pixels",
        last.image.0, last.image.1
    );
    Ok((sent(picture, source, fit(source.2, source.3), &note), last))
}

pub fn window_picture(picture: &Picture) -> Vec<Value> {
    let whole = (0, 0, picture.width, picture.height);
    let note = " of the window. Pointer coordinates use the last full-screen screenshot";
    sent(picture, whole, fit(picture.width, picture.height), note)
}

#[test]
fn regions_use_full_screen_pixels() {
    let mut picture = Picture {
        rgb: vec![0; 32 * 16 * 3],
        width: 32,
        height: 16,
    };
    let region = json!({"region": [2, 1, 6, 3]});
    assert!(screenshot(&picture, &region, None).is_err());
    let (_, full) = screenshot(&picture, &json!({"scale": 0.5}), None).unwrap();
    let invalid = json!({"region": [2, null, 1, 6, 3]});
    assert!(screenshot(&picture, &invalid, Some(full)).is_err());
    let (crop, last) = screenshot(&picture, &region, Some(full)).unwrap();
    let png = base64::decode(crop[0]["data"].as_str().unwrap()).unwrap();
    assert_eq!(thufur_vmm_protocol::png::size(&png), Some((8, 4)));
    assert_eq!(pixels(Some(last)).unwrap(), (16, 8));
    picture.width = 16;
    assert!(screenshot(&picture, &region, Some(last)).is_err());
}
