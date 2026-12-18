//! The SVGA2 and SVGA3 paths that Windows XP-era drivers take: capabilities,
//! surface transfers, fixed-function and SM3 draws, wide and antialiased
//! lines, presentation, screen objects and Metal-to-Metal restore, also of
//! the format 1 SVGA3 state.
#[path = "../../paths.rs"]
pub mod paths;
use std::fs;
use thufur_device_host::{Guest, H, Options, State, W, bytes, reports, wait};

const VRAM: u64 = 0xe000_0000;
const TRANSFER: u64 = 0xa0_0000;
/// The texture's quadrants, as A8R8G8B8.
const TEXELS: [u32; 4] = [0xffff_0000, 0xff00_ff00, 0xff00_00ff, 0xffff_ffff];
/// What fixed-function modulation multiplies each B, G, R, A channel by.
const DIFFUSE: [u32; 4] = [51, 102, 204, 128];
const IDENTITY: [u32; 16] = {
    let mut matrix = [0; 16];
    let mut i = 0;
    while i < 16 {
        matrix[i] = 0x3f80_0000;
        i += 5;
    }
    matrix
};
/// Packed outputs o2/o3 are indexed; o4 has only xy and o5 is undeclared.
#[rustfmt::skip]
const VS: [u32; 52] = [
    0xfffe0300, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x80000005, 0x900f0001,
    0x0200001f, 0x80000000, 0xe00f0000, 0x0200001f, 0x80000004, 0xe00f0001, 0x0200001f,
    0x80000005, 0xe0030002, 0x0200001f, 0x8000000a, 0xe00c0002, 0x0200001f, 0x80010005,
    0xe00f0003, 0x0200001f, 0x80020005, 0xe0030004, 0x0200001f, 0x80030005, 0xe00f0006,
    0x05000051, 0xa00f0000, 0x3f800000, 0x3f800000, 0x3f800000, 0x3f800000, 0x02000001,
    0xe00f0000, 0x90e40000, 0x02000001, 0xe00f0001, 0xa0e40000, 0x02000001, 0xe00f0002,
    0x90e40001, 0x0200001b, 0xf0e40800, 0xf0e40000, 0x03000001, 0xe00f2002, 0xf0e40800,
    0x90e40001, 0x0000001d, 0x0000ffff,
];
/// Predicate initialization spans ordinary and conditional calls, a loop
/// and an IF merge.
#[rustfmt::skip]
const PS: [u32; 98] = [
    0xffff0300, 0x0200001f, 0x80000005, 0x90030000, 0x0200001f, 0x8000000a, 0x900c0000,
    0x0200001f, 0x90000000, 0xa00f0800, 0x05000051, 0xa00f0000, 0x3f000000, 0x3e800000,
    0x3f400000, 0, 0x05000051, 0xa00f0001, 0x3e800000, 0x3f000000, 0x3f400000, 0x3f000000,
    0x05000030, 0xf00f0001, 0, 0, 0, 0, 0x0200002f, 0xe00f0800, 0x00000001, 0x02000001,
    0x800c0000, 0x90e40000, 0x02000001, 0x80020000, 0xa0ff0000, 0x0301005e, 0xb0011000,
    0x90000000, 0xa0000000, 0x13000001, 0x80010000, 0xb0001000, 0xa0aa0000, 0x01000019,
    0xa0e41000, 0x01000028, 0xb0001000, 0x0300005f, 0x800f0001, 0x80e40000, 0xa0e40800,
    0x0000002b, 0x13000001, 0x80010000, 0xbd001000, 0xa0550000, 0x03000042, 0x800f0002,
    0x80e40000, 0xa0e40800, 0x13000001, 0x800f0800, 0xb0001000, 0x80e40001, 0x13000001,
    0x800f0800, 0xbd001000, 0x80e40002, 0x02000001, 0x800f0801, 0xa0e40001, 0x0000001c,
    0x0100001e, 0xa0e41000, 0x0200001a, 0xa0e41001, 0xb0001000, 0x0200001a, 0xa0e41001,
    0xbd001000, 0x0000001c, 0x0100001e, 0xa0e41001, 0x03000005, 0x80020003, 0x90550000,
    0xa0000000, 0x01000026, 0xf0e40000, 0x03000002, 0x80020000, 0x80550000, 0x80550003,
    0x00000027, 0x0000001c, 0x0000ffff,
];

