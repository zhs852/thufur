//! The native extension as the Windows kernel driver uses it: fenced
//! packets on two contexts, a fault that stops only its own context,
//! paging between the segment and guest pages, segment primaries flipped
//! at VSync and paced while the host shows no display, a pointer, a window
//! head, saved state, and a driver releasing and reinstalling its channels.
mod d3d12;

use thufur_device_host::{
    Extension, FETCHED, Guest, H, Options, PASSED, Pipeline, SEGMENT, W, bytes, floats, paging,
    sm4, wait,
};
use thufur_driver_protocol::dx12::view_class::PLANE;
use thufur_driver_protocol::dx12::{
    HEAP_SPACE, Placement, Tiling, descriptor, indirect, source, typed,
};

const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const DRAW: [u32; 4] = [1152, 8, 3, 0];
/// Display source 0's registers.
const DISPLAY: u64 = 1024;
const PENDING: u64 = DISPLAY + 24;
const SHOWN: u64 = DISPLAY + 32;
/// 8x8 at 1 Hz, slow enough to see a flip wait for VSync.
const MODE: u64 = 8 | 8 << 16 | 1000 << 32;
const PITCH: u64 = 256;
/// Two primaries in the segment, each one colour.
const PRIMARIES: [(u64, [u8; 3]); 2] = [
    (0x1_0000, [0x12, 0x34, 0x56]),
    (0x2_0000, [0x78, 0x9a, 0xbc]),
];

fn options() -> Options {
    Options {
        displays: 2,
        ..Options::default()
    }
}

fn configure_tables(guest: &Guest) {
    guest.configure();
    for kind in [0, 1, 5] {
        guest.send(1091, &[kind, 0x140 + kind, 4096, 0, 0]);
    }
}

fn green_pipeline(guest: &Guest) -> Pipeline<'_> {
    configure_tables(guest);
    let p = Pipeline::new(guest, 0, 40, 0x500, 80);
    p.setup(GREEN);
    p
}

/// What a primary of `colour` shows: RGB rows.
fn shown(colour: [u8; 3]) -> Vec<u8> {
    let [b, g, r] = colour;
    [r, g, b].repeat(64)
}

/// Fills and pages segment memory to guest pages and back.
fn paged(e: &Extension) {
    let guest = e.guest;
    e.page(&paging(2, 0x1234_abcd, 0, 0, 0x1_0000, &[]));
    assert_eq!(guest.read(SEGMENT, 64), bytes(&[0x1234_abcd; 16]));
    let pages: Vec<u64> = (0..16).map(|i| 0x100_0000 + i * 4096).collect();
    e.page(&paging(1, 0, 1, 0, 0x1_0000, &pages));
    assert_eq!(
        guest.read(pages[0], 0x1_0000),
        bytes(&[0x1234_abcd; 0x4000])
    );
    guest.write(pages[0], &[0xa6; 0x1_0000]);
    e.page(&paging(1, 0, 0, 0, 0x1_0000, &pages));
    assert_eq!(guest.read(SEGMENT, 0x1_0000), vec![0xa6; 0x1_0000]);
}

/// Places both primaries, sets the mode, flips to the second, and turns the
/// display off and on again.
fn display(e: &Extension) {
    for (ident, (offset, colour)) in (201..).zip(PRIMARIES) {
        e.page(&paging(
            6,
            ident,
            3,
            (SEGMENT + offset) >> 12,
            0x1_0000,
            &[],
        ));
        let row = [
            [colour[0], colour[1], colour[2], 0xff].repeat(8),
            vec![0; 224],
        ]
        .concat();
        e.guest.write(SEGMENT + offset, &row.repeat(8));
    }
    e.set_mode(0, MODE, PITCH);
    assert_eq!(e.guest.screen(0).2, vec![0; 64 * 3]);
    let (second, colour) = PRIMARIES[1];
    e.set(PENDING, second | 1);
    wait(|| e.get(SHOWN) >> 16 == second >> 16);
    assert_eq!(e.guest.screen(0).2, shown(colour));
    assert_eq!(e.get(PENDING), 0);
    // A display turned off shows black and says it is off, which a black
    // picture never does.
    assert!(!e.guest.off(0));
    e.command(14, &[1, 0, 0, 0]);
    assert_eq!(e.guest.screen(0).2, vec![0; 64 * 3]);
    assert!(e.guest.off(0));
    e.command(14, &[1, 1, 0, 0]);
    assert_eq!(e.guest.screen(0).2, shown(colour));
    assert!(!e.guest.off(0));
}

/// While the host shows no display, a flip completes at its VSync but its
/// picture waits for the pace, then shows.
fn paced(e: &Extension) {
    const SECOND: u64 = DISPLAY + 64;
    let fast = 8 | 8 << 16 | 60_000 << 32;
    e.set_mode(1, fast, PITCH);
    let [(first, one), (second, two)] = PRIMARIES;
    e.set(SECOND + 24, first | 1);
    wait(|| e.get(SECOND + 32) >> 16 == first >> 16);
    assert_eq!(e.guest.screen(1).2, shown(one));
    e.guest.desktop_paced(true);
    e.set(SECOND + 24, second | 1);
    wait(|| e.get(SECOND + 32) >> 16 == second >> 16);
    assert_eq!(
        e.guest.screen(1).2,
        shown(one),
        "a paced display published at once"
    );
    wait(|| e.guest.screen(1).2 == shown(two));
    e.guest.desktop_paced(false);
}

