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

pub fn pixels(last: Option<Coordinates>) -> Result<(u32, u32), String> {
    last.map(|c| c.image)
        .ok_or_else(|| "Take a full-screen screenshot and reuse the same MCP connection.".into())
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

pub fn screenshot_window(arguments: &Value) -> Result<Option<u64>, String> {
    let Some(window) = arguments.get("window") else {
        return Ok(None);
    };
    if ["scale", "region", "relative"]
        .iter()
        .any(|key| arguments.get(key).is_some())
    {
        return Err("window cannot be combined with scale, region or relative".into());
    }
    let id = window
        .as_u64()
        .ok_or("window must be a nonnegative integer")?;
    Ok(Some(id))
}

pub fn screenshot(
    picture: &Picture,
    arguments: &Value,
    last: Option<Coordinates>,
) -> Result<(Vec<Value>, Option<Coordinates>), String> {
    let scale = arguments
        .get("scale")
        .map_or(Some(1.0), Value::as_f64)
        .filter(|s| (0.25..=1.0).contains(s))
        .ok_or("scale must be from 0.25 to 1")?;
    let fit = |width, height| {
        let (width, height) = fit(width, height);
        let side = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
        (side(width), side(height))
    };
    let (width, height) = (picture.width, picture.height);
    let display = (width, height);
    let Some(region) = arguments.get("region") else {
        if arguments.get("relative").is_some() {
            return Err("relative requires a region".into());
        }
        let image = fit(width, height);
        let note = if image == display {
            String::new()
        } else {
            format!(", scaled from {width}×{height}")
        };
        let content = sent(picture, (0, 0, width, height), image, &note);
        return Ok((content, Some(Coordinates { display, image })));
    };
    let edges = serde_json::from_value::<[f64; 4]>(region.clone())
        .map_err(|_| "region requires four numbers (left, top, right, bottom)")?;
    let relative = arguments
        .get("relative")
        .map_or(Some(false), Value::as_bool)
        .ok_or("relative must be a boolean")?;
    let (across, down) = if relative {
        if !edges.iter().all(|v| (0.0..=1.0).contains(v)) {
            return Err("relative region coordinates must be from 0 to 1".into());
        }
        (1, 1)
    } else {
        pixels(last.filter(|c| c.display == display))?
    };
    let bounds = |start, end, length: u32, pixels: u32| {
        let length = f64::from(length);
        let place = |v: f64| (v * length / f64::from(pixels)).clamp(0.0, length) as u32;
        (place(start), place(end))
    };
    let [x0, y0, x1, y1] = edges;
    let (left, right) = bounds(x0, x1, width, across);
    let (top, bottom) = bounds(y0, y1, height, down);
    if right <= left || bottom <= top {
        return Err("region must cover at least one display pixel".into());
    }
    let source = (left, top, right - left, bottom - top);
    let note = if relative {
        format!(" of relative region {x0},{y0} to {x1},{y1}. Pointer coordinates unchanged")
    } else {
        format!(" of region {x0},{y0} to {x1},{y1}. Pointer coordinates use {across}×{down} pixels")
    };
    Ok((sent(picture, source, fit(source.2, source.3), &note), None))
}

pub fn window_picture(picture: &Picture) -> Vec<Value> {
    let whole = (0, 0, picture.width, picture.height);
    let note = " of the window. Pointer coordinates use the last full-screen screenshot";
    sent(picture, whole, fit(picture.width, picture.height), note)
}

#[test]
fn regions_preserve_pointer_coordinates() {
    let mut picture = Picture {
        rgb: vec![0; 32 * 16 * 3],
        width: 32,
        height: 16,
    };
    picture.rgb[(2 * 32 + 4) * 3] = 255;
    let relative = json!({"region": [0.125, 0.125, 0.375, 0.375], "relative": true});
    let (crop, update) = screenshot(&picture, &relative, None).unwrap();
    assert!(update.is_none());
    let png = base64::decode(crop[0]["data"].as_str().unwrap()).unwrap();
    let (rgb, width, height) = thufur_vmm_protocol::png::to_rgb(&png).unwrap();
    assert_eq!((width, height, rgb[0]), (8, 4, 255));
    let region = json!({"region": [2, 1, 6, 3]});
    assert!(screenshot(&picture, &region, None).is_err());
    let (_, full) = screenshot(&picture, &json!({"scale": 0.5}), None).unwrap();
    assert_eq!(pixels(full).unwrap(), (16, 8));
    let (absolute, update) = screenshot(&picture, &region, full).unwrap();
    assert_eq!(absolute[0], crop[0]);
    assert!(update.is_none());
    picture.width = 16;
    assert!(screenshot(&picture, &region, full).is_err());
}

#[test]
fn invalid_screenshot_options() {
    let picture = Picture {
        rgb: vec![0; 12],
        width: 2,
        height: 2,
    };
    let (_, full) = screenshot(&picture, &json!({}), None).unwrap();
    for args in [
        json!({"scale": null}),
        json!({"region": null}),
        json!({"region": [0, null, 0, 1, 1]}),
        json!({"relative": true}),
        json!({"relative": null, "region": [0, 0, 1, 1]}),
        json!({"relative": true, "region": [0, 0, 200, 100]}),
        json!({"relative": true, "region": [0.5, 0, 0.5, 1]}),
    ] {
        assert!(screenshot(&picture, &args, full).is_err(), "{args}");
    }
    assert!(screenshot_window(&json!({"window": null})).is_err());
    assert!(screenshot_window(&json!({"window": 1, "scale": 0.5})).is_err());
    assert!(screenshot_window(&json!({"window": 1, "region": [0, 0, 1, 1]})).is_err());
}