/// Writes red only right of the middle, where the texture coordinate passes
/// 0.6, and leaves the left without color.
#[rustfmt::skip]
const RIGHT_ONLY: [u32; 24] = [
    0xffff0300, 0x0200001f, 0x80000005, 0x90030000, 0x05000051, 0xa00f0000, 0x3f19999a, 0,
    0, 0, 0x05000051, 0xa00f0001, 0x3f800000, 0, 0, 0x3f800000, 0x02010029, 0x90000000,
    0xa0000000, 0x02000001, 0x800f0800, 0xa0e40001, 0x0000002b, 0x0000ffff,
];

/// Compares a D16 texture's depth, 0.5, with 0.4 in the vertex program and
/// colours by the result: white, where reading the depth would give grey.
#[rustfmt::skip]
const COMPARING_VS: &[u32] = &[
    0xfffe0300, 0x0200001f, 0x80000000, 0x900f0000, 0x0200001f, 0x80000000, 0xe00f0000,
    0x0200001f, 0x8000000a, 0xe00f0001, 0x0200001f, 0x90000000, 0xa00f0800, 0x05000051,
    0xa00f0000, 0x3f000000, 0x3f000000, 0x3ecccccd, 0, 0x0300005f, 0x800f0000, 0xa0e40000,
    0xa0e40800, 0x02000001, 0xe00f0000, 0x90e40000, 0x02000001, 0xe00f0001, 0x80e40000,
    0x0000ffff,
];
/// Writes the interpolated colour.
const COLOR_PS: [u32; 8] = [
    0xffff0300, 0x0200001f, 0x8000000a, 0x900f0000, 0x02000001, 0x800f0800, 0x90e40000, 0xffff,
];

fn options(svga3: bool) -> Options {
    Options {
        svga3,
        displays: 2,
        ..Options::default()
    }
}

/// Capabilities the VMware drivers rely on.
fn capabilities(guest: &Guest) {
    for (cap, value) in [
        (18, 16),
        (19, 16384),
        (20, 16384),
        (25, 65535),
        (27, 4096),
        (28, 4096),
        (63, 4),
        (77, 256),
    ] {
        assert_eq!(guest.cap(cap), value, "capability {cap}");
    }
    if guest.svga3 {
        // Four samples; optional counts stay private.
        assert_eq!((guest.cap(246), guest.cap(244)), (1, 1));
        assert!([245, 247, 258, 259].iter().all(|&cap| guest.cap(cap) == 0));
        return;
    }
    // Explicit records prevent a winsys from selecting implicit defaults.
    let count = guest.read32(0xf000_0080);
    assert!((4..256).contains(&count) && count.is_multiple_of(2));
    let words: Vec<u32> = (0..=count)
        .map(|i| guest.read32(0xf000_0080 + u64::from(i) * 4))
        .collect();
    assert_eq!(
        (words[1], words[2], words[3], words[count as usize]),
        (0x100, 0, 1, 0)
    );
    let rows: Vec<(u32, u32)> = words[2..count as usize]
        .chunks(2)
        .map(|row| (row[0], row[1]))
        .collect();
    assert!(rows.windows(2).all(|pair| pair[0].0 < pair[1].0));
    for cap in [13, 43, 82, 83] {
        assert!(rows.iter().any(|&(id, _)| id == cap), "record {cap}");
    }
    for (cap, value) in rows {
        assert_eq!(guest.cap(cap), value, "capability {cap}");
    }
}