/// A pointer placed by its image's top-left, as WDDM places it, shows with
/// its hot spot there; a hot spot outside the image keeps the last shape.
fn pointer(e: &Extension) {
    const SHAPE: u64 = 256;
    const POSITION: u64 = 264;
    const CONTROL: u64 = 272;
    const IMAGE: u64 = 0x110_0000;
    let pixels = [0xff00_00ff, 0x8000_ff00, 0x40ff_0000, 0];
    e.guest.write(
        IMAGE,
        &bytes(&[&[2, 2, 0, 1 | 1 << 16], &pixels[..]].concat()),
    );
    e.set(SHAPE, IMAGE);
    assert_eq!(e.get(SHAPE), 0);
    e.set(POSITION, 3 | 4 << 32);
    e.set(CONTROL, 1 << 32);
    let shown = (Some(([2, 2, 1, 1], pixels.to_vec())), Some((4, 5, true)));
    assert_eq!(e.guest.cursor(), shown);
    e.guest.write(IMAGE, &bytes(&[2, 2, 0, 2]));
    e.set(SHAPE, IMAGE);
    assert_eq!(e.get(SHAPE), 1);
    assert_eq!(e.guest.cursor(), shown);
}

/// A window head shows a surface apart from the displays, and stops.
fn window_head(e: &Extension) {
    const WINDOW_SURFACE: u64 = 296;
    const HEAD: u64 = 8 << 32;
    let colour = [0x21, 0x43, 0x65];
    e.guest.define(300, 2, 8, 8, 64);
    let pixel = [colour[0], colour[1], colour[2], 0xff];
    e.guest.dma(300, 8, 8, 4, Some(&pixel.repeat(64)));
    e.set(WINDOW_SURFACE, HEAD | 300);
    wait(|| e.guest.screen(8).2 == shown(colour));
    e.set(WINDOW_SURFACE, HEAD | u64::from(u32::MAX));
    assert_eq!(e.guest.screen(8).0, 0, "the head kept showing");
}

#[test]
#[ignore = "needs a backend: make check"]
fn channels() {
    let guest = Guest::new(options());
    configure_tables(&guest);
    let p = Pipeline::new(&guest, 0, 40, 0x500, 80);
    let q = Pipeline::new(&guest, 1, 60, 0x600, 90);
    p.setup(GREEN);
    q.setup(GREEN);
    let e = Extension::negotiate(&guest);
    for cid in [0, 1] {
        e.done(e.submit(&bytes(&DRAW), cid, 0));
    }
    p.filled(GREEN);
    q.filled(GREEN);

    // A malformed command stops only its own context, until reset.
    let bad = e.submit(&bytes(&[1137, 0]), 0, 0);
    e.done(e.submit(&bytes(&DRAW), 1, 0));
    let records = e.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].serial, bad);
    assert_eq!(records[0].words[..4], [0, 0, 5, 1]);
    // The reset leaves its own record.
    e.command(6, &[0]);
    assert_eq!(e.records().len(), 1);
    p.draw();
    p.filled(GREEN);

    paged(&e);
    // A kernel packet on an idle node completes at its doorbell, without
    // waiting for the device thread to wake.
    let serial = e.submit(&[], 0, 0);
    assert_eq!(
        e.fence(),
        serial,
        "a kernel packet waited for the device thread"
    );
    display(&e);
    paced(&e);
    pointer(&e);
    window_head(&e);
    // A flip pending at the save completes after the restore.
    let (first, colour) = PRIMARIES[0];
    e.set(PENDING, first | 1);
    let (serial, fence) = (e.serial(), e.fence());
    drop((e, p, q));
    let state = guest.save();

    let guest = Guest::restore(&state, options());
    let e = Extension::resume(&guest);
    assert_eq!((e.serial(), e.fence()), (serial, fence));
    assert_eq!(e.get(DISPLAY + 8), MODE);
    assert_eq!(e.get(PENDING), first | 1, "the pending flip was lost");
    assert_eq!(guest.screen(0).2, shown(PRIMARIES[1].1));
    wait(|| e.get(SHOWN) >> 16 == first >> 16);
    assert_eq!(guest.screen(0).2, shown(colour));
    assert_eq!(guest.read(SEGMENT, 0x1_0000), vec![0xa6; 0x1_0000]);
    let q = Pipeline::new(&guest, 1, 60, 0x600, 90);
    q.draw();
    q.filled(GREEN);

    // A driver releasing its channels keeps the serials for its successor.
    let last = e.serial();
    e.set(72, 10);
    assert_eq!(e.get(80), 2, "an active adapter released its channels");
    e.command(9, &[3]);
    e.command(10, &[]);
    // Its records and interrupt causes go with it.
    let released = [56, 128, 160, 168, 192, 200, 208];
    assert_eq!(released.map(|register| e.get(register)), [0; 7]);
    assert_eq!((e.get(216), e.get(224)), (last, last));
    drop((e, q));
    let e = Extension::negotiate(&guest);
    assert_eq!(e.serial(), last);
    e.done(e.submit(&[], 0, 0));
    assert_eq!(e.serial(), last + 1);
}

