//! The size a guest's image declares, read before anything decodes it: a
//! few bytes can declare more pixels than the host has memory for. The
//! agent sends PNG icons, and artwork as the player gives it, which on
//! Windows may be any image type; the host's decoders take any format by its
//! bytes, so a format whose size cannot be read exactly from a fixed header,
//! such as GIF, whose frames may outgrow its screen, or TIFF, is refused.

/// The longest side of an icon. The agent draws them at most 256 pixels
/// square, and a packaged application's logo is a file of its own.
pub const ICON_SIDE: u32 = 1024;
/// The longest side of a player's artwork, which can be several thousand
/// pixels square.
pub const ARTWORK_SIDE: u32 = 8192;

pub fn fits(bytes: &[u8], side: u32) -> bool {
    let size = match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', rest @ ..] => png(rest),
        [0xff, 0xd8, rest @ ..] => jpeg(rest).map(|(width, height)| (width.into(), height.into())),
        _ if bytes.get(..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") => {
            webp(&bytes[12..])
        }
        [b'B', b'M', ..] => bmp(bytes),
        _ => None,
    };
    size.is_some_and(|(width, height)| (1..=side).contains(&width) && (1..=side).contains(&height))
}

/// The first chunk is the header: 13 bytes, width and height first.
fn png(chunks: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| Some(u32::from_be_bytes(chunks.get(at..at + 4)?.try_into().ok()?));
    (word(0)? == 13 && chunks.get(4..8)? == b"IHDR").then_some((word(8)?, word(12)?))
}