/// Defines the context, target, texture and a triangle covering the target,
/// and returns its draw and vertices.
fn textured_triangle(guest: &Guest) -> (Vec<u32>, Vec<u8>) {
    guest.define(20, 2, W, H, 64);
    guest.define(21, 2, 2, 2, 32);
    guest.dma(21, 2, 2, 4, Some(&bytes(&TEXELS)));
    let vertices: Vec<u8> = [
        (-1.0, 1.0, 0.0, 0.0),
        (3.0, 1.0, 2.0, 0.0),
        (-1.0, -3.0, 0.0, 2.0),
    ]
    .into_iter()
    .flat_map(|(x, y, u, v): (f32, f32, f32, f32)| {
        let floats = [x, y, 0.5, 1.0, u + 0.1, v + 0.1];
        let mut vertex: Vec<u8> = floats.iter().flat_map(|f| f.to_le_bytes()).collect();
        vertex.extend(0x80cc_6633u32.to_le_bytes());
        vertex
    })
    .collect();
    let indices: Vec<u8> = [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
    for (sid, data) in [(22, &vertices), (23, &indices)] {
        guest.define(sid, 37, data.len() as u32, 1, 24);
        guest.dma(sid, data.len() as u32, 1, 1, Some(data));
    }
    guest.send(1045, &[1]);
    guest.send(1050, &[1, 2, 20, 0, 0]);
    guest.send(1055, &[1, 0, 0, W, H]);
    guest.send(1048, &[1, 0, 0x3f80_0000]);
    guest.send(
        1049,
        &[1, 1, 0, 2, 0, 3, 0, 5, 0, 9, 0, 35, 1, 43, 1, 47, 15],
    );
    // An enumeration's INVALID, as VMware's Windows 8.1 driver sends it,
    // leaves the state alone; a value past the enumeration still rejects.
    guest.send(1049, &[1, 36, 0, 29, 0x4_0000, 35, 0]);
    guest.rejects(1049, &[1, 35, 5], None);
    guest.send(1049, &[1, 35, 1]);
    for kind in [1, 2, 3] {
        guest.send(1047, &[&[1, kind][..], &IDENTITY].concat());
    }
    guest.send(1052, &[&[1, 4][..], &[0x3f80_0000; 4], &[0; 13]].concat());
    #[rustfmt::skip]
    guest.send(1051, &[
        1, 0, 1, 21, 0, 2, 4, 0, 3, 4, 0, 4, 2, 0, 5, 4, 0, 6, 4, 0, 7, 2, 0, 8, 3, 0, 9, 3,
        0, 10, 0, 0, 11, 1, 0, 12, 1, 1, 2, 1,
    ]);
    (triangle(), vertices)
}

/// The triangle's draw from its vertex and index surfaces.
fn triangle() -> Vec<u32> {
    let mut draw = vec![1, 3, 1];
    for (format, usage, offset) in [(3, 0, 0), (1, 5, 16), (4, 10, 24)] {
        draw.extend([format, 0, usage, 0, 22, offset, 28, 0, 0]);
    }
    draw.extend([1, 1, 23, 0, 2, 2, 0]);
    draw
}

/// Asserts that `pixels` show the texture, modulated by the diffuse colour
/// unless a shader program drew them.
fn textured(pixels: &[u8], programmed: bool) {
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % W, i as u32 / W);
        let texel = TEXELS[usize::from(y >= H / 2) * 2 + usize::from(x >= W / 2)].to_le_bytes();
        for channel in 0..4 {
            let mut expected = u32::from(texel[channel]);
            if !programmed {
                expected = (expected * DIFFUSE[channel] + 127) / 255;
            }
            assert!(
                u32::from(pixel[channel]).abs_diff(expected) <= 1,
                "{x},{y}: {pixel:?}"
            );
        }
    }
}