/// A texture settled in the segment keeps what it drew there across a save,
/// with no copy to write back or reload, and takes an upload from a buffer
/// in the segment.
#[test]
#[ignore = "needs a backend: make check"]
fn settled_texture() {
    use thufur_driver_protocol::svga::Command;
    const MOB: u32 = 30;
    const SURFACE: u32 = 30;
    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    let guest = Guest::new(options());
    let p = green_pipeline(&guest);
    let e = Extension::negotiate(&guest);
    let mut packet = [0; 256];
    let mut used = 0;
    for command in [
        Command::EmptyMob(MOB),
        Command::DefineSurface {
            id: SURFACE,
            flags: 1 << 12 | 64,
            format: 25,
            levels: 1,
            dimensions: [W, H, 1],
            layers: 0,
            samples: 1,
            sample_pattern: 0,
            buffer_stride: 0,
        },
        Command::BindSurface {
            id: SURFACE,
            mob: MOB,
            pitch: 0,
        },
        Command::PlaceSurface(SURFACE),
    ] {
        used += command.encode(&mut packet[used..]).unwrap();
    }
    e.done(e.submit(&packet[..used], 0, 16));
    e.page(&paging(
        6,
        MOB,
        3,
        (SEGMENT + 0x4_0000) >> 12,
        0x1_0000,
        &[],
    ));
    p.send(1187, &[1, SURFACE, 25, 3, 0, 0, 1]);
    let mut clear = vec![1];
    clear.extend(floats(&RED));
    p.send(1176, &clear);
    e.execute(&DRAW);
    p.send(1179, &[p.target, SURFACE]);
    p.filled(RED);

    drop((e, p));
    let state = guest.save();
    let guest = Guest::restore(&state, options());
    let e = Extension::resume(&guest);
    let p = Pipeline::new(&guest, 0, 40, 0x500, 80);
    p.clear(GREEN);
    p.filled(GREEN);
    p.send(1179, &[p.target, SURFACE]);
    p.filled(RED);

    // An upload reaches it from a buffer the device reads in the segment: no
    // staging surface, and only the rows the transfer names.
    const STAGE: u32 = 32;
    const AT: u64 = SEGMENT + 0x8_0000;
    const OFFSET: u32 = 256;
    let mut packet = [0; 256];
    let mut used = 0;
    for command in [
        Command::EmptyMob(STAGE),
        Command::DefineSurface {
            id: STAGE,
            flags: 1 << 12 | 1 << 2 | 1 << 22,
            format: 37,
            levels: 1,
            dimensions: [4096, 1, 1],
            layers: 0,
            samples: 1,
            sample_pattern: 0,
            buffer_stride: 0,
        },
        Command::BindSurface {
            id: STAGE,
            mob: STAGE,
            pitch: 0,
        },
    ] {
        used += command.encode(&mut packet[used..]).unwrap();
    }
    e.done(e.submit(&packet[..used], 0, 16));
    e.page(&paging(6, STAGE, 3, AT >> 12, 0x1_0000, &[]));
    let blue = bytes(&floats(&[0.0, 0.0, 1.0, 1.0]));
    let (pitch, half) = (W * 16, H / 2);
    guest.write(AT + u64::from(OFFSET), &blue.repeat((W * half) as usize));
    p.send(1101, &[STAGE, 0, 0, OFFSET, 0, 0, pitch * half, 1, 1]);
    p.send(
        1210,
        &[
            STAGE,
            OFFSET,
            pitch,
            pitch * half,
            SURFACE,
            0,
            0,
            half,
            0,
            W,
            half,
            1,
        ],
    );
    p.send(1179, &[p.target, SURFACE]);
    for (i, pixel) in p.read().iter().enumerate() {
        let lower = i as u32 / W >= half;
        let expected = if lower { [0.0, 0.0, 1.0, 1.0] } else { RED };
        assert_eq!(*pixel, expected, "uploaded pixel {i}");
    }

    // Block-compressed mip chains take their levels the same way: a settled
    // one, into which the GPU copies them, and one that is not, through the
    // device's own transfer. Paging the second out gives back its rows, and
    // again the first's once the first is copied over it.
    const BLOCKS: [(u32, u32, u64); 2] = [(33, 136, 0x9_0000), (34, 102, 0xa_0000)];
    for (id, format, place) in BLOCKS {
        let mut packet = [0; 256];
        let mut used = 0;
        for command in [
            Command::EmptyMob(id),
            Command::DefineSurface {
                id,
                flags: 1 << 12 | 1 << 23,
                format,
                levels: 4,
                dimensions: [12, 8, 1],
                layers: 0,
                samples: 1,
                sample_pattern: 0,
                buffer_stride: 0,
            },
            Command::BindSurface {
                id,
                mob: id,
                pitch: 0,
            },
        ] {
            used += command.encode(&mut packet[used..]).unwrap();
        }
        if format == 136 {
            used += Command::PlaceSurface(id)
                .encode(&mut packet[used..])
                .unwrap();
        }
        e.done(e.submit(&packet[..used], 0, 16));
        e.page(&paging(6, id, 3, (SEGMENT + place) >> 12, 0x1_0000, &[]));
    }
    let levels = [(12, 8, 24, 2), (6, 4, 16, 1), (3, 2, 8, 1), (1, 1, 8, 1)];
    let rows = |first: u8| -> Vec<u8> { (0..80).map(|i| first + i).collect() };
    let pages: Vec<u64> = (0..16).map(|i| 0x200_0000 + i * 4096).collect();
    for ((id, ..), first) in BLOCKS.into_iter().zip([0x11, 0x71]) {
        let mut at = OFFSET + u32::from(first & 0xf0);
        guest.write(AT + u64::from(at), &rows(first));
        p.send(1101, &[STAGE, 0, 0, at, 0, 0, 80, 1, 1]);
        for (level, (width, height, pitch, count)) in (0..).zip(levels) {
            let slice = pitch * count;
            p.send(
                1210,
                &[
                    STAGE, at, pitch, slice, id, level, 0, 0, 0, width, height, 1,
                ],
            );
            at += slice;
        }
    }
    e.page(&paging(1, 0, 1, BLOCKS[1].2, 0x1_0000, &pages));
    assert_eq!(guest.read(pages[0], 80), rows(0x71));
    p.send(1244, &[BLOCKS[0].0, BLOCKS[1].0]);
    e.page(&paging(1, 0, 1, BLOCKS[1].2, 0x1_0000, &pages));
    assert_eq!(guest.read(pages[0], 80), rows(0x11));
    drop(e);
}

