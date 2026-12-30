use std::io::Cursor;

pub use thufur_guest_protocol::message::{PNG, TEXT};
pub const HTML: &str = "text/html";
pub const RTF: &str = "text/rtf";

const MAX_PIXELS: u64 = 64 << 20;

pub fn text_from_utf16(units: &[u16]) -> Vec<u8> {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
        .replace("\r\n", "\n")
        .into_bytes()
}

pub fn text_to_utf16(text: &[u8]) -> Vec<u16> {
    let text = String::from_utf8_lossy(text).replace("\r\n", "\n");
    let mut units: Vec<u16> = text.replace('\n', "\r\n").encode_utf16().collect();
    units.push(0);
    units
}

/// The bytes before the first NUL, as Windows pads clipboard data.
pub fn trimmed(data: &[u8]) -> &[u8] {
    let end = data
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(data.len());
    &data[..end]
}

pub fn html_from_clipboard(data: &[u8]) -> Option<Vec<u8>> {
    let data = trimmed(data);
    let header = std::str::from_utf8(&data[..data.len().min(1024)]).ok()?;
    let offset = |name: &str| -> Option<i64> {
        let line = header.lines().find(|line| line.starts_with(name))?;
        line[name.len()..].trim().parse().ok()
    };
    let range = |start: Option<i64>, end: Option<i64>| match (start, end) {
        (Some(start), Some(end)) if 0 <= start && start <= end && end as usize <= data.len() => {
            Some(data[start as usize..end as usize].to_vec())
        }
        _ => None,
    };
    range(offset("StartHTML:"), offset("EndHTML:"))
        .or_else(|| range(offset("StartFragment:"), offset("EndFragment:")))
}

pub fn html_to_clipboard(html: &[u8]) -> Vec<u8> {
    const HEADER: usize = 105;
    let prefix = b"<html><body><!--StartFragment-->";
    let suffix = b"<!--EndFragment--></body></html>";
    let start_fragment = HEADER + prefix.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + suffix.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{HEADER:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER);
    let mut data = header.into_bytes();
    data.extend(prefix);
    data.extend(html);
    data.extend(suffix);
    data.push(0);
    data
}

/// Treats an all-zero alpha channel in a 32-bit DIB as opaque, as most Windows programs leave it.
pub fn png_from_dib(dib: &[u8]) -> Option<Vec<u8>> {
    let word = |at: usize| Some(u32::from_le_bytes(dib.get(at..at + 4)?.try_into().ok()?));
    let header = word(0)? as usize;
    let width = word(4)? as i32;
    let height = word(8)? as i32;
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = word(16)?;
    if header < 40 || width <= 0 || height == 0 || !matches!(bits, 24 | 32) {
        return None;
    }
    let (width, rows) = (width as usize, height.unsigned_abs() as usize);
    if (width as u64) * (rows as u64) > MAX_PIXELS {
        return None;
    }
    // BI_RGB, or BI_BITFIELDS with BGR masks after a 40-byte header.
    let pixels = match compression {
        0 => header,
        3 if header == 40 => header + 12,
        3 => header,
        _ => return None,
    };
    let stride = (width * usize::from(bits) / 8).div_ceil(4) * 4;
    let data = dib.get(pixels..pixels + stride * rows)?;
    let channels = usize::from(bits) / 8;
    let opaque = channels == 3 || data.chunks(4).all(|pixel| pixel.get(3) == Some(&0));
    let mut rgba = Vec::with_capacity(width * rows * 4);
    for row in 0..rows {
        // Bottom-up unless the height is negative.
        let source = if height > 0 { rows - 1 - row } else { row };
        let line = &data[source * stride..source * stride + width * channels];
        for pixel in line.chunks(channels) {
            let alpha = if opaque { 255 } else { pixel[3] };
            rgba.extend([pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    png(width as u32, rows as u32, &rgba)
}

pub fn png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// A PNG as a bottom-up 32-bit CF_DIB bitmap, the form every program reads.
pub fn dib_from_png(data: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = reader.info().size();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buffer).ok()?;
    let channels = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None,
    };
    let mut dib = Vec::with_capacity(40 + (width * height * 4) as usize);
    dib.extend(40u32.to_le_bytes());
    dib.extend((width as i32).to_le_bytes());
    dib.extend((height as i32).to_le_bytes());
    dib.extend(1u16.to_le_bytes());
    dib.extend(32u16.to_le_bytes());
    dib.extend([0; 24]);
    for row in buffer.chunks(frame.line_size).take(height as usize).rev() {
        for pixel in row[..width as usize * channels].chunks(channels) {
            let (red, green, blue, alpha) = match pixel {
                [gray] => (*gray, *gray, *gray, 255),
                [gray, alpha] => (*gray, *gray, *gray, *alpha),
                [red, green, blue] => (*red, *green, *blue, 255),
                [red, green, blue, alpha] => (*red, *green, *blue, *alpha),
                _ => return None,
            };
            dib.extend([blue, green, red, alpha]);
        }
    }
    Some(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_round_trip_between_png_and_dib() {
        let mut rgba = Vec::new();
        for n in 0..6u8 {
            rgba.extend([n * 40, 255 - n * 40, n, 128 + n]);
        }
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 3, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&rgba).unwrap();
        writer.finish().unwrap();
        let dib = dib_from_png(&png).unwrap();
        let back = png_from_dib(&dib).unwrap();
        let mut decoder = png::Decoder::new(Cursor::new(&back[..]));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(pixels, rgba);
        assert!(png_from_dib(&dib[..dib.len() - 1]).is_none());
    }
}