/// Draws into the target, then presents it to the host and reads it back
/// into VRAM.
fn draw_frame(guest: &Guest, draw: &[u32], programmed: bool) {
    guest.send(1057, &[1, 1, 0, 0, 0]);
    guest.send(1063, draw);
    let pixels = guest.dma(20, W, H, 4, None);
    textured(&pixels, programmed);
    let size = (W * H * 4) as usize;
    let previous = guest.read(VRAM, size);
    guest.send(1058, &[20, 0, 0, W, H, 0, 0]);
    assert_eq!(guest.read(VRAM, size), previous, "presentation wrote VRAM");
    guest.send(1068, &[0, 0, W, H]);
    let opaque: Vec<u8> = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[b, g, r, _]| [b, g, r, 0xff])
        .collect();
    assert_eq!(guest.read(VRAM, size), opaque);
}

/// Binds the SM3 programs; SVGA3 first rejects malformed pixel shaders.
fn programs(guest: &Guest) {
    if guest.svga3 {
        let incomplete: Vec<u32> = PS
            .iter()
            .map(|&w| if w == 0xbd00_1000 { 0xb000_1000 } else { w })
            .collect();
        let two_constants = [
            0xffff_0300,
            0x0300_0002,
            0x800f_0800,
            0xa0e4_0000,
            0xa0e4_0001,
            0xffff,
        ];
        for invalid in [&incomplete[..], &two_constants] {
            guest.rejects(1059, &[&[1, 0, 2][..], invalid].concat(), None);
        }
    }
    for (stage, code) in [(1, &VS[..]), (2, &PS[..])] {
        guest.send(1059, &[&[1, 0, stage][..], code].concat());
        guest.send(1061, &[1, stage, 0]);
    }
    guest.send(1062, &[1, 0, 2, 1, 2, 0, 0, 0]);
}

/// Triangles whose vertices, 65538, are more than 65535.
const REPEATS: u32 = 21846;

/// A pixel the shader leaves without color keeps the target's: drawn over the
/// textured frame with no depth or stencil writes, only the right half turns
/// red.
fn unwritten_color(guest: &Guest, draw: &[u32]) {
    guest.send(1059, &[&[1, 1, 2][..], &RIGHT_ONLY].concat());
    guest.send(1061, &[1, 2, 1]);
    // The triangle again and again, to more vertices than one primitive
    // range of points holds: the shader's first draw waits for its pipeline
    // on SVGA3, and a waiting draw is as large as any other.
    let indices: Vec<u8> = [0u16, 1, 2]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .cycle()
        .take(REPEATS as usize * 6)
        .collect();
    guest.define(24, 37, indices.len() as u32, 1, 24);
    guest.map_transfer(indices.len().div_ceil(4096) as u32);
    guest.dma(24, indices.len() as u32, 1, 1, Some(&indices));
    guest.map_transfer(2);
    let mut draw = draw.to_vec();
    let range = draw.len() - 7;
    (draw[range + 1], draw[range + 2]) = (REPEATS, 24);
    guest.send(1063, &draw);
    let pixels = guest.dma(20, W, H, 4, None);
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % W, i as u32 / W);
        if x >= W / 2 + 2 {
            assert_eq!(pixel, &[0, 0, 0xff, 0xff], "{x},{y}");
        } else if x + 2 < W / 2 {
            let texel = TEXELS[usize::from(y >= H / 2) * 2].to_le_bytes();
            assert!(
                pixel.iter().zip(texel).all(|(&a, b)| a.abs_diff(b) <= 1),
                "{x},{y}: {pixel:?}"
            );
        }
    }
    guest.send(1061, &[1, 2, 0]);
}

fn luminance(guest: &Guest, draw: &[u32]) {
    assert_ne!(guest.cap(42) & 1, 0);
    guest.define(26, 11, 2, 2, 32);
    guest.dma(26, 2, 2, 1, Some(&[85; 4]));
    guest.send(1051, &[1, 0, 1, 26]);
    guest.send(1063, draw);
    let pixels = guest.dma(20, W, H, 4, None);
    assert_eq!(pixels, [17, 34, 68, 128].repeat((W * H) as usize));
    guest.send(1051, &[1, 0, 1, 21]);
    guest.send(1041, &[26]);
}