/// A dynamic constant buffer in the segment is read where the CPU writes it:
/// a draw sees new bytes that no update copied, after its memory object
/// moves, and after a save. A default one is read there too, where a copy
/// into it lands.
#[test]
#[ignore = "needs a backend: make check"]
fn placed_buffer() {
    use thufur_driver_protocol::svga::Command;
    const MOB: u32 = 31;
    const BUFFER: u32 = 31;
    const FIRST: u64 = SEGMENT + 0x6_0000;
    const MOVED: u64 = SEGMENT + 0x7_0000;
    const CONSTANT: &str = "
        ps_4_0
        dcl_constantbuffer cb0[1], immediateIndexed
        dcl_output o0.xyzw
        mov o0.xyzw, cb0[0].xyzw
        ret
    ";
    let colour = |rgba: [f32; 4]| bytes(&floats(&rgba));
    let guest = Guest::new(options());
    let p = green_pipeline(&guest);
    let e = Extension::negotiate(&guest);
    let mut packet = [0; 256];
    let mut used = 0;
    for command in [
        Command::EmptyMob(MOB),
        Command::DefineSurface {
            id: BUFFER,
            // Dynamic, bound as constants.
            flags: 1 << 12 | 1 << 2 | 1 << 22,
            format: 37,
            levels: 1,
            dimensions: [16, 1, 1],
            layers: 0,
            samples: 1,
            sample_pattern: 0,
            buffer_stride: 0,
        },
        Command::BindSurface {
            id: BUFFER,
            mob: MOB,
            pitch: 0,
        },
    ] {
        used += command.encode(&mut packet[used..]).unwrap();
    }
    e.done(e.submit(&packet[..used], 0, 16));
    e.page(&paging(6, MOB, 3, FIRST >> 12, 0x1_0000, &[]));
    guest.write(FIRST, &colour([0.25, 0.5, 0.75, 1.0]));
    p.send(1148, &[0, 2, BUFFER, 0, 16]);
    p.shader(2, 2, CONSTANT, 2);
    p.draw();
    p.filled([0.25, 0.5, 0.75, 1.0]);
    // No update copies these bytes, and one that comes later changes nothing.
    guest.write(FIRST, &colour([1.0, 0.0, 0.0, 1.0]));
    p.draw();
    p.filled([1.0, 0.0, 0.0, 1.0]);
    p.send(1102, &[BUFFER]);
    p.draw();
    p.filled([1.0, 0.0, 0.0, 1.0]);
    // Moved, it reads its new place.
    guest.write(MOVED, &colour([0.0, 0.0, 1.0, 1.0]));
    e.page(&paging(6, MOB, 3, MOVED >> 12, 0x1_0000, &[]));
    p.draw();
    p.filled([0.0, 0.0, 1.0, 1.0]);

    // A default buffer lives in its allocation too: a copy into it lands
    // there, where the draw reads it.
    const DEFAULT: u32 = 32;
    const SECOND: u64 = SEGMENT + 0x8_0000;
    let mut used = 0;
    for command in [
        Command::EmptyMob(DEFAULT),
        Command::DefineSurface {
            id: DEFAULT,
            flags: 1 << 12 | 1 << 22,
            format: 37,
            levels: 1,
            dimensions: [16, 1, 1],
            layers: 0,
            samples: 1,
            sample_pattern: 0,
            buffer_stride: 0,
        },
        Command::BindSurface {
            id: DEFAULT,
            mob: DEFAULT,
            pitch: 0,
        },
    ] {
        used += command.encode(&mut packet[used..]).unwrap();
    }
    e.done(e.submit(&packet[..used], 0, 16));
    e.page(&paging(6, DEFAULT, 3, SECOND >> 12, 0x1_0000, &[]));
    guest.write(SECOND, &colour([0.0, 1.0, 1.0, 1.0]));
    p.send(1102, &[DEFAULT]);
    p.send(1148, &[0, 2, DEFAULT, 0, 16]);
    p.draw();
    p.filled([0.0, 1.0, 1.0, 1.0]);
    p.send(1178, &[DEFAULT, 0, BUFFER, 0, 0, 0, 0, 16, 1, 1, 0, 0, 0]);
    assert_eq!(guest.read(SECOND, 16), colour([0.0, 0.0, 1.0, 1.0]));
    p.draw();
    p.filled([0.0, 0.0, 1.0, 1.0]);
    p.send(1148, &[0, 2, BUFFER, 0, 16]);

    drop((e, p));
    let state = guest.save();
    let guest = Guest::restore(&state, options());
    let e = Extension::resume(&guest);
    let p = Pipeline::new(&guest, 0, 40, 0x500, 80);
    assert_eq!(guest.read(MOVED, 16), colour([0.0, 0.0, 1.0, 1.0]));
    guest.write(MOVED, &colour([1.0, 1.0, 0.0, 1.0]));
    p.draw();
    p.filled([1.0, 1.0, 0.0, 1.0]);
    drop(e);
}

