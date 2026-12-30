pub fn rgb_from_bgra(pixels: &[u8], width: u32, height: u32, stride: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for row in pixels.chunks(stride).take(height as usize) {
        for pixel in row[..width as usize * 4].chunks(4) {
            rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
        }
    }
    rgb
}

/// Only decodes PNGs written by [`from_rgb`].
pub fn to_rgb(png: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let (width, height) = size(png)?;
    if png.get(24..29)? != [8, 2, 0, 0, 0] {
        return None;
    }
    let length = u32::from_be_bytes(png.get(33..37)?.try_into().ok()?) as usize;
    if png.get(37..41)? != b"IDAT" {
        return None;
    }
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib(png.get(41..41 + length)?).ok()?;
    let row = width as usize * 3;
    if raw.len() != (row + 1) * height as usize {
        return None;
    }
    let mut rgb = Vec::with_capacity(row * height as usize);
    for line in raw.chunks(row + 1) {
        if line[0] != 0 {
            return None;
        }
        rgb.extend_from_slice(&line[1..]);
    }
    Some((rgb, width, height))
}

pub fn size(png: &[u8]) -> Option<(u32, u32)> {
    let (&[width, height], _) = png.get(16..24)?.as_chunks::<4>() else {
        return None;
    };
    Some((u32::from_be_bytes(width), u32::from_be_bytes(height)))
}

pub fn from_rgb(pixels: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 3;
    // Each row starts with filter type 0, none.
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for line in pixels.chunks(row) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::new();
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    // Eight bits per sample, truecolor, deflate, adaptive filtering, no
    // interlace.
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &header);
    chunk(
        &mut png,
        b"IDAT",
        &miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6),
    );
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    #[test]
    fn to_rgb_reads_what_from_rgb_writes() {
        let rgb: Vec<u8> = (0..2 * 3 * 3).collect();
        assert_eq!(
            super::to_rgb(&super::from_rgb(&rgb, 3, 2)),
            Some((rgb, 3, 2))
        );
    }
}