/// A line three pixels wide, then an antialiased one, as GL drivers draw
/// them: without their last pixel. Both cross row 4's pixel centres, at
/// D3D9's integers, from x 1.25 to 6.25.
fn lines(guest: &Guest) {
    let vertices: Vec<u8> = [-0.6875f32, 0.5625]
        .into_iter()
        .flat_map(|x| {
            let floats = [x, 0., 0.5, 1.0, 0.1, 0.1];
            let mut vertex: Vec<u8> = floats.iter().flat_map(|f| f.to_le_bytes()).collect();
            vertex.extend(0x80cc_6633u32.to_le_bytes());
            vertex
        })
        .collect();
    guest.define(25, 37, vertices.len() as u32, 1, 24);
    guest.dma(25, vertices.len() as u32, 1, 1, Some(&vertices));
    let mut draw = vec![1, 3, 1];
    for (format, usage, offset) in [(3, 0, 0), (1, 5, 16), (4, 10, 24)] {
        draw.extend([format, 0, usage, 0, 25, offset, 28, 0, 0]);
    }
    draw.extend([3, 1, u32::MAX, 0, 0, 0, 0]);
    let texel = TEXELS[0].to_le_bytes();
    let color: [u8; 4] =
        std::array::from_fn(|c| ((u32::from(texel[c]) * DIFFUSE[c] + 127) / 255) as u8);
    let near = |pixel: &[u8], expected: &[u8]| {
        pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(*b) <= 1)
    };
    assert!(f32::from_bits(guest.cap(89)) >= 3.);
    guest.send(1049, &[1, 67, 0, 98, 3f32.to_bits()]);
    guest.send(1057, &[1, 1, 0, 0, 0]);
    guest.send(1063, &draw);
    let pixels = guest.dma(20, W, H, 4, None);
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % W, i as u32 / W);
        let drawn = (1..=5).contains(&x) && (3..=5).contains(&y);
        assert!(
            near(pixel, if drawn { &color } else { &[0; 4] }),
            "{x},{y}: {pixel:?}"
        );
    }
    if guest.cap(87) != 0 {
        // Coverage multiplies alpha alone, and the pixels the line covers
        // whole are colored.
        guest.send(1049, &[1, 98, 1f32.to_bits(), 89, 1]);
        guest.send(1057, &[1, 1, 0, 0, 0]);
        guest.send(1063, &draw);
        let pixels = guest.dma(20, W, H, 4, None);
        for x in 2..=5 {
            let at = ((4 * W + x) * 4) as usize;
            assert!(
                near(&pixels[at..at + 3], &color[..3]),
                "{x}: {:?}",
                &pixels[at..at + 4]
            );
        }
    }
    guest.send(1049, &[1, 98, 1f32.to_bits(), 89, 0]);
}

/// A vertex program's depth comparison.
fn vertex_comparison(guest: &Guest, draw: &[u32]) {
    guest.define(26, 8, 1, 1, 32);
    guest.dma(26, 1, 1, 2, Some(&0x8000u16.to_le_bytes()));
    guest.send(1059, &[&[1, 1, 1][..], COMPARING_VS].concat());
    guest.send(1059, &[&[1, 2, 2][..], &COLOR_PS].concat());
    guest.send(1061, &[1, 1, 1]);
    guest.send(1061, &[1, 2, 2]);
    guest.send(1051, &[1, 16, 1, 26]);
    guest.send(1057, &[1, 1, 0, 0, 0]);
    guest.send(1063, draw);
    let pixels = guest.dma(20, W, H, 4, None);
    assert!(pixels.iter().all(|&b| b == 0xff), "{pixels:?}");
    guest.send(1051, &[1, 16, 1, u32::MAX]);
    guest.send(1061, &[1, 1, 0]);
    guest.send(1061, &[1, 2, 0]);
}