/// A kernel blit from a surface the GPU holds stays on the GPU. Into another
/// such surface, the destination's bytes in the segment are untouched until
/// paging writes its realization back, which then holds the source's
/// rectangle. Into an allocation without a surface, the rectangle is in the
/// segment once the blit has retired, scaled when the two sizes differ. From
/// an allocation without a surface the rows are copied here, scaled alike,
/// and through scratch when the destination lies in the source. An image in
/// system pages is read and written there, from the realization of a surface
/// the GPU wrote without writing it back, and a page outside guest memory
/// faults.
#[test]
#[ignore = "needs a backend: make check"]
fn present_blt() {
    use thufur_driver_protocol::{
        kernel::{Blt, BltOperation, Rect},
        svga::Command,
    };
    const SOURCE: u32 = 30;
    const TARGET: u32 = 31;
    const AT: [u64; 2] = [0x4_0000, 0x5_0000];
    const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
    const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    let guest = Guest::new(options());
    let p = green_pipeline(&guest);
    let e = Extension::negotiate(&guest);
    for (view, (id, colour)) in (1..).zip([(SOURCE, RED), (TARGET, BLUE)]) {
        let mut packet = [0; 256];
        let mut used = 0;
        for command in [
            Command::EmptyMob(id),
            Command::DefineSurface {
                id,
                flags: 64,
                format: 68,
                levels: 1,
                dimensions: [W, H, 1],
                layers: 0,
                samples: 1,
                sample_pattern: 0,
                buffer_stride: 0,
            },
            Command::BindSurface {
                id,
                mob: id,
                pitch: 0,
            },
        ] {
            used += command.encode(&mut packet[used..]).unwrap();
        }
        e.done(e.submit(&packet[..used], 0, 16));
        let offset = AT[view as usize - 1];
        e.page(&paging(6, id, 3, (SEGMENT + offset) >> 12, 0x1_0000, &[]));
        p.send(1187, &[view, id, 68, 3, 0, 0, 1]);
        let mut clear = vec![view];
        clear.extend(floats(&colour));
        p.send(1176, &clear);
    }
    e.execute(&DRAW);
    let size = (W * H * 4) as usize;
    let before = guest.read(SEGMENT + AT[1], size);

    let rect = Rect {
        x: 2,
        y: 1,
        width: 4,
        height: 6,
    };
    let blt = Blt {
        destination: AT[1],
        source: AT[0],
        destination_pitch: W * 4,
        source_pitch: W * 4,
        operation: BltOperation::Copy,
        rectangles: 1,
        from: Rect { x: 0, y: 2, ..rect },
        to: rect,
        ..Blt::default()
    };
    let mut packet = [0; 128];
    let used = blt.encode(&[rect], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    assert_eq!(guest.read(SEGMENT + AT[1], size), before);

    // The destination's realization, a red box in blue, stretched into part
    // of an allocation that no surface backs.
    const BARE: [(u32, u64); 2] = [(32, 0x6_0000), (33, 0x7_0000)];
    const BARE_PITCH: u32 = 48;
    for (id, at) in BARE {
        let mut packet = [0; 128];
        let used = Command::EmptyMob(id).encode(&mut packet).unwrap();
        e.done(e.submit(&packet[..used], 0, 16));
        e.page(&paging(6, id, 3, (SEGMENT + at) >> 12, 0x1_0000, &[]));
        e.page(&paging(2, 0x5a5a_5a5a, 0, at, 0x1_0000, &[]));
    }
    let bare = |at: u64| -> Vec<[u8; 4]> {
        let stored = guest.read(SEGMENT + at, (BARE_PITCH * 16) as usize);
        stored.as_chunks::<4>().0.to_vec()
    };
    // What a blit leaves in a pixel of `to`, by the rule and not the
    // device's arithmetic.
    let scaled = |source: &dyn Fn(u32, u32) -> [u8; 4], blt: &Blt, x: u32, y: u32| {
        let axis = |from: u32, length: u32, to: u32, size: u32, pixel: u32| {
            let centre =
                from as f32 + (pixel as f32 + 0.5 - to as f32) * length as f32 / size as f32 - 0.5;
            let centre = centre.clamp(from as f32, (from + length - 1) as f32);
            let first = centre.floor() as u32;
            (first, (first + 1).min(from + length - 1), centre.fract())
        };
        let (from, to) = (blt.from, blt.to);
        let (left, right, along) = axis(from.x, from.width, to.x, to.width, x);
        let (above, below, down) = axis(from.y, from.height, to.y, to.height, y);
        std::array::from_fn::<f32, 4, _>(|channel| {
            let row = |y| {
                let (left, right) = (source(left, y)[channel], source(right, y)[channel]);
                f32::from(left) * (1.0 - along) + f32::from(right) * along
            };
            row(above) * (1.0 - down) + row(below) * down
        })
    };
    let check = |source: &dyn Fn(u32, u32) -> [u8; 4],
                 before: &[[u8; 4]],
                 after: &[[u8; 4]],
                 blt: &Blt,
                 part: Rect| {
        for (i, (pixel, old)) in after.iter().zip(before).enumerate() {
            let (x, y) = (i as u32 % (BARE_PITCH / 4), i as u32 / (BARE_PITCH / 4));
            let written = (part.x..part.x + part.width).contains(&x)
                && (part.y..part.y + part.height).contains(&y);
            if !written {
                assert_eq!(pixel, old, "kept pixel {x},{y}");
                continue;
            }
            let expected = scaled(source, blt, x, y);
            for (channel, value) in pixel.iter().enumerate() {
                assert!(
                    (f32::from(*value) - expected[channel]).abs() <= 1.5,
                    "scaled pixel {x},{y}: {pixel:?}, expected {expected:?}"
                );
            }
        }
    };
    let boxed = |x: u32, y: u32| {
        if (2..6).contains(&x) && (1..7).contains(&y) {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        }
    };
    let stretch = Blt {
        destination: BARE[1].1,
        source: AT[1],
        destination_pitch: BARE_PITCH,
        from: Rect {
            x: 1,
            y: 0,
            width: 4,
            height: 4,
        },
        to: Rect {
            x: 2,
            y: 1,
            width: 8,
            height: 6,
        },
        ..blt
    };
    let part = Rect {
        x: 3,
        y: 2,
        width: 6,
        height: 4,
    };
    let old = bare(BARE[1].1);
    let used = stretch.encode(&[part], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    assert_eq!(guest.read(SEGMENT + AT[1], size), before);
    check(&boxed, &old, &bare(BARE[1].1), &stretch, part);

    let pages: Vec<u64> = (0..16).map(|i| 0x200_0000 + i * 4096).collect();
    e.page(&paging(1, 0, 1, AT[1], 0x1_0000, &pages));
    let pixels = guest.read(pages[0], size);
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % W, i as u32 / W);
        let copied = (2..6).contains(&x) && (1..7).contains(&y);
        let expected = if copied {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        };
        assert_eq!(*pixel, expected, "pixel {x},{y}");
    }

    // An allocation that no surface backs takes its rows from the GPU as
    // well, at its own pitch, and the source is still not written back.
    let source = guest.read(SEGMENT + AT[0], size);
    let blt = Blt {
        destination: BARE[0].1,
        destination_pitch: BARE_PITCH,
        ..blt
    };
    let used = blt.encode(&[rect], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    assert_eq!(guest.read(SEGMENT + AT[0], size), source);
    let stored = bare(BARE[0].1);
    for (i, pixel) in stored[..(BARE_PITCH / 4 * H) as usize].iter().enumerate() {
        let (x, y) = (i as u32 % (BARE_PITCH / 4), i as u32 / (BARE_PITCH / 4));
        let copied = (2..6).contains(&x) && (1..7).contains(&y);
        let expected = if copied { [255, 0, 0, 255] } else { [0x5a; 4] };
        assert_eq!(*pixel, expected, "stored pixel {x},{y}");
    }

    // That allocation has no surface to copy from, so its rows are scaled
    // here: into the other allocation, below what the GPU stored there, and
    // then into itself, where the destination lies in what it reads.
    let pixel = |pixels: &[[u8; 4]], x: u32, y: u32| pixels[(y * (BARE_PITCH / 4) + x) as usize];
    let rows = Blt {
        source: BARE[0].1,
        destination: BARE[1].1,
        source_pitch: BARE_PITCH,
        from: Rect {
            x: 1,
            y: 0,
            width: 6,
            height: 4,
        },
        to: Rect {
            x: 0,
            y: 9,
            width: 9,
            height: 6,
        },
        ..blt
    };
    let part = Rect {
        x: 1,
        y: 10,
        width: 8,
        height: 5,
    };
    let old = bare(BARE[1].1);
    let used = rows.encode(&[part], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    check(
        &|x, y| pixel(&stored, x, y),
        &old,
        &bare(BARE[1].1),
        &rows,
        part,
    );
    let shrink = Blt {
        destination: BARE[0].1,
        from: Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 8,
        },
        to: Rect {
            x: 2,
            y: 2,
            width: 6,
            height: 4,
        },
        ..rows
    };
    let used = shrink.encode(&[shrink.to], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    check(
        &|x, y| pixel(&stored, x, y),
        &stored,
        &bare(BARE[0].1),
        &shrink,
        shrink.to,
    );

    // An image in system pages: 4000 bytes into its space, so its rows
    // cross from its first page into its second, listed out of order.
    const SYSTEM: [u64; 2] = [0x301_0000, 0x300_0000];
    const ORIGIN: u64 = 4000;
    let place = |at: u64| SYSTEM[((ORIGIN + at) / 4096) as usize] + (ORIGIN + at) % 4096;
    let system = || -> Vec<[u8; 4]> {
        (0..BARE_PITCH as u64 * 16 / 4)
            .map(|i| guest.read(place(i * 4), 4).try_into().unwrap())
            .collect()
    };
    for i in 0..BARE_PITCH as u64 * 16 / 4 {
        guest.write(place(i * 4), &[0x77; 4]);
    }
    // Lists the system image's pages from the first the part touches.
    let send = |blt: &Blt, part: Rect, table: &[u64]| {
        let mut packet = [0; 256];
        let used = blt.encode(&[part], 1 << 32, &mut packet).unwrap();
        let (at, _) = blt.layout(&[part]).unwrap();
        let [source, destination] = blt.extents([part].into_iter()).unwrap();
        let (first, count) = if blt.source_system {
            Blt::span(blt.source, source)
        } else {
            Blt::span(blt.destination, destination)
        }
        .unwrap();
        let pages = &table[first as usize..(first + count) as usize];
        for (i, page) in pages.iter().enumerate() {
            packet[8 + at + i * 8..][..8].copy_from_slice(&page.to_le_bytes());
        }
        e.submit(&packet[..used], 0, 16 | 2)
    };
    let whole = Rect {
        x: 0,
        y: 0,
        width: BARE_PITCH / 4,
        height: 16,
    };
    // From the segment into system pages, pixel for pixel.
    let into = Blt {
        source: BARE[0].1,
        destination: ORIGIN,
        destination_system: true,
        source_pitch: BARE_PITCH,
        destination_pitch: BARE_PITCH,
        from: whole,
        to: whole,
        ..blt
    };
    let part = Rect {
        x: 1,
        y: 2,
        width: 8,
        height: 9,
    };
    let stored = bare(BARE[0].1);
    let old = system();
    e.done(send(&into, part, &SYSTEM));
    check(&|x, y| pixel(&stored, x, y), &old, &system(), &into, part);
    // From system pages into the segment, scaled.
    let held = system();
    let out = Blt {
        source: ORIGIN,
        destination: BARE[1].1,
        source_system: true,
        destination_system: false,
        from: part,
        to: Rect {
            x: 0,
            y: 0,
            width: 12,
            height: 14,
        },
        ..into
    };
    let part = Rect {
        x: 2,
        y: 1,
        width: 9,
        height: 12,
    };
    let old = bare(BARE[1].1);
    e.done(send(&out, part, &SYSTEM));
    check(
        &|x, y| pixel(&held, x, y),
        &old,
        &bare(BARE[1].1),
        &out,
        part,
    );
    // A surface the GPU wrote reaches system pages from its realization,
    // and its own rows in the segment stay as they were.
    let image = Rect {
        x: 0,
        y: 0,
        width: W,
        height: H,
    };
    let copy = Blt {
        source: AT[1],
        destination: AT[0],
        source_pitch: W * 4,
        destination_pitch: W * 4,
        source_system: false,
        destination_system: false,
        from: image,
        to: image,
        ..out
    };
    let used = copy.encode(&[image], 1 << 32, &mut packet).unwrap();
    e.done(e.submit(&packet[..used], 0, 16 | 2));
    let kept = guest.read(SEGMENT + AT[0], size);
    let shown = Blt {
        source: AT[0],
        destination: ORIGIN,
        destination_system: true,
        destination_pitch: BARE_PITCH,
        ..copy
    };
    let part = Rect {
        x: 1,
        y: 2,
        width: 6,
        height: 5,
    };
    let old = system();
    e.done(send(&shown, part, &SYSTEM));
    check(&boxed, &old, &system(), &shown, part);
    assert_eq!(guest.read(SEGMENT + AT[0], size), kept);
    // A page outside guest memory faults before any pixel changes.
    let old = system();
    let bad = send(&into, whole, &[SYSTEM[0], 0x7fff_f000_0000]);
    let mut records = Vec::new();
    wait(|| {
        records = e.records();
        !records.is_empty()
    });
    assert_eq!((records[0].serial, records[0].words[2]), (bad, 4));
    e.command(6, &[0]);
    e.records();
    assert_eq!(system(), old);
    drop((e, p));
}

/// A pipeline creation burst: one packet defines and binds many shaders.
/// They translate side by side before it starts, so it decodes in a moment;
/// a preemption meanwhile returns it whole, and resubmitted it binds them.
#[test]
#[ignore = "needs a backend: make check"]
fn definitions_ahead() {
    const SHADERS: u32 = 48;
    let guest = Guest::new(options());
    let p = green_pipeline(&guest);
    let e = Extension::negotiate(&guest);
    let code = p.mob + 13;
    guest.send(1093, &[code, 3, p.page as u32 + 16, SHADERS * 8192]);
    let colour = |n: u32| [n as f32 / SHADERS as f32, 0.5, 0.25, 1.0];
    // Long enough that the preemption below usually finds them translating.
    let filler = "add r0.x, r0.x, l(1.0)\n".repeat(200);
    let mut packet = Vec::new();
    for n in 0..SHADERS {
        let [r, g, b, a] = colour(n);
        let source = format!(
            "ps_4_0\ndcl_output o0.xyzw\ndcl_temps 1\nmov r0.x, l(0.0)\n{filler}mov o0.xyzw, l({r:?}, {g:?}, {b:?}, {a:?})\nret"
        );
        let tokens = bytes(&sm4::assemble(&source));
        guest.write((p.page + 16) * 4096 + u64::from(n) * 8192, &tokens);
        let sid = 40 + n;
        packet.extend(bytes(&[1201, 12, sid, 2, tokens.len() as u32]));
        packet.extend(bytes(&[1203, 16, p.cid, sid, code, n * 8192]));
    }
    let serial = e.submit(&packet, 0, 0);
    // Its doorbell starts the translations. A preemption meanwhile returns
    // it, and the driver resubmits it; a later one finds it done.
    if e.preempt(7) < serial {
        e.done(e.submit(&packet, 0, 0));
    }
    assert!(e.records().is_empty(), "a definition was refused");
    for n in [0, SHADERS - 1] {
        p.send(1150, &[40 + n, 2]);
        e.execute(&DRAW);
        p.filled(colour(n));
    }
}

/// A traditional context, defined by the kernel, drawing through its own
/// user packets: fixed function and a pixel shader into a render target in
/// the segment, from buffers the CPU wrote there. A user packet reaches no
/// other context and no global command.
#[test]
#[ignore = "needs a backend: make check"]
fn traditional() {
    use thufur_driver_protocol::{
        registers::{OBJECT_MOB, OBJECT_SURFACE},
        svga::Command,
    };
    const CONTEXT: u32 = 7;
    const OTHER: u32 = 8;
    const PROCESS: u32 = 5;
    const TARGET: u32 = 40;
    const VERTICES: u32 = 41;
    const INDICES: u32 = 42;
    const AT: [u64; 3] = [0x4_0000, 0x5_0000, 0x6_0000];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];
    /// ps_2_0 writing red.
    const PS: [u32; 11] = [
        0xffff_0200,
        0x0500_0051,
        0xa00f_0000,
        0x3f80_0000,
        0,
        0,
        0x3f80_0000,
        0x0200_0001,
        0x800f_0800,
        0xa0e4_0000,
        0xffff,
    ];
    fn command(id: u32, words: &[u32]) -> Vec<u8> {
        bytes(&thufur_device_host::command3d(id, words))
    }
    /// Runs a packet, and returns the reason of its fault, resetting its
    /// context.
    fn run(e: &Extension, payload: &[u8], cid: u32, user: bool) -> Option<u32> {
        let serial = if user {
            e.submit_user(payload, cid)
        } else {
            e.submit(payload, cid, 0)
        };
        let mut records = Vec::new();
        wait(|| {
            records = e.records();
            e.fence() >= serial || !records.is_empty()
        });
        let record = records.first()?;
        assert_eq!(record.serial, serial);
        e.command(6, &[cid.into()]);
        e.records();
        Some(record.words[2])
    }
    /// The target's pixels, paged out of the segment.
    fn pixels(e: &Extension) -> Vec<[u8; 4]> {
        let pages: Vec<u64> = (0..16).map(|i| 0x200_0000 + i * 4096).collect();
        e.page(&paging(1, 0, 1, AT[0], 0x1_0000, &pages));
        let pixels = e.guest.read(pages[0], (W * H * 4) as usize);
        pixels.as_chunks::<4>().0.to_vec()
    }
    /// Whether the upper left half shows `upper` and the rest `lower`.
    fn halves(pixels: &[[u8; 4]], upper: [u8; 4], lower: [u8; 4]) {
        for (i, pixel) in pixels.iter().enumerate() {
            let (x, y) = (i as u32 % W, i as u32 / W);
            if x + y + 1 != W {
                let expected = if x + y + 1 < W { upper } else { lower };
                assert_eq!(*pixel, expected, "pixel {x},{y}");
            }
        }
    }
    let guest = Guest::new(options());
    configure_tables(&guest);
    let e = Extension::negotiate(&guest);
    // The capability record D3D9 reports from: SM3, and X8R8G8B8 scanout.
    for (index, value) in [(0, 1), (4, 7), (6, 13), (22, 0)] {
        e.set(344, index);
        assert_eq!(e.get(352), value, "capability {index}");
    }
    e.set(344, 32);
    assert_ne!(e.get(352) & 0x400, 0, "X8R8G8B8 is no display mode");
    e.command(2, &[CONTEXT.into(), 2, PROCESS.into()]);
    let mut kernel = Vec::new();
    for (id, flags, format, size, levels) in [
        (TARGET, 64, 2, [W, H], 2),
        (VERTICES, 4 | 16, 37, [60, 1], 1),
        (INDICES, 4 | 8, 37, [6, 1], 1),
    ] {
        for command in [
            Command::EmptyMob(id),
            Command::DefineSurface {
                id,
                flags,
                format,
                levels,
                dimensions: [size[0], size[1], 1],
                layers: 0,
                samples: 1,
                sample_pattern: 0,
                buffer_stride: 0,
            },
            Command::BindSurface {
                id,
                mob: id,
                pitch: 0,
            },
            Command::Owner {
                kind: OBJECT_MOB,
                id,
                process: PROCESS,
            },
            Command::Owner {
                kind: OBJECT_SURFACE,
                id,
                process: PROCESS,
            },
        ] {
            let mut packet = [0; 64];
            let used = command.encode(&mut packet).unwrap();
            kernel.extend(&packet[..used]);
        }
    }
    kernel.extend(command(1045, &[CONTEXT]));
    kernel.extend(command(1045, &[OTHER]));
    assert_eq!(run(&e, &kernel, 0, false), None);
    for (id, at) in [TARGET, VERTICES, INDICES].into_iter().zip(AT) {
        e.page(&paging(6, id, 3, (SEGMENT + at) >> 12, 0x1_0000, &[]));
    }
    // The upper left half, in pixels, with a green diffuse colour.
    let vertices: Vec<u8> = [(0.0, 0.0), (W as f32, 0.0), (0.0, H as f32)]
        .into_iter()
        .flat_map(|(x, y): (f32, f32)| {
            let mut vertex = bytes(&[x, y, 0.5, 1.0].map(f32::to_bits));
            vertex.extend(0xff00_ff00u32.to_le_bytes());
            vertex
        })
        .collect();
    guest.write(SEGMENT + AT[1], &vertices);
    guest.write(SEGMENT + AT[2], &bytes(&[0x0001_0000, 2]));
    let c = CONTEXT;
    let draw = command(
        1063,
        &[
            c, 2, 1, 3, 0, 9, 0, VERTICES, 0, 20, 0, 2, 4, 0, 10, 0, VERTICES, 16, 20, 0, 2, 1, 1,
            INDICES, 0, 2, 2, 0,
        ],
    );
    let frame = [
        command(1050, &[c, 2, TARGET, 0, 0]),
        command(1055, &[c, 0, 0, W, H]),
        command(1048, &[c, 0, 0x3f80_0000]),
        command(1049, &[c, 1, 0, 2, 0, 3, 0, 5, 0, 9, 0, 35, 1, 47, 15]),
        command(1051, &[c, 0, 2, 2, 0, 3, 3, 0, 5, 2, 0, 6, 3]),
        command(1057, &[c, 1, 0xff00_00ff, 0, 0]),
        draw.clone(),
    ]
    .concat();
    assert_eq!(run(&e, &frame, c, true), None);
    halves(&pixels(&e), GREEN, BLUE);

    let shaded = [
        command(1059, &[&[c, 1, 2][..], &PS].concat()),
        command(1061, &[c, 2, 1]),
        draw,
    ]
    .concat();
    assert_eq!(run(&e, &shaded, c, true), None);
    halves(&pixels(&e), RED, BLUE);

    // Another context and a global command fault as commands, a target the
    // process may not write as memory.
    for (packet, reason) in [
        (command(1057, &[OTHER, 1, 0xff00_00ff, 0, 0]), 5),
        (command(1041, &[TARGET]), 5),
        (command(1050, &[c, 2, 99, 0, 0]), 4),
    ] {
        assert_eq!(run(&e, &packet, c, true), Some(reason));
    }
    halves(&pixels(&e), RED, BLUE);

    // A point stretch from one level of the target into the next, as the
    // D3D9 runtime generates mips: no snapshot, and the level halves too.
    let (w, h) = (W / 2, H / 2);
    let stretch = command(
        1043,
        &[
            TARGET, 0, 0, TARGET, 0, 1, 0, 0, 0, W, H, 1, 0, 0, 0, w, h, 1, 0,
        ],
    );
    assert_eq!(run(&e, &stretch, c, true), None);
    let pages: Vec<u64> = (0..16).map(|i| 0x200_0000 + i * 4096).collect();
    e.page(&paging(1, 0, 1, AT[0], 0x1_0000, &pages));
    let level = e
        .guest
        .read(pages[0] + u64::from(W * H * 4), (w * h * 4) as usize);
    for (i, pixel) in level.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let expected = if x + y < 3 { RED } else { BLUE };
        assert_eq!(*pixel, expected, "level 1 pixel {x},{y}");
    }
}