/// The first chunk names the format: a lossy frame's header, a lossless
/// one's, or the extended format's canvas, which every frame lies within.
fn webp(chunks: &[u8]) -> Option<(u32, u32)> {
    let byte = |at: usize| chunks.get(at).copied().map(u32::from);
    let le = |at: usize, bytes: usize| -> Option<u32> {
        let mut value = 0;
        for index in 0..bytes {
            value |= byte(at + index)? << (8 * index);
        }
        Some(value)
    };
    match chunks.get(..4)? {
        b"VP8 " => {
            (chunks.get(11..14)? == [0x9d, 0x01, 0x2a]).then_some(())?;
            Some((le(14, 2)? & 0x3fff, le(16, 2)? & 0x3fff))
        }
        b"VP8L" => {
            (byte(8)? == 0x2f).then_some(())?;
            let bits = le(9, 4)?;
            Some(((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1))
        }
        b"VP8X" => Some((le(12, 3)? + 1, le(15, 3)? + 1)),
        _ => None,
    }
}

/// The information header after the file's: the core header's 16-bit size,
/// or a later one's 32-bit width and height, negative for a top-down image.
fn bmp(bytes: &[u8]) -> Option<(u32, u32)> {
    let field = |at: usize, size: usize| bytes.get(at..at + size);
    let word = |at: usize| Some(i32::from_le_bytes(field(at, 4)?.try_into().ok()?));
    match word(14)? {
        12 => {
            let half = |at: usize| Some(u16::from_le_bytes(field(at, 2)?.try_into().ok()?).into());
            Some((half(18)?, half(20)?))
        }
        40 | 52 | 56 | 108 | 124 => {
            let width = u32::try_from(word(18)?).ok()?;
            Some((width, word(22)?.unsigned_abs()))
        }
        _ => None,
    }
}

/// The one frame header before the first scan. A JPEG that declares more
/// images after its own, as an MPO does in its MPF segment, is refused,
/// since the decoder may show any of them.
fn jpeg(mut segments: &[u8]) -> Option<(u16, u16)> {
    let mut frame = None;
    loop {
        let [0xff, marker, rest @ ..] = segments else {
            return None;
        };
        if *marker == 0xff {
            // A fill byte before a marker.
            segments = &segments[1..];
            continue;
        }
        segments = rest;
        match *marker {
            0xd8 | 0xd9 | 0x01 | 0xd0..=0xd7 => return None,
            0xda => return frame,
            marker => {
                let length = usize::from(u16::from_be_bytes(segments.get(..2)?.try_into().ok()?));
                let body = segments.get(2..length)?;
                match marker {
                    0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                        let [_, height_high, height_low, width_high, width_low, ..] = *body else {
                            return None;
                        };
                        let size = (
                            u16::from_be_bytes([width_high, width_low]),
                            u16::from_be_bytes([height_high, height_low]),
                        );
                        if frame.replace(size).is_some() {
                            return None;
                        }
                    }
                    0xe2 if body.starts_with(b"MPF\0") => return None,
                    _ => {}
                }
                segments = &segments[length..];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_image_of_a_known_format_within_the_side_fits() {
        let png = |width: u32, height: u32| {
            let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            bytes.extend(width.to_be_bytes());
            bytes.extend(height.to_be_bytes());
            bytes
        };
        assert!(fits(&png(256, 256), ICON_SIDE));
        assert!(!fits(&png(256, 1025), ICON_SIDE));
        assert!(!fits(&png(0, 1), ICON_SIDE));
        assert!(!fits(&png(1, 1)[..20], ICON_SIDE));

        let jpeg = |app: &[u8], width: u16, height: u16| {
            let mut bytes = vec![0xff, 0xd8, 0xff, 0xe2];
            bytes.extend((app.len() as u16 + 2).to_be_bytes());
            bytes.extend(app);
            bytes.extend([0xff, 0xff, 0xc2, 0, 11, 8]);
            bytes.extend(height.to_be_bytes());
            bytes.extend(width.to_be_bytes());
            bytes.extend([1, 1, 0x11, 0, 0xff, 0xda]);
            bytes
        };
        assert!(fits(&jpeg(b"ICC_PROFILE\0", 3000, 3000), ARTWORK_SIDE));
        assert!(!fits(&jpeg(b"ICC_PROFILE\0", 8193, 3000), ARTWORK_SIDE));
        assert!(!fits(&jpeg(b"MPF\0", 300, 300), ARTWORK_SIDE));
        let mut two = jpeg(b"", 300, 300);
        two.truncate(two.len() - 2);
        two.extend([
            0xff, 0xc0, 0, 11, 8, 0x40, 0, 0x40, 0, 1, 1, 0x11, 0, 0xff, 0xda,
        ]);
        assert!(!fits(&two, ARTWORK_SIDE));
        assert!(!fits(b"GIF89a\x01\0\x01\0", ARTWORK_SIDE));

        let webp = |chunk: &[u8], header: &[u8]| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            bytes.extend(chunk);
            bytes.extend([0; 4]);
            bytes.extend(header);
            bytes
        };
        let lossy = |width: u16, height: u16| {
            let mut header = vec![0, 0, 0, 0x9d, 0x01, 0x2a];
            header.extend(width.to_le_bytes());
            header.extend(height.to_le_bytes());
            webp(b"VP8 ", &header)
        };
        assert!(fits(&lossy(640, 640), ARTWORK_SIDE));
        assert!(!fits(&lossy(640, 9000), ARTWORK_SIDE));
        let lossless = (1000 - 1) | (2000 - 1) << 14;
        let mut header = vec![0x2f];
        header.extend(u32::to_le_bytes(lossless));
        assert!(fits(&webp(b"VP8L", &header), ARTWORK_SIDE));
        assert!(!fits(&webp(b"VP8L", &header), ICON_SIDE));
        let canvas = |width: u32, height: u32| {
            let mut header = vec![0; 4];
            header.extend(&(width - 1).to_le_bytes()[..3]);
            header.extend(&(height - 1).to_le_bytes()[..3]);
            webp(b"VP8X", &header)
        };
        assert!(fits(&canvas(300, 300), ARTWORK_SIDE));
        assert!(!fits(&canvas(300, 1 << 20), ARTWORK_SIDE));

        let bmp = |header: u32, width: i32, height: i32| {
            let mut bytes = b"BM".to_vec();
            bytes.extend([0; 12]);
            bytes.extend(header.to_le_bytes());
            bytes.extend(width.to_le_bytes());
            bytes.extend(height.to_le_bytes());
            bytes
        };
        assert!(fits(&bmp(40, 500, -500), ARTWORK_SIDE));
        assert!(!fits(&bmp(124, 500, i32::MIN), ARTWORK_SIDE));
        assert!(!fits(&bmp(40, -500, 500), ARTWORK_SIDE));
        assert!(!fits(&bmp(64, 500, 500), ARTWORK_SIDE));
        let mut core = b"BM".to_vec();
        core.extend([0; 12]);
        core.extend([12, 0, 0, 0, 0x10, 0, 0x10, 0]);
        assert!(fits(&core, ICON_SIDE));
    }
}