/// Defines screen 0 with `flags`, its root at (-3, -2) and a backing store
/// in VRAM.
fn define_screen(guest: &Guest, flags: u32) {
    guest.fifo(&[
        34,
        40,
        0,
        flags,
        W,
        H,
        -3i32 as u32,
        -2i32 as u32,
        0xffff_fffe,
        0x1_0000,
        W * 4,
    ]);
}

/// Defines screen 0 and checks a blit through it.
fn screen_object(guest: &Guest) -> Vec<u8> {
    let base: Vec<u8> = [0x56, 0x34, 0x12, 0xff].repeat((W * H) as usize);
    define_screen(guest, 3);
    guest.write(VRAM + 0x1000, &base);
    guest.fifo(&[
        36,
        0xffff_fffe,
        0x1000,
        W * 4,
        0x1820,
        37,
        0,
        0,
        0,
        0,
        W,
        H,
        0,
    ]);
    blitted(guest, &base);
    base
}

/// Asserts that blitting screen 0 back to the GMRFB gives `expected`.
fn blitted(guest: &Guest, expected: &[u8]) {
    guest.write(VRAM + 0x1000, &vec![0; expected.len()]);
    guest.fifo(&[38, 0, 0, 0, 0, W, H, 0]);
    assert_eq!(guest.read(VRAM + 0x1000, expected.len()), expected);
}

fn lifecycle(svga3: bool) {
    let guest = Guest::new(options(svga3));
    guest.configure();
    // A rejected register write is reported for the machine's log, untraced,
    // and leaves the mode as it was.
    guest.reg(2, u32::MAX);
    assert!(
        reports()
            .iter()
            .any(|report| report.message == "SVGA register write rejected: bad width"),
        "{:?}",
        reports()
    );
    assert_eq!(guest.get(2), W);
    // vmwgfx reads TRACES and turns them off at start; the device has none
    // to turn on.
    assert_eq!(guest.get(45), 0);
    guest.reg(45, 0);
    guest.reg(45, 1);
    let reported = |detail: &str| {
        reports()
            .iter()
            .any(|report| report.detail.as_deref() == Some(detail))
    };
    assert!(!reported("bad register 45"));
    assert!(reported("traces unsupported 1"));
    capabilities(&guest);
    let (draw, vertices) = textured_triangle(&guest);
    draw_frame(&guest, &draw, false);
    luminance(&guest, &draw);
    lines(&guest);
    programs(&guest);
    draw_frame(&guest, &draw, true);
    unwritten_color(&guest, &draw);
    vertex_comparison(&guest, &draw);
    if !svga3 {
        // The FIFO is memory: commands decode with no doorbell or trap, and a
        // doorbell keeps BUSY up until they have.
        guest.post(&[30, 0x5a5a]);
        wait(|| guest.fifo_fence() == 0x5a5a);
        guest.fifo(&[30, 0x5a5b]);
        assert_eq!(guest.fifo_fence(), 0x5a5b);
    }
    if svga3 {
        // Pixels and query counts survive GPU queue chunks.
        guest.write(TRANSFER, &bytes(&[12, 0, 0]));
        guest.send(1065, &[1, 0]);
        let mut commands = Vec::new();
        for _ in 0..256 {
            commands.extend([1063, draw.len() as u32 * 4]);
            commands.extend(&draw);
        }
        guest.fifo(&commands);
        guest.send(1066, &[1, 0, 11, 0]);
        assert_eq!(guest.read(TRANSFER, 12), bytes(&[12, 1, 256 * W * H]));
        textured(&guest.dma(20, W, H, 4, None), true);
    }
    let size = (W * H * 4) as usize;
    let committed = guest.read(VRAM, size);
    guest.write(VRAM, &vec![0xa5; size]);
    guest.write(0x18_0000, b"retained RAM");
    let state = guest.save();

    let guest = Guest::restore(&state, options(svga3));
    assert_eq!(guest.read(0x18_0000, 12), b"retained RAM");
    assert_eq!(guest.read(VRAM, size), vec![0xa5; size]);
    guest.send(1068, &[0, 0, W, H]);
    assert_eq!(
        guest.read(VRAM, size),
        committed,
        "the presented frame was lost"
    );
    assert_eq!(guest.dma(22, vertices.len() as u32, 1, 1, None), vertices);
    draw_frame(&guest, &draw, true);
    guest.send(1046, &[1]);
    let base = screen_object(&guest);
    let state = guest.save();

    let guest = Guest::restore(&state, options(svga3));
    blitted(&guest, &base);
    // A legacy framebuffer update reaches the screen at its root offset.
    guest.write(VRAM, &[0xdc, 0xba, 0x98, 0xff]);
    guest.fifo(&[1, 0, 0, 1, 1]);
    let mut expected = base;
    let at = ((2 * W + 3) * 4) as usize;
    expected[at..at + 4].copy_from_slice(&[0xdc, 0xba, 0x98, 0xff]);
    blitted(&guest, &expected);
    // BLIT_SURFACE_TO_SCREEN takes the base image whatever its face and
    // mipmap words hold, which VMware's Linux driver leaves unset; SVGA3's
    // command buffer completes only if the device accepts it.
    guest.send(1069, &[20, 0x0280_7000, 0x40, 0, 0, W, H, 0, 0, 0, W, H]);
    if !svga3 {
        // A FIFO command's diagnostic names why it was rejected, which its
        // words alone do not say.
        guest.fifo(&[1041, 8, 99, 0]);
        let diagnostic = "SVGA command 1041 diagnostic: invalid destroy length";
        assert!(
            reports().iter().any(|report| report.message == diagnostic),
            "{:?}",
            reports()
        );
    }
    // A screen the guest blanks or deactivates is off, which a black
    // screen never says.
    for (flags, off) in [(3 | 8, true), (3 | 16, true), (3, false)] {
        define_screen(&guest, flags);
        assert_eq!(guest.off(0), off, "flags {flags:#x}");
    }
}

/// A backend that does not load is the device's error to report, and the
/// half-made device goes without freeing what it never allocated.
#[cfg(target_os = "macos")]
#[test]
fn a_backend_that_does_not_load_is_reported() {
    use thufur_device_host::refusal;
    let options = Options {
        backend: "/nonexistent/backend.dylib".into(),
        ..options(false)
    };
    let error = refusal(options).expect("no device starts");
    assert!(
        error.starts_with("Cannot load Thufur host backend"),
        "{error}"
    );
}

#[test]
#[ignore = "needs a backend: make check"]
fn svga2() {
    lifecycle(false);
}

#[test]
#[ignore = "needs a backend: make check"]
fn svga3() {
    lifecycle(true);
}

/// The SVGA3 device's format 1 state, saved once its programs drew the
/// textured triangle: restored, the target and the texture read back
/// through the backend, and the restored context draws the frame again
/// over a cleared target. Before the first release,
/// `THUFUR_WRITE_FIXTURES` saves it anew first, at zstd's level 19.
#[test]
#[ignore = "needs a backend: make check"]
fn a_format_1_svga3_device_continues() {
    let path = paths::root().join("tests/formats/1/svga3/device.state");
    if std::env::var_os("THUFUR_WRITE_FIXTURES").is_some() {
        let guest = Guest::new(options(true));
        guest.configure();
        textured_triangle(&guest);
        programs(&guest);
        draw_frame(&guest, &triangle(), true);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let state = guest.save().encode();
        fs::write(&path, zstd::bulk::compress(&state, 19).unwrap()).unwrap();
    }
    let state = zstd::stream::decode_all(fs::File::open(&path).unwrap()).unwrap();
    let state = State::decode(&state).unwrap();
    let guest = Guest::restore(&state, options(true));
    textured(&guest.dma(20, W, H, 4, None), true);
    assert_eq!(guest.dma(21, 2, 2, 4, None), bytes(&TEXELS));
    draw_frame(&guest, &triangle(), true);
}
