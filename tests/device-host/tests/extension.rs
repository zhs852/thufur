//! The native extension as the Windows kernel driver uses it: fenced
//! packets on two contexts, a fault that stops only its own context,
//! paging between the segment and guest pages, segment primaries flipped
//! at VSync and paced while the host shows no display, a pointer, a window
//! head, saved state, and a driver releasing and reinstalling its channels.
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

mod dx12 {
    use super::*;
    use thufur_driver_protocol::registers::{D12_BARRIER, D12_COPY_IMAGE, D12_SURFACE};

    pub const SPACE: u32 = 3;
    /// In the second window of 2 GiB, so the window table is in use.
    pub const VA: u64 = 1 << 31;
    pub const PAGE: u64 = thufur_driver_protocol::registers::PAGE_BYTES;

    pub const SURFACE: u32 = 0x4000_0001;

    pub use thufur_device_host::command3d as command;

    pub const HEAP: u64 = VA;
    pub const CONSTANTS: u64 = VA + PAGE;
    pub const STAGING: u64 = VA + 2 * PAGE;
    pub const TEXTURE: u64 = VA + 4 * PAGE;
    pub const UAVS: u64 = VA + 10 * PAGE;
    pub const WIDE: u64 = VA + 11 * PAGE;
    pub const READBACK: u64 = VA + 15 * PAGE;
    pub const FLOATS: u32 = 25;
    pub const TEXTURE_RECORD: [u32; 8] = [descriptor::SRV_IMAGE, 11, 0, 0, 0, 0, 0, 0];

    pub fn surface(
        sid: u32,
        at: u64,
        format: u32,
        flags: u32,
        [width, height]: [u32; 2],
        mips: u32,
    ) -> Vec<u32> {
        let [low, high] = va(at);
        command(
            D12_SURFACE,
            &[sid, low, high, format, flags, width, height, 1, 2, mips, 0],
        )
    }

    pub fn copy_and_barrier(
        sid: u32,
        [width, height]: [u32; 2],
        at: u64,
        pitch: u32,
        upload: bool,
    ) -> Vec<u32> {
        let [low, high] = va(at);
        let slice = pitch * height;
        let upload = u32::from(upload);
        let mut batch = command(
            D12_COPY_IMAGE,
            &[
                sid, 0, 0, 0, 0, 0, 0, width, height, 1, low, high, pitch, slice, upload,
            ],
        );
        batch.extend(command(D12_BARRIER, &[]));
        batch
    }

    pub fn bind_shader(p: &Pipeline, sid: u32, stage: u32, tokens: &[u32]) {
        let offset = p.define_shader(sid, stage, tokens, 6);
        p.send(1203, &[p.cid, sid, p.shaders(), offset]);
        p.send(1150, &[sid, stage]);
    }

    pub fn check_draw(p: &Pipeline, e: &Extension, commands: &[u32], expected: [f32; 4]) {
        p.clear([1.0, 0.0, 0.0, 1.0]);
        e.execute(commands);
        p.filled(expected);
    }

    pub fn va(value: u64) -> [u32; 2] {
        [value as u32, (value >> 32) as u32]
    }

    pub fn setup(guest: &Guest) -> (Pipeline<'_>, Extension<'_>) {
        let p = green_pipeline(guest);
        let e = Extension::negotiate(guest);
        assert_ne!(
            e.get(thufur_driver_protocol::registers::REG_WINDOW_BITS),
            0,
            "backend has no D3D12 VA windows"
        );
        e.command(4, &[0, u64::from(SPACE), 0]);
        let pages: Vec<u64> = (0..16).map(|n| n * PAGE).collect();
        e.page(&paging(4, SPACE, 3, VA, 16 * PAGE, &pages));
        (p, e)
    }
}

/// D3D12's binding: a descriptor the guest writes in its heap reaches a view
/// and a constant buffer through VA windows, and a surface placed by VA keeps
/// its pixels when paging moves it.
#[test]
#[ignore = "needs a backend: make check"]
fn d3d12() {
    use dx12::*;
    let guest = Guest::new(options());
    let (p, e) = setup(&guest);
    texture_bindings(&p, &e);

    // A placement just below the mapped run must not pick its first page.
    // An incompatible view, a misaligned heap and a short command also fault.
    let [low, high] = va(VA - PAGE);
    let gap = [SURFACE + 15, low, high, FLOATS, 64, 8, 8, 1, 2, 1, 0];
    let view = [30, SURFACE, 66, PLANE, 0, 1, 0, 1, 0, 0, 0x1688];
    for invalid in [
        command(98308, &gap),
        command(98306, &view),
        command(98311, &[0, 0, 4, 0]),
        command(98321, &[0]),
    ] {
        let bad = e.submit(&bytes(&invalid), 0, 0);
        let mut records = Vec::new();
        wait(|| {
            records = e.records();
            e.fence() >= bad || !records.is_empty()
        });
        assert_eq!(records.first().map(|r| r.serial), Some(bad));
        e.command(6, &[0]);
        e.records();
    }

    // A reset takes the address space with what it placed, which the device
    // never charged: its own surfaces are admitted and drawn again.
    e.command(9, &[3]);
    e.command(10, &[]);
    drop((e, p));
    let p = green_pipeline(&guest);
    p.draw();
    p.filled(GREEN);
}

/// Runs `part` where `texture_bindings` left an address space, with the
/// mapping a typed UAV's view names. A device that lacks what one part needs
/// still runs the others.
fn in_space(part: impl FnOnce(&Pipeline, &Extension, u32)) {
    use thufur_driver_protocol::registers::{D3D12_VIEW_ACCESS, REG_D3D12_FEATURES};
    let guest = Guest::new(options());
    let (p, e) = dx12::setup(&guest);
    let uav = if e.get(REG_D3D12_FEATURES) & D3D12_VIEW_ACCESS != 0 {
        thufur_driver_protocol::dx12::UAV_MAPPING
    } else {
        0x1688
    };
    texture_bindings(&p, &e);
    part(&p, &e, uav);
}

macro_rules! parts {
    ($($test:ident: $part:expr;)*) => {$(
        #[test]
        #[ignore = "needs a backend: make check"]
        fn $test() {
            in_space($part);
        }
    )*};
}

parts! {
    d3d12_typed_uavs: typed_uavs;
    d3d12_indexed_views: indexed_views;
    d3d12_descriptor_heaps: |p, e, _| descriptor_heaps(p, e);
    d3d12_atomics_and_dispatch: atomics_and_dispatch;
    d3d12_indirect_draws: |p, e, _| indirect_draws(p, e);
    d3d12_pipeline_marks: |p, e, _| pipeline_marks(p, e);
    d3d12_paging_views: |p, e, _| paging_views(p, e);
    d3d12_sample_counts: |p, e, _| sample_counts(p, e);
    d3d12_stream_output: |p, e, _| stream_output(p, e);
    d3d12_reserved_textures: |p, e, _| reserved_textures(p, e);
}

fn texture_bindings(p: &Pipeline, e: &Extension) {
    use dx12::*;
    let guest = p.guest;
    const PIXEL: &str = "
        ps_5_0
        dcl_constantbuffer cb0[1], immediateIndexed
        dcl_resource_texture2d (float,float,float,float) t3
        dcl_output o0.xyzw
        dcl_temps 1
        ld r0.xyzw, l(1, 2, 0, 0), t3.xyzw
        add o0.xyzw, r0.xyzw, cb0[0].xyzw
        ret
    ";
    // Texel (1, 2) of an 8x8 float texture is what the copy puts there.
    let mut texels = vec![0.0f32; 8 * 8 * 4];
    texels[(2 * 8 + 1) * 4..(2 * 8 + 2) * 4].copy_from_slice(&[0.25, 0.5, 0.0, 1.0]);
    let raw: Vec<u8> = texels.iter().flat_map(|v| v.to_le_bytes()).collect();
    guest.write(SEGMENT + 2 * PAGE, &raw);
    guest.write(SEGMENT + PAGE, &bytes(&floats(&[0.25, 0.0, 0.5, 0.0])));
    // A texture view at heap index 7: table offset 5 + word 2's value.
    guest.write(SEGMENT + 7 * 32, &bytes(&TEXTURE_RECORD));

    let mut commands = surface(SURFACE, TEXTURE, FLOATS, 64, [8, 8], 1);
    commands.extend(copy_and_barrier(SURFACE, [8, 8], STAGING, 8 * 16, true));
    commands.extend(command(
        98306,
        &[11, SURFACE, FLOATS, PLANE, 0, 1, 0, 1, 0, 0, 0x1688],
    ));
    // Mesa's null sampler: anisotropic, with a count of 0; then a LOD range
    // without bounds.
    commands.extend(command(
        98307,
        &[0, 0x55, 0x0001_0101, 0, 0x100, 0, 0, 0, 0, 0, 0],
    ));
    let unbounded = [f32::NEG_INFINITY, f32::INFINITY].map(f32::to_bits);
    commands.extend(command(
        98307,
        &[
            1,
            0x15,
            0x0001_0101,
            0,
            0x101,
            0,
            0,
            0,
            0,
            unbounded[0],
            unbounded[1],
        ],
    ));
    let mut heaps = va(HEAP).to_vec();
    heaps.extend([0, 0]);
    commands.extend(command(98311, &heaps));
    // Root word 0 holds the table's offset, word 2 and 3 the CBV.
    let mut root = vec![0, 0, 2, 0];
    root.extend(va(CONSTANTS));
    commands.extend(command(98310, &root));
    e.execute(&commands);

    // t3 is table word 0 at offset 5; b0 is a root descriptor at word 2.
    let mut tokens = sm4::assemble(PIXEL);
    tokens.extend([0x08a9_2d13, 2]);
    tokens.extend([1, 0, 3, 3, 0, 0, 5]);
    tokens.extend([0, 0, 0, 0, 1, 2, 0]);
    bind_shader(p, 7, 2, &tokens);
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
    // An R8G8 view mapped (R, R, R, G), as Mesa views Godot's glyph atlases,
    // samples its alpha from green rather than the 1 of a format without
    // alpha; s0 is static sampler 1, linear, on texel (1, 2)'s center.
    const RG8: u32 = 84;
    let mut tokens = sm4::assemble(
        "
        ps_5_0
        dcl_constantbuffer cb0[1], immediateIndexed
        dcl_sampler s0, mode_default
        dcl_resource_texture2d (float,float,float,float) t3
        dcl_output o0.xyzw
        dcl_temps 1
        sample_l r0.xyzw, l(0.1875, 0.3125, 0, 0), t3.xyzw, s0, l(0.0)
        add o0.xyzw, r0.xyzw, cb0[0].xyzw
        ret
    ",
    );
    tokens.extend([0x08a9_2d13, 3]);
    tokens.extend([1, 0, 3, 3, 0, 0, 5]);
    tokens.extend([0, 0, 0, 0, 1, 2, 0]);
    tokens.extend([3, 0, 0, 0, 3, 1, 0]);
    bind_shader(p, 18, 2, &tokens);
    let mut texels = [0u8; 8 * 8 * 2];
    texels[(2 * 8 + 1) * 2] = 255;
    guest.write(SEGMENT + 3 * PAGE, &texels);
    let mut commands = surface(SURFACE + 9, VA + 7 * PAGE, RG8, 64, [8, 8], 1);
    commands.extend(copy_and_barrier(
        SURFACE + 9,
        [8, 8],
        VA + 3 * PAGE,
        8 * 2,
        true,
    ));
    commands.extend(command(
        98306,
        &[11, SURFACE + 9, RG8, PLANE, 0, 1, 0, 1, 0, 0, 0x1200],
    ));
    e.execute(&commands);
    check_draw(p, e, &DRAW, [1.25, 1.0, 1.5, 0.0]);
    let view = [11, SURFACE, FLOATS, PLANE, 0, 1, 0, 1, 0, 0, 0x1688];
    e.execute(&command(98306, &view));
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
    // Point sampling finds texel (1, 2): through DDI 0102's non-normalized
    // coordinates (sampler 2, flagged) at its center and at its corner, and
    // through normalized ones (sampler 3) just short of the next texel, which
    // D3D12 requires never to round up.
    let mut samplers = Vec::new();
    for (index, flags) in [(2, 1), (3, 0)] {
        samplers.extend(command(
            98307,
            &[index, 0, 0x0003_0303, 0, 0x101, 0, 0, 0, 0, 0, 0, flags],
        ));
    }
    e.execute(&samplers);
    let below = 2.0f32 / 8.0 - 2.0f32.powi(-22);
    for (sid, sampler, u, v) in [
        (26, 2, 1.5, 2.5),
        (27, 2, 1.0, 2.0),
        (28, 3, below, 2.5 / 8.0),
    ] {
        let mut tokens = sm4::assemble(&format!(
            "
            ps_5_0
            dcl_constantbuffer cb0[1], immediateIndexed
            dcl_sampler s0, mode_default
            dcl_resource_texture2d (float,float,float,float) t3
            dcl_output o0.xyzw
            dcl_temps 1
            sample_l r0.xyzw, l({u:?}, {v:?}, 0, 0), t3.xyzw, s0, l(0.0)
            add o0.xyzw, r0.xyzw, cb0[0].xyzw
            ret
        "
        ));
        tokens.extend([0x08a9_2d13, 3]);
        tokens.extend([1, 0, 3, 3, 0, 0, 5]);
        tokens.extend([0, 0, 0, 0, 1, 2, 0]);
        tokens.extend([3, 0, 0, 0, 3, sampler, 0]);
        bind_shader(p, sid, 2, &tokens);
        check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
    }
    // The same with b0 as root constants in words 8 to 11.
    let mut tokens = sm4::assemble(PIXEL);
    tokens.extend([0x08a9_2d13, 2]);
    tokens.extend([1, 0, 3, 3, 0, 0, 5]);
    tokens.extend([0, 0, 0, 0, 2, 8, 0]);
    bind_shader(p, 13, 2, &tokens);
    let mut words = vec![0, 8];
    words.extend(floats(&[0.25, 0.0, 0.5, 0.0]));
    e.execute(&command(98310, &words));
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);

    // The view words after the root signature's 64: a shader reads them as
    // constants, and a view's viewport offset picks the viewport the draw
    // uses, here a single pixel.
    let mut tokens = sm4::assemble(
        "
        ps_5_0
        dcl_constantbuffer cb0[1], immediateIndexed
        dcl_output o0.xyzw
        mov o0.xyzw, cb0[0].xyzw
        ret
    ",
    );
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([0, 0, 0, 0, 2, 64, 0]);
    bind_shader(p, 20, 2, &tokens);
    let view = |words: [u32; 4]| {
        let mut root = vec![0, 64];
        root.extend(words);
        e.execute(&command(98310, &root));
    };
    let [quarter, one] = [0.25f32, 1.0].map(f32::to_bits);
    view([quarter, 0, 0, one]);
    check_draw(p, e, &DRAW, [0.25, 0.0, 0.0, 1.0]);
    let mut viewports = vec![0];
    viewports.extend(floats(&[
        0.0, 0.0, 8.0, 8.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0,
    ]));
    p.send(1174, &viewports);
    view([quarter, 0, 1, one]);
    p.clear([1.0, 0.0, 0.0, 1.0]);
    e.execute(&DRAW);
    let pixels = p.read();
    assert_eq!(pixels[0], [0.25, 0.0, f32::from_bits(1), 1.0]);
    assert!(
        pixels[1..]
            .iter()
            .all(|&pixel| pixel == [1.0, 0.0, 0.0, 1.0])
    );
    view([0; 4]);
    p.viewport(0, 0, 8, 8);
    p.send(1150, &[7, 2]);
}

fn typed_uavs(p: &Pipeline, e: &Extension, uav: u32) {
    use dx12::*;
    let guest = p.guest;
    // A typed UAV store converts as D3D's data conversion rules say: an
    // integer out of a narrower format's range clamps to it.
    const STORES: &str = "
        ps_5_0
        dcl_uav_typed_buffer (uint,uint,uint,uint) u1
        dcl_uav_typed_buffer (uint,uint,uint,uint) u2
        dcl_uav_typed_buffer (sint,sint,sint,sint) u3
        dcl_output o0.xyzw
        store_uav_typed u1.xyzw, l(0, 0, 0, 0), l(2000, 5, 1023, 4)
        store_uav_typed u2.xyzw, l(0, 0, 0, 0), l(70000, 0, 0, 0)
        store_uav_typed u3.xyzw, l(0, 0, 0, 0), l(-200, 0, 0, 0)
        mov o0.xyzw, l(0.5, 0.5, 0.5, 1.0)
        ret
    ";
    for (index, layout, stride, at) in [
        (10u64, typed::layout(typed::R10G10B10A2_UINT, 4, 1), 4, 0),
        (11, typed::layout(typed::UINT, 2, 1), 2, 16),
        (12, typed::layout(typed::SINT, 1, 1), 1, 32),
    ] {
        let mut record = vec![descriptor::UAV_TYPED, layout, stride, stride];
        record.extend(va(UAVS + at));
        record.extend([0, 0]);
        guest.write(SEGMENT + index * 32, &bytes(&record));
    }
    guest.write(SEGMENT + 10 * PAGE, &[0; 48]);
    // u1 to u3 are table word 0 at offset 8, heap indices 10 to 12.
    let mut tokens = sm4::assemble(STORES);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 1, 3, 0, 0, 8]);
    bind_shader(p, 9, 2, &tokens);
    e.execute(&DRAW);
    let stored = guest.read(SEGMENT + 10 * PAGE, 48);
    let word = |at: usize| u32::from_le_bytes(stored[at..at + 4].try_into().unwrap());
    assert_eq!(word(0), 1023 | 5 << 10 | 1023 << 20 | 3 << 30);
    assert_eq!(word(16), 0xffff);
    assert_eq!(word(32), 0x80);

    // Formats the backend cannot read and write in place load and store through an
    // integer view of their texels that the descriptor names beside the
    // typed one: 32-bit R11G11B10_FLOAT, 64-bit R32G32_FLOAT and 16-bit
    // R8G8_SNORM, each 8x8, every pixel doubling or negating its own texel.
    const PACKED: &str = "
        ps_5_0
        dcl_uav_typed_texture2d (float,float,float,float) u1
        dcl_uav_typed_texture2d (float,float,float,float) u2
        dcl_uav_typed_texture2d (float,float,float,float) u3
        dcl_input_ps_siv linear noperspective v0.xy, position
        dcl_output o0.xyzw
        dcl_temps 2
        ftou r0.xy, v0.xyxx
        ld_uav_typed r1.xyzw, r0.xyyy, u1.xyzw
        add r1.xyzw, r1.xyzw, r1.xyzw
        store_uav_typed u1.xyzw, r0.xyyy, r1.xyzw
        ld_uav_typed r1.xyzw, r0.xyyy, u2.xyzw
        add r1.xyzw, r1.xyzw, r1.xyzw
        store_uav_typed u2.xyzw, r0.xyyy, r1.xyzw
        ld_uav_typed r1.xyzw, r0.xyyy, u3.xyzw
        mul r1.xyzw, r1.xyzw, l(-1.0, -1.0, -1.0, -1.0)
        store_uav_typed u3.xyzw, r0.xyyy, r1.xyzw
        mov o0.xyzw, l(0.5, 0.5, 0.5, 1.0)
        ret
    ";
    let small = |exponent: u32, shift: u32| exponent << shift;
    let rg11b10 = |r: u32, g: u32, b: u32| small(r, 6) | small(g, 6) << 11 | small(b, 5) << 22;
    let pair = |a: f32, b: f32| [a.to_le_bytes(), b.to_le_bytes()].concat();
    // (1, 0.5, 0.25) doubles; (1.5, -3) doubles; (64, -127) negates.
    struct Packed {
        format: u32,
        integer: u32,
        unit: u32,
        layout: u32,
        before: Vec<u8>,
        after: Vec<u8>,
    }
    let formats = [
        Packed {
            format: 66,
            integer: 77,
            unit: 4,
            layout: typed::layout(typed::R11G11B10_FLOAT, 4, 1),
            before: rg11b10(15, 14, 13).to_le_bytes().to_vec(),
            after: rg11b10(16, 15, 14).to_le_bytes().to_vec(),
        },
        Packed {
            format: 36,
            integer: 54,
            unit: 8,
            layout: typed::layout(typed::FLOAT, 4, 2),
            before: pair(1.5, -3.0),
            after: pair(3.0, -6.0),
        },
        Packed {
            format: 132,
            integer: 89,
            unit: 2,
            layout: typed::layout(typed::SNORM, 1, 2),
            before: vec![64, 0x81],
            after: vec![0xc0, 0x7f],
        },
    ];
    let mut commands = Vec::new();
    for (n, f) in formats.iter().enumerate() {
        let n = n as u32;
        let (sid, at) = (SURFACE + 1 + n, VA + (12 + u64::from(n)) * PAGE);
        commands.extend(surface(sid, at, f.format, 64, [8, 8], 1));
        guest.write(SEGMENT + 15 * PAGE, &f.before.repeat(64));
        commands.extend(copy_and_barrier(sid, [8, 8], READBACK, 8 * f.unit, true));
        e.execute(&commands);
        commands.clear();
        // The typed view at 20 + 2n, the integer one at 21 + 2n; u1 to u3
        // are heap indices 13 to 15.
        for (view, format) in [(20 + 2 * n, f.format), (21 + 2 * n, f.integer)] {
            commands.extend(command(
                98306,
                &[view, sid, format, PLANE, 0, 1, 0, 1, 0, 0, uav],
            ));
        }
        let record = [
            descriptor::UAV_IMAGE,
            20 + 2 * n,
            21 + 2 * n,
            f.layout,
            0,
            0,
            0,
            0,
        ];
        guest.write(SEGMENT + u64::from(13 + n) * 32, &bytes(&record));
    }
    e.execute(&commands);
    let mut tokens = sm4::assemble(PACKED);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 1, 3, 0, 0, 11]);
    bind_shader(p, 12, 2, &tokens);
    e.execute(&DRAW);
    for (n, f) in formats.iter().enumerate() {
        let sid = SURFACE + 1 + n as u32;
        e.execute(&copy_and_barrier(sid, [8, 8], READBACK, 8 * f.unit, false));
        let stored = guest.read(SEGMENT + 15 * PAGE, 64 * f.unit as usize);
        assert_eq!(stored, f.after.repeat(64), "packed format {n}");
    }
}

fn indexed_views(p: &Pipeline, e: &Extension, uav: u32) {
    use dx12::*;
    let guest = p.guest;
    // An SM5.1 UAV array whose element a register selects, as Godot's
    // shaders index image arrays: r0.x + 1 picks u0[1] of u0[0:1], heap
    // index 2 + 14 + 1, so only the second image takes the store.
    const INDEXED: &str = "
        ps_5_1
        dcl_uav_typed_texture2d (float,float,float,float) u0[0:1], space=0
        dcl_output o0.xyzw
        dcl_temps 1
        mov r0.x, l(0)
        store_uav_typed u0[r0.x + 1].xyzw, l(0, 0, 0, 0), l(0.25, 0.5, 0.75, 1.0)
        mov o0.xyzw, l(0.5, 0.5, 0.5, 1.0)
        ret
    ";
    let mut commands = Vec::new();
    for n in 0..2u32 {
        let sid = SURFACE + 10 + n;
        commands.extend(surface(
            sid,
            VA + (8 + u64::from(n)) * PAGE,
            FLOATS,
            64,
            [8, 8],
            1,
        ));
        commands.extend(command(
            98306,
            &[50 + n, sid, FLOATS, PLANE, 0, 1, 0, 1, 0, 0, uav],
        ));
        let record = [descriptor::UAV_IMAGE, 50 + n, 0, 0, 0, 0, 0, 0];
        guest.write(SEGMENT + u64::from(16 + n) * 32, &bytes(&record));
    }
    e.execute(&commands);
    let mut tokens = sm4::assemble(INDEXED);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 1, 0, 0, 14]);
    bind_shader(p, 19, 2, &tokens);
    e.execute(&DRAW);
    for (n, texel) in [(0, [0.0; 4]), (1, [0.25, 0.5, 0.75, 1.0])] {
        e.execute(&copy_and_barrier(
            SURFACE + 10 + n,
            [1, 1],
            READBACK,
            16,
            false,
        ));
        assert_eq!(
            guest.read(SEGMENT + 15 * PAGE, 16),
            bytes(&floats(&texel)),
            "image {n}"
        );
    }

    // A plain register beside an array of its shape that a register indexes,
    // as Godot's material texture beside its scene arrays: t1[5] is range 1
    // at its first element, so it reads its own descriptor, heap index
    // 2 + 30, and not the one after it, which views the empty image.
    const PLAIN: &str = "
        ps_5_1
        dcl_resource_texture2d (float,float,float,float) t0[0:1], space=0
        dcl_resource_texture2d (float,float,float,float) t1[5:5], space=0
        dcl_output o0.xyzw
        dcl_temps 2
        mov r0.x, l(0)
        ld r1.xyzw, l(0, 0, 0, 0), t0[r0.x + 0].xyzw
        ld r0.xyzw, l(0, 0, 0, 0), t1[5].xyzw
        mov o0.xyzw, r0.xyzw
        ret
    ";
    for (index, view) in [(30, 50), (31, 51), (32, 51), (33, 50)] {
        let record = [descriptor::SRV_IMAGE, view, 0, 0, 0, 0, 0, 0];
        guest.write(SEGMENT + index * 32, &bytes(&record));
    }
    let mut tokens = sm4::assemble(PLAIN);
    tokens.extend([0x08a9_2d13, 2]);
    tokens.extend([1, 0, 0, 1, source::TABLE, 0, 28]);
    tokens.extend([1, 0, 5, 5, source::TABLE, 0, 30]);
    bind_shader(p, 22, 2, &tokens);
    check_draw(p, e, &DRAW, [0.25, 0.5, 0.75, 1.0]);
}

fn descriptor_heaps(p: &Pipeline, e: &Extension) {
    use dx12::*;
    let guest = p.guest;
    // Shader model 6.6's heaps, which a register indexes as ranges of the
    // system's space: a texture and a sampler from each heap, a constant
    // buffer, and raw, structured and typed UAV buffers, each of its own
    // range ID.
    const HEAPED: &str = "
        ps_5_1
        dcl_constantbuffer cb0[0:0xffffffff][1], dynamicIndexed, space=0xfffffff1
        dcl_sampler s0[0:0xffffffff], mode_default, space=0xfffffff1
        dcl_resource_texture2d (float,float,float,float) t0[0:0xffffffff], space=0xfffffff1
        dcl_uav_raw u0[0:0xffffffff], space=0xfffffff1
        dcl_uav_structured u1[0:0xffffffff], 8, space=0xfffffff1
        dcl_uav_typed_buffer (uint,uint,uint,uint) u2[0:0xffffffff], space=0xfffffff1
        dcl_resource_raw t1[0:0xffffffff], space=0xfffffff1
        dcl_resource_buffer (uint,uint,uint,uint) t2[0:0xffffffff], space=0xfffffff1
        dcl_output o0.xyzw
        dcl_temps 3
        mov r0.xyzw, l(7, 2, 20, 21)
        sample_l r1.xyzw, l(0.1875, 0.3125, 0, 0), t0[r0.x + 0].xyzw, s0[r0.y + 0], l(0.0)
        mov r2.xyzw, cb0[r0.z + 0][0].xyzw
        add r1.xyzw, r1.xyzw, r2.xyzw
        store_raw u0[r0.w + 0].x, l(4), l(0x1234)
        store_structured u1[r0.w + 1].x, l(1), l(4), l(0x5678)
        store_uav_typed u2[r0.w + 2].xyzw, l(0, 0, 0, 0), l(2000, 5, 1023, 4)
        ld_raw r2.x, l(4), t1[r0.w + 3].xxxx
        ld r2.y, l(2, 0, 0, 0), t2[r0.w + 4].yxzw
        store_raw u0[r0.w + 0].xy, l(8), r2.xyxx
        mov o0.xyzw, r1.xyzw
        ret
    ";
    const SAMPLER_HEAP: u64 = VA + 5 * PAGE;
    const MEMORY: u64 = UAVS + 512;
    let uint = typed::layout(typed::UINT, 4, 1);
    let records: [(u64, [u32; 4], u64); 6] = [
        (20, [descriptor::CBV, 0, 16, 0], CONSTANTS),
        (24, [descriptor::SRV_RAW, 0, 16, 4], MEMORY + 48),
        (25, [descriptor::SRV_TYPED, uint, 16, 4], MEMORY + 48),
        (21, [descriptor::UAV_RAW, 0, 16, 0], MEMORY),
        (22, [descriptor::UAV_STRUCTURED, 0, 16, 8], MEMORY + 16),
        (
            23,
            [
                descriptor::UAV_TYPED,
                typed::layout(typed::R10G10B10A2_UINT, 4, 1),
                4,
                4,
            ],
            MEMORY + 32,
        ),
    ];
    for (index, head, at) in records {
        let mut record = head.to_vec();
        record.extend(va(at));
        record.extend([0, 0]);
        guest.write(SEGMENT + index * 32, &bytes(&record));
    }
    guest.write(SEGMENT + 10 * PAGE + 512, &[0; 48]);
    guest.write(SEGMENT + 10 * PAGE + 560, &bytes(&[0x11, 0x22, 0x33, 0x44]));
    let sampler = [descriptor::SAMPLER, 1, 0, 0, 0, 0, 0, 0];
    guest.write(SEGMENT + 5 * PAGE + 2 * 32, &bytes(&sampler));
    let mut heaps = va(HEAP).to_vec();
    heaps.extend(va(SAMPLER_HEAP));
    e.execute(&command(98311, &heaps));
    let mut tokens = sm4::assemble(HEAPED);
    tokens.extend([0x08a9_2d13, 4]);
    for kind in 0..4 {
        tokens.extend([
            kind,
            HEAP_SPACE,
            0,
            u32::MAX,
            source::HEAP,
            u32::from(kind == 3),
            0,
        ]);
    }
    bind_shader(p, 21, 2, &tokens);
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
    let stored = guest.read(SEGMENT + 10 * PAGE + 512, 48);
    let word = |at: usize| u32::from_le_bytes(stored[at..at + 4].try_into().unwrap());
    let packed = 1023 | 5 << 10 | 1023 << 20 | 3 << 30;
    let words = [word(4), word(8), word(12), word(16 + 12), word(32)];
    assert_eq!(words, [0x1234, 0x22, 0x33, 0x5678, packed]);
    let mut heaps = va(HEAP).to_vec();
    heaps.extend([0, 0]);
    e.execute(&command(98311, &heaps));
    p.send(1150, &[7, 2]);

    // The driver's R32G32B32A32_FLOAT alias at 2000 grows the table past
    // its first 1024 entries. The earlier root block reads the grown one.
    let grown = [2000, SURFACE, 122, PLANE, 0, 1, 0, 1, 0, 0, 0x1688];
    e.execute(&command(98306, &grown));
    guest.write(SEGMENT + 7 * 32, &bytes(&[4, 2000, 0, 0, 0, 0, 0, 0]));
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
    // A placed surface takes a freed kernel surface's slot.
    const LEGACY: u32 = 0x77;
    guest.define(LEGACY, 68, 8, 8, 0);
    let view = [41, LEGACY, 68, PLANE, 0, 1, 0, 1, 0, 0, 0x1688];
    e.execute(&command(98306, &view));
    guest.send(1041, &[LEGACY]);
    e.execute(&surface(SURFACE + 8, VA + 6 * PAGE, FLOATS, 64, [4, 4], 1));
    // Both a stale view and one past the table read as unbound.
    for index in [41, 1 << 20] {
        guest.write(SEGMENT + 7 * 32, &bytes(&[4, index, 0, 0, 0, 0, 0, 0]));
        check_draw(p, e, &DRAW, [0.25, 0.0, 0.5, 0.0]);
    }
}

fn atomics_and_dispatch(p: &Pipeline, e: &Extension, uav: u32) {
    use dx12::*;
    let guest = p.guest;
    // 64-bit atomics through a root UAV: each of the 64 pixels adds a value
    // whose low words carry, raises a maximum and tries to claim a word
    // pair, and stores the sum it saw. Atomic adds see every multiple of the
    // value once.
    const ATOMICS: &str = "
        ps_5_0
        dcl_uav_raw u0
        dcl_input_ps_siv linear noperspective v0.xy, position
        dcl_output o0.xyzw
        dcl_temps 4
        ftou r0.xy, v0.xyxx
        imad r0.z, r0.y, l(8), r0.x
        atomic64_add r1.xy, u0, l(0), l(0x80000001, 1, 0, 0)
        mov r2.xy, r0.zzzz
        atomic64_umax r3.xy, u0, l(8), r2.xyxx
        iadd r2.x, r0.z, l(1)
        mov r2.y, l(0xabc)
        atomic64_cmp_exch r3.xy, u0, l(16), l(0, 0, 0, 0), r2.xyxx
        imad r0.w, r0.z, l(8), l(64)
        store_raw u0.xy, r0.w, r1.xyxx
        mov o0.xyzw, l(0.5, 0.5, 0.5, 1.0)
        ret
    ";
    guest.write(SEGMENT + 11 * PAGE, &[0; 1024]);
    let mut tokens = sm4::assemble(ATOMICS);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 10, 2, &tokens);
    let mut root = vec![0, 4];
    root.extend(va(WIDE));
    e.execute(&command(98310, &root));
    e.execute(&DRAW);
    let stored = guest.read(SEGMENT + 11 * PAGE, 64 + 8 * 64);
    let pair = |at: usize| u64::from_le_bytes(stored[at..at + 8].try_into().unwrap());
    let step = 0x1_8000_0001u64;
    assert_eq!(pair(0), 64 * step);
    assert_eq!(pair(8), 63 << 32 | 63);
    assert_eq!(pair(16) >> 32, 0xabc);
    assert!((1..=64).contains(&(pair(16) as u32)));
    let mut seen: Vec<u64> = (0..64).map(|n| pair(64 + 8 * n) / step).collect();
    seen.sort_unstable();
    assert_eq!(seen, (0..64).collect::<Vec<_>>());
    // The same on texels of an R32G32_UINT image, as SM6.6 requires them,
    // with the integer view and layout a host that cannot store the format
    // in place takes; u1 is heap index 18.
    const TEXELS: &str = "
        ps_5_0
        dcl_uav_typed_texture2d (uint,uint,uint,uint) u1
        dcl_input_ps_siv linear noperspective v0.xy, position
        dcl_output o0.xyzw
        dcl_temps 4
        ftou r0.xy, v0.xyxx
        imad r0.z, r0.y, l(8), r0.x
        atomic64_add r1.xy, u1, l(0, 0, 0, 0), l(0x80000001, 1, 0, 0)
        mov r2.xy, r0.zzzz
        atomic64_umax r3.xy, u1, l(1, 0, 0, 0), r2.xyxx
        iadd r2.x, r0.z, l(1)
        mov r2.y, l(0xabc)
        atomic64_cmp_exch r3.xy, u1, l(2, 0, 0, 0), l(0, 0, 0, 0), r2.xyxx
        mov o0.xyzw, l(0.5, 0.5, 0.5, 1.0)
        ret
    ";
    const WIDE_SURFACE: u32 = SURFACE + 12;
    let mut commands = surface(WIDE_SURFACE, VA + 10 * PAGE, 58, 64, [8, 8], 1);
    guest.write(SEGMENT + 15 * PAGE, &[0; 512]);
    commands.extend(copy_and_barrier(WIDE_SURFACE, [8, 8], READBACK, 64, true));
    for (view, format) in [(60, 58), (61, 54)] {
        commands.extend(command(
            98306,
            &[view, WIDE_SURFACE, format, PLANE, 0, 1, 0, 1, 0, 0, uav],
        ));
    }
    e.execute(&commands);
    let record = [
        descriptor::UAV_IMAGE | 1 << 12,
        60,
        61,
        typed::layout(typed::UINT, 4, 2),
        0,
        0,
        0,
        0,
    ];
    guest.write(SEGMENT + 18 * 32, &bytes(&record));
    let mut tokens = sm4::assemble(TEXELS);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 1, 1, 0, 0, 16]);
    bind_shader(p, 23, 2, &tokens);
    e.execute(&DRAW);
    e.execute(&copy_and_barrier(WIDE_SURFACE, [8, 8], READBACK, 64, false));
    let stored = guest.read(SEGMENT + 15 * PAGE, 24);
    let pair = |at: usize| u64::from_le_bytes(stored[at..at + 8].try_into().unwrap());
    assert_eq!(pair(0), 64 * step);
    assert_eq!(pair(8), 63 << 32 | 63);
    assert_eq!(pair(16) >> 32, 0xabc);
    assert!((1..=64).contains(&(pair(16) as u32)));
    // Every lane of 256 compute groups adds to the same words; lanes of one
    // SIMD group spinning on the lock one of them held hung the GPU.
    const CONTENDED: &str = "
        cs_5_0
        dcl_uav_raw u0
        dcl_temps 1
        dcl_thread_group 64, 1, 1
        atomic64_add r0.xy, u0, l(0), l(1, 0, 0, 0)
        ret
    ";
    guest.write(SEGMENT + 11 * PAGE, &[0; 8]);
    let mut tokens = sm4::assemble(CONTENDED);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 14, 6, &tokens);
    let mut root = vec![1, 4];
    root.extend(va(WIDE));
    e.execute(&command(98310, &root));
    e.execute(&command(1253, &[256, 1, 1]));
    let counted = guest.read(SEGMENT + 11 * PAGE, 8);
    assert_eq!(u64::from_le_bytes(counted.try_into().unwrap()), 256 * 64);
    // The same on groupshared words, whose low words carry, then one lane of
    // each group adds its group's total to the UAV.
    const SHARED: &str = "
        cs_5_0
        dcl_uav_raw u0
        dcl_tgsm_raw g0, 8
        dcl_input vThreadIDInGroupFlattened
        dcl_temps 2
        dcl_thread_group 64, 1, 1
        if_z vThreadIDInGroupFlattened.x
          store_raw g0.xy, l(0), l(0, 0, 0, 0)
        endif
        sync_g_t
        atomic64_add r0.xy, g0, l(0), l(0x80000001, 0, 0, 0)
        sync_g_t
        if_z vThreadIDInGroupFlattened.x
          ld_raw r1.xy, l(0), g0.xyxx
          atomic64_add r0.xy, u0, l(0), r1.xyxx
        endif
        ret
    ";
    guest.write(SEGMENT + 11 * PAGE, &[0; 8]);
    let mut tokens = sm4::assemble(SHARED);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 15, 6, &tokens);
    e.execute(&command(98310, &root));
    e.execute(&command(1253, &[256, 1, 1]));
    let counted = guest.read(SEGMENT + 11 * PAGE, 8);
    assert_eq!(
        u64::from_le_bytes(counted.try_into().unwrap()),
        256 * 64 * 0x8000_0001
    );
    // Dispatches between barriers, each reading what the one before wrote:
    // the barriers after the first sit inside one encoder, and the copy
    // after the last still sees the last result.
    const STEP: &str = "
        cs_5_0
        dcl_uav_raw u0
        dcl_temps 1
        dcl_thread_group 1, 1, 1
        ld_raw r0.x, l(0), u0.xxxx
        imad r0.x, r0.x, l(3), l(1)
        store_raw u0.x, l(0), r0.x
        ret
    ";
    guest.write(SEGMENT + 11 * PAGE, &bytes(&[1, 0, 0, 0, 0, 0, 0, 0]));
    let mut tokens = sm4::assemble(STEP);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 16, 6, &tokens);
    let mut batch = command(98310, &root);
    for _ in 0..3 {
        batch.extend(command(98316, &[]));
        batch.extend(command(1253, &[1, 1, 1]));
    }
    batch.extend(command(98316, &[]));
    let mut copy = va(WIDE + 16).to_vec();
    copy.extend(va(WIDE));
    copy.extend(va(16));
    batch.extend(command(98314, &copy));
    e.execute(&batch);
    let stepped = guest.read(SEGMENT + 11 * PAGE, 20);
    assert_eq!(stepped[..4], 40u32.to_le_bytes());
    assert_eq!(stepped[16..], 40u32.to_le_bytes());
    // An ExecuteIndirect of three dispatches with a count of two, which the
    // GPU reads.
    const ARGUMENTS: u64 = WIDE + 256;
    guest.write(SEGMENT + 11 * PAGE, &[0; 8]);
    guest.write(SEGMENT + 11 * PAGE + 256, &bytes(&[1; 9]));
    guest.write(SEGMENT + 11 * PAGE + 512, &bytes(&[2]));
    let mut tokens = sm4::assemble(CONTENDED);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 17, 6, &tokens);
    let mut words = vec![12, 3];
    words.extend(va(ARGUMENTS));
    words.extend(va(WIDE + 512));
    words.extend([2, 0, 0, 0]);
    let mut batch = command(98310, &root);
    batch.extend(command(98318, &words));
    e.execute(&batch);
    let counted = guest.read(SEGMENT + 11 * PAGE, 8);
    assert_eq!(u64::from_le_bytes(counted.try_into().unwrap()), 2 * 64);
}

fn pipeline_marks(p: &Pipeline, e: &Extension) {
    use dx12::*;
    /// A point on the center of pixel (0, 0).
    const POINT: &str = "
        vs_4_0
        dcl_output_siv o0.xyzw, position
        mov o0.xyzw, l(-0.875, 0.875, 0.5, 1.0)
        ret
    ";
    // A batch's marked pipelines are prepared before it runs, from the
    // state its commands bind up to each mark; one past a command that is
    // neither state nor work is prepared where it stands.
    for (slot, before) in [(1, command(1150, &[7, 2])), (2, command(98316, &[]))] {
        let mut batch = before;
        batch.extend(command(98322, &[slot, 1]));
        batch.extend(command(98305, &[slot]));
        batch.extend(DRAW);
        check_draw(p, e, &batch, [0.5, 0.5, 0.5, 1.0]);
    }

    // A mark after a pipeline statistics query begins prepares the draw
    // that counts, which runs its vertices through compute.
    p.send(1165, &[0, 3, 0]);
    p.send(1167, &[0, p.results()]);
    p.send(1168, &[0, 0]);
    let mut batch = command(1169, &[0]);
    batch.extend(command(98322, &[5, 1]));
    batch.extend(command(98305, &[5]));
    batch.extend(DRAW);
    batch.extend(command(1170, &[0]));
    check_draw(p, e, &batch, [0.5, 0.5, 0.5, 1.0]);

    // A slot's draws may or may not cover pixels, as a key leaves out the
    // viewport: one marked under a viewport that covers none prepares what a
    // covering one needs. Points are not pulled, so the two differ.
    p.shader(8, 1, POINT, 2);
    p.send(1160, &[2]);
    let viewport = |extent: f32| {
        let mut words = vec![0];
        words.extend(floats(&[0.0, 0.0, extent, extent, 0.0, 1.0]));
        command(1174, &words)
    };
    let mut batch = viewport(0.25);
    batch.extend(command(98322, &[4, 1]));
    batch.extend(command(98305, &[4]));
    batch.extend(DRAW);
    batch.extend(viewport(8.0));
    batch.extend(DRAW);
    p.clear([1.0, 0.0, 0.0, 1.0]);
    e.execute(&batch);
    assert_eq!(p.read()[0], [0.5, 0.5, 0.5, 1.0]);
    // A depth range past [0, 1], as Mesa's for GL, is clamped.
    let mut words = vec![0];
    words.extend(floats(&[0.0, 0.0, 8.0, 8.0, -1.0, 1.0]));
    let mut batch = command(1174, &words);
    batch.extend(DRAW);
    p.clear([1.0, 0.0, 0.0, 1.0]);
    e.execute(&batch);
    assert_eq!(p.read()[0], [0.5, 0.5, 0.5, 1.0]);
    p.send(1160, &[1]);
    p.send(1150, &[0, 1]);

    // A scan sent ahead prepares its marks from its own state commands; its
    // batch completes without waiting for the builds, which the driver waits
    // for on the CPU, and the work that follows draws with them.
    let mut scan = command(1150, &[7, 2]);
    scan.extend(command(98322, &[3, 1]));
    e.execute(&command(98323, &scan));
    wait(|| e.get(360) == 0);
    let mut batch = command(98322, &[3, 1]);
    batch.extend(command(98305, &[3]));
    batch.extend(DRAW);
    check_draw(p, e, &batch, [0.5, 0.5, 0.5, 1.0]);
}

/// Each draw of an indirect command runs once, though every vertex stride is
/// a pipeline of its own that the command may have to wait for.
fn indirect_draws(p: &Pipeline, e: &Extension) {
    use dx12::*;
    const STRIDES: [u32; 3] = [16, 20, 24];
    const ARGUMENTS: u64 = READBACK + 512;
    p.shader(35, 1, FETCHED, 4);
    p.shader(36, 2, PASSED, 5);
    p.send(1191, &[0, 0, 0, 122, 0, 0, 0]);
    p.send(1157, &[0]);
    // The target gains each draw's color.
    let mut blend = [0u8; 100];
    blend[4..12].copy_from_slice(&[1, 2, 2, 1, 2, 2, 1, 15]);
    let mut state = vec![7];
    state.extend(thufur_device_host::words(&blend));
    p.send(1193, &state);
    p.send(1162, &[7, 0, 0, 0, 0, u32::MAX]);

    let [low, high] = va(READBACK);
    let vertices = bytes(&floats(&[0.25; 64]));
    let arguments = STRIDES.map(|stride| [low, high, 256, stride, 3, 1, 0, 0]);
    p.guest.write(SEGMENT + READBACK - VA, &vertices);
    p.guest
        .write(SEGMENT + ARGUMENTS - VA, &bytes(arguments.as_flattened()));
    let mut words = vec![32, STRIDES.len() as u32];
    words.extend(va(ARGUMENTS));
    words.extend([0, 0]);
    words.extend([indirect::VERTEX_BUFFER, 0, 0, 0, indirect::DRAW, 0, 0, 0]);
    p.clear([0.0; 4]);
    e.execute(&command(98318, &words));
    p.filled([0.75; 4]);
}

fn paging_views(p: &Pipeline, e: &Extension) {
    use dx12::*;
    // Paging moves the texture; the view follows without the guest asking.
    e.page(&paging(7, 0, 0, 8 * PAGE, 2 * PAGE, &[4 * PAGE]));
    e.page(&paging(
        4,
        SPACE,
        3,
        TEXTURE,
        2 * PAGE,
        &[8 * PAGE, 9 * PAGE],
    ));
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);

    // An unmapped page reads zero and drops writes, though the GPU has read it.
    e.page(&paging(4, SPACE, 0, CONSTANTS, PAGE, &[]));
    let mut copy = va(CONSTANTS).to_vec();
    copy.extend(va(STAGING + (2 * 8 + 1) * 16));
    copy.extend(va(16));
    e.execute(&command(98314, &copy));
    check_draw(p, e, &DRAW, [0.25, 0.5, 0.0, 1.0]);
    e.page(&paging(4, SPACE, 3, CONSTANTS, PAGE, &[PAGE]));
    check_draw(p, e, &DRAW, [0.5, 0.5, 0.5, 1.0]);
}

fn sample_counts(p: &Pipeline, e: &Extension) {
    use dx12::*;
    let guest = p.guest;
    p.send(1161, &[u32::MAX; 9]);
    // Forced-sample passes without targets at pixel frequency, as Godot's
    // Forward+ draws through Dozen: 4 and 16 forced samples over the upper-left
    // half of a 30x17 viewport, and 4 over a 480x270 one, whose diagonal
    // leaves helper lanes, and a shader that takes a derivative, then, where
    // it covers samples, leaves a loop once the wave's first value is its own
    // with a ballot of only itself, before counting itself, the samples it
    // covers, a derivative other than 1 and a wrong ballot in its pixel's word.
    const HALF: &str = "
        vs_4_0
        dcl_input_sgv v0.x, vertex_id
        dcl_output_siv o0.xyzw, position
        dcl_temps 1
        ieq r0.xy, v0.xxxx, l(1, 2, 0, 0)
        movc r0.x, r0.x, l(1.0), l(-1.0)
        movc r0.y, r0.y, l(-1.0), l(1.0)
        mov o0.xy, r0.xyxx
        mov o0.zw, l(0, 0, 0.5, 1.0)
        ret
    ";
    const PER_PIXEL: &str = "
        ps_5_0
        dcl_uav_raw u1
        dcl_input_ps_siv linear noperspective v0.xy, position
        dcl_input vCoverage
        dcl_temps 3
        deriv_rtx r1.w, v0.x
        ftou r0.xy, v0.xyxx
        imad r0.x, r0.y, l(480), r0.x
        ishl r0.x, r0.x, l(2)
        iadd r1.x, r0.x, l(1)
        mov r0.z, l(0)
        if_nz vCoverage
          loop
            wave_read_first r1.y, r1.x
            ieq r1.z, r1.y, r1.x
            wave_ballot r2.x, r1.z
            breakc_nz r1.z
          endloop
          countbits r2.x, r2.x
          ine r2.x, r2.x, l(1)
          and r0.z, r2.x, l(0x40000000)
        endif
        atomic_iadd u1, r0.x, l(0x10000)
        ne r1.w, r1.w, l(1.0)
        and r1.w, r1.w, l(0x80000000)
        or r1.w, r1.w, vCoverage
        or r1.w, r1.w, r0.z
        atomic_or u1, r0.x, r1.w
        ret
    ";
    const COUNTS: u64 = VA + 16 * PAGE;
    const BYTES: usize = 480 * 270 * 4;
    let pages: Vec<u64> = (16..24).map(|n| n * PAGE).collect();
    e.page(&paging(4, SPACE, 3, COUNTS, 8 * PAGE, &pages));
    let mut record = vec![descriptor::UAV_RAW, 0, BYTES as u32, 0];
    record.extend(va(COUNTS));
    record.extend([0, 0]);
    guest.write(SEGMENT + 30 * 32, &bytes(&record));
    let mut tokens = sm4::assemble(PER_PIXEL);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 1, 1, 0, 0, 28]);
    bind_shader(p, 29, 2, &tokens);
    p.shader(30, 1, HALF, 2);
    for (width, height, samples) in [(30, 17, 4u32), (30, 17, 16), (480, 270, 4)] {
        p.viewport(0, 0, width, height);
        guest.write(SEGMENT + 16 * PAGE, &[0; BYTES]);
        p.send(
            1288,
            &[1, 3 | 1 << 8, 0, 0, 0, 1, 1f32.to_bits(), 0, samples],
        );
        p.send(1164, &[1]);
        let mut batch = command(98322, &[6, 1]);
        batch.extend(command(98305, &[6]));
        batch.extend(DRAW);
        e.execute(&batch);
        // Each covered pixel runs once and sees the forced samples it covers:
        // all inside, some on the diagonal. A pixel covering sample 0 shades
        // there beside neighbours that do too or are helpers, so its
        // derivative holds.
        let full = (1u32 << samples) - 1;
        let words: Vec<u32> = guest
            .read(SEGMENT + 16 * PAGE, BYTES)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect();
        let last = (height - 1) as usize * 480 + (width - 1) as usize;
        assert!(
            words[0] == 1 << 16 | full
                && words[last] == 0
                && words.iter().all(|&word| {
                    let covered = word & 0xffff;
                    word == 0
                        || word >> 16 & 0x7fff == 1
                            && (1..=full).contains(&covered)
                            && (covered & 1 == 0 || word >> 31 == 0)
                }),
            "{samples} samples over {width}x{height} without targets: {:x?}",
            words
                .iter()
                .enumerate()
                .filter(|(_, w)| **w != 0)
                .take(64)
                .collect::<Vec<_>>()
        );
        p.send(1164, &[0]);
        p.send(1198, &[1]);
    }
    p.viewport(0, 0, 8, 8);
    p.send(1150, &[0, 1]);

    // DDI 0102's sample counts without outputs: no target, 4 and then 16
    // samples forced, and a sample-frequency shader that sets its sample's
    // bit and counts itself in a raw UAV per pixel, under D3D12's dynamic
    // state. Every pixel is covered: each sample runs once.
    const PER_SAMPLE: &str = "
        ps_5_0
        dcl_uav_raw u1
        dcl_input_ps_siv linear noperspective v0.xy, position
        dcl_input_ps_sgv constant v1.x, sample_index
        dcl_temps 2
        ftou r0.xy, v0.xyxx
        imad r0.x, r0.y, l(8), r0.x
        ishl r0.x, r0.x, l(3)
        ishl r1.x, l(1), v1.x
        atomic_or u1, r0.x, r1.x
        iadd r0.x, r0.x, l(4)
        atomic_iadd u1, r0.x, l(1)
        ret
    ";
    let record = [descriptor::UAV_RAW, 0, 512, 0];
    let mut record = record.to_vec();
    record.extend(va(VA + 10 * PAGE + 1024));
    record.extend([0, 0]);
    guest.write(SEGMENT + 30 * 32, &bytes(&record));
    // u1 is table word 0 at offset 28: heap index 30.
    let mut tokens = sm4::assemble(PER_SAMPLE);
    tokens.extend([0x08a9_2d13, 1]);
    tokens.extend([2, 0, 1, 1, 0, 0, 28]);
    bind_shader(p, 25, 2, &tokens);
    p.send(1161, &[u32::MAX; 9]);
    e.execute(&command(98324, &[0, 0, 0, 0, 1]));
    for samples in [4u32, 16] {
        p.send(
            1288,
            &[1, 3 | 1 << 8, 0, 0, 0, 1, 1f32.to_bits(), 0, samples],
        );
        p.send(1164, &[1]);
        guest.write(SEGMENT + 10 * PAGE + 1024, &[0; 512]);
        let mut batch = command(98322, &[6, 1]);
        batch.extend(command(98305, &[6]));
        batch.extend(DRAW);
        e.execute(&batch);
        let stored = guest.read(SEGMENT + 10 * PAGE + 1024, 512);
        let words: Vec<u32> = stored
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_le_bytes(*w))
            .collect();
        let expected = [(1u32 << samples) - 1, samples];
        assert!(
            words
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pixel| *pixel == expected),
            "{samples} samples: {words:x?}"
        );
        p.send(1164, &[0]);
        p.send(1198, &[1]);
    }
}

fn stream_output(p: &Pipeline, e: &Extension) {
    use dx12::*;
    let guest = p.guest;
    // Stream output into the address space appends where the guest's
    // counter says and moves it: two draws of three points fill the target.
    const TARGET: u64 = VA + 11 * PAGE + 0x8000;
    const FILLED: u64 = VA + 11 * PAGE + 0xc000;
    guest.write(SEGMENT + 11 * PAGE + 0x8000, &[0xcc; 112]);
    guest.write(SEGMENT + 11 * PAGE + 0xc000, &bytes(&[0]));
    let table = p.mob + 13;
    guest.send(1093, &[table, 3, p.page as u32 + 16, 8192]);
    guest.send(1207, &[p.cid, table, 8, 0]);
    let mut declaration = vec![2, 1, 0, 1, 15, 0];
    declaration.resize(2 + 64 * 4, 0);
    declaration.extend([16, 0, 0, 0, u32::MAX]);
    p.send(1204, &declaration);
    p.send(1206, &[2]);
    let mut tokens = sm4::assemble(
        "
        vs_4_0
        dcl_input_sgv v0.x, vertex_id
        dcl_output o1.xyzw
        mov o1.xyzw, l(1.0, 2.0, 3.0, 4.0)
        ret
    ",
    );
    tokens.extend([0x08a9_2d13, 0]);
    bind_shader(p, 33, 1, &tokens);
    p.send(1150, &[u32::MAX, 2]);
    p.send(1160, &[2]);
    let mut runs = [0; 24];
    runs[..2].copy_from_slice(&va(TARGET));
    runs[2] = 96;
    runs[4..6].copy_from_slice(&va(FILLED));
    let mut batch = command(98322, &[6, 1]);
    batch.extend(command(98305, &[6]));
    batch.extend(command(98321, &runs));
    batch.extend(DRAW);
    batch.extend(DRAW);
    e.execute(&batch);
    let mut expected = bytes(&floats(&[1.0, 2.0, 3.0, 4.0])).repeat(6);
    expected.resize(112, 0xcc);
    assert_eq!(guest.read(SEGMENT + 11 * PAGE + 0x8000, 112), expected);
    assert_eq!(guest.read(SEGMENT + 11 * PAGE + 0xc000, 4), bytes(&[96]));
}

fn reserved_textures(p: &Pipeline, e: &Extension) {
    use dx12::*;
    let guest = p.guest;
    // A reserved texture of two tiles side by side with only the first
    // mapped: copies reach that tile alone, the other reads zero, and a
    // fetch says which it found; mapping the second shows what its page
    // holds, all 1.0 in any tile layout.
    const TILED: u32 = SURFACE + 13;
    const RESERVED: u64 = VA + 24 * PAGE;
    let shape = |width: u32, height: u32| Placement {
        format: FLOATS,
        width,
        height,
        depth: 1,
        kind: 2,
        mips: 1,
        samples: 0,
        tiling: true,
    };
    e.set(304, shape(256, 256).encode());
    let tiling = Tiling::decode(e.get(312), shape(256, 256));
    let (width, height) = (2 * tiling.tile_width, tiling.tile_height);
    e.set(304, shape(width, height).encode());
    let tiling = Tiling::decode(e.get(312), shape(width, height));
    assert_eq!((tiling.first_packed, tiling.pages()), (1, 2));
    guest.write(SEGMENT + 25 * PAGE, &bytes(&floats(&[1.0])).repeat(0x4000));
    e.execute(&surface(
        TILED,
        RESERVED,
        FLOATS,
        64 | 1 << 31,
        [width, height],
        1,
    ));
    e.page(&paging(4, SPACE, 3, RESERVED, PAGE, &[24 * PAGE]));
    let pitch = width * 16;
    guest.write(
        SEGMENT + 2 * PAGE,
        &bytes(&floats(&[0.5])).repeat(width as usize * 4),
    );
    e.execute(&copy_and_barrier(TILED, [width, 1], STAGING, pitch, true));
    let row = || {
        e.execute(&copy_and_barrier(
            TILED,
            [width, 1],
            STAGING + 0x8000,
            pitch,
            false,
        ));
        guest.read(SEGMENT + 2 * PAGE + 0x8000, pitch as usize)
    };
    let half = pitch as usize / 2;
    let mut expected = bytes(&floats(&[0.5])).repeat(half / 4);
    expected.resize(pitch as usize, 0);
    assert!(row() == expected, "the unmapped tile took the copy");
    // u0 is a root UAV at word 4, t3 table word 0's offset 5: heap index 7.
    let feedback = format!(
        "
        cs_5_0
        dcl_resource_texture2d (float,float,float,float) t3
        dcl_uav_raw u0
        dcl_temps 3
        dcl_thread_group 1, 1, 1
        ld_s r0.xyzw, r2.x, l(0, 0, 0, 0), t3.xyzw
        check_access_fully_mapped r1.x, r2.x
        ld_s r0.xyzw, r2.x, l({}, 0, 0, 0), t3.xyzw
        check_access_fully_mapped r1.y, r2.x
        store_raw u0.xy, l(0), r1.xyxx
        ret
    ",
        tiling.tile_width
    );
    let view = [62, TILED, FLOATS, PLANE, 0, 1, 0, 1, 0, 0, 0x1688];
    e.execute(&command(98306, &view));
    guest.write(SEGMENT + 7 * 32, &bytes(&[4, 62, 0, 0, 0, 0, 0, 0]));
    let mut tokens = sm4::assemble(&feedback);
    tokens.extend([0x08a9_2d13, 2]);
    tokens.extend([1, 0, 3, 3, 0, 0, 5]);
    tokens.extend([2, 0, 0, 0, 1, 4, 0]);
    bind_shader(p, 34, 6, &tokens);
    let found = || {
        let mut root = vec![1, 0, 2, 0, 0, 0];
        root.extend(va(WIDE));
        let mut batch = command(98310, &root);
        batch.extend(command(98322, &[7, 4]));
        batch.extend(command(98305, &[7]));
        batch.extend(command(1253, &[1, 1, 1]));
        e.execute(&batch);
        thufur_device_host::words(&guest.read(SEGMENT + 11 * PAGE, 8))
    };
    assert_eq!(found(), [u32::MAX, 0]);
    e.page(&paging(4, SPACE, 3, RESERVED + PAGE, PAGE, &[25 * PAGE]));
    expected.truncate(half);
    expected.extend(bytes(&floats(&[1.0])).repeat(half / 4));
    assert!(row() == expected, "the mapped tile shows another page");
    assert_eq!(found(), [u32::MAX; 2]);

    // A reserved D32_FLOAT texture of one tile, where the backend tiles
    // depth, takes a row and gives it back.
    const DEPTH_TILED: u32 = SURFACE + 14;
    const DEPTH_RESERVED: u64 = VA + 26 * PAGE;
    let depth_shape = |width: u32, height: u32| Placement {
        format: 76,
        ..shape(width, height)
    };
    e.set(304, depth_shape(256, 256).encode());
    let tiling = Tiling::decode(e.get(312), depth_shape(256, 256));
    if tiling.tile_width != 0 {
        let (width, height) = (tiling.tile_width, tiling.tile_height);
        e.execute(&surface(
            DEPTH_TILED,
            DEPTH_RESERVED,
            76,
            0x80 | 1 << 31,
            [width, height],
            1,
        ));
        e.page(&paging(4, SPACE, 3, DEPTH_RESERVED, PAGE, &[26 * PAGE]));
        let pitch = width * 4;
        let row = bytes(&floats(&[0.5])).repeat(width as usize);
        guest.write(SEGMENT + 2 * PAGE, &row);
        e.execute(&copy_and_barrier(
            DEPTH_TILED,
            [width, 1],
            STAGING,
            pitch,
            true,
        ));
        e.execute(&copy_and_barrier(
            DEPTH_TILED,
            [width, 1],
            STAGING + 0x8000,
            pitch,
            false,
        ));
        assert!(
            guest.read(SEGMENT + 2 * PAGE + 0x8000, pitch as usize) == row,
            "the depth tile lost its row"
        );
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

/// Compute reading images through root tables: an integer image gathered
/// with an integer border, a B4G4R4A4 image, which the backend holds turned to its
/// ABGR4 and copies turn back, the same bits as A4B4G4R4 through the swizzle
/// the driver gives that view, and DDI 0102's anisotropic filter with a point
/// mip; s1 and s2 each find their own descriptor.
#[test]
#[ignore = "needs a backend: make check"]
fn d3d12_sampling() {
    use dx12::*;
    const OUT: u64 = 8 * PAGE;
    let guest = Guest::new(options());
    let (p, e) = setup(&guest);

    // R32_UINT 2x2, B4G4R4A4 2x1, A4B4G4R4 2x1 and R8 2x2 whose second
    // level is 255; the integer view's class names its uint returns.
    /// Format, width, height, levels, returns, mapping and texels.
    type Image<'a> = (u32, u32, u32, u32, u32, u32, &'a [u8]);
    let images: [Image; 4] = [
        (77, 2, 2, 1, 1, 0x1688, &bytes(&[1, 2, 3, 4])),
        (6, 2, 1, 1, 0, 0x1688, &[0x34, 0x12, 0xcd, 0xab]),
        (6, 2, 1, 1, 0, 0x1443, &[0x34, 0x12, 0xcd, 0xab]),
        (93, 2, 2, 2, 0, 0x1688, &[0, 0, 0, 0, 255]),
    ];
    let mut commands = Vec::new();
    for (n, &(format, width, height, mips, returns, mapping, data)) in (0u32..).zip(&images) {
        let sid = SURFACE + n;
        commands.extend(surface(
            sid,
            VA + u64::from(4 + n) * PAGE,
            format,
            64,
            [width, height],
            mips,
        ));
        let texel = data.len() / (width * height + mips - 1) as usize;
        let mut at = 0;
        for mip in 0..mips {
            let (w, h) = ((width >> mip).max(1), (height >> mip).max(1));
            let staging = 12 * PAGE + u64::from(n * 4 + mip) * 4096;
            for y in 0..u64::from(h) {
                let row = &data[at..at + w as usize * texel];
                guest.write(SEGMENT + staging + y * 256, row);
                at += row.len();
            }
            let mut copy = vec![sid, 0, 0, mip, 0, 0, 0, w, h, 1];
            copy.extend(va(VA + staging));
            copy.extend([256, 256 * h, 1]);
            commands.extend(command(98315, &copy));
        }
        commands.extend(command(
            98306,
            &[n, sid, format, PLANE, 0, mips, 0, 1, 0, 0, mapping],
        ));
        let record = [descriptor::SRV_IMAGE | returns << 12, n, 0, 0, 0, 0, 0, 0];
        guest.write(SEGMENT + u64::from(n) * 32, &bytes(&record));
    }
    commands.extend(command(98316, &[]));
    // Gather the same border bits as uint and float. Use a normal float
    // so flushing denormals cannot change the comparison.
    let border = (1.0f32 / 32.0).to_bits();
    // Sampler 2 is anisotropic with a point mip; samplers 3 and 4 are
    // linear minimum and maximum. Heap descriptor n holds sampler n.
    let max = f32::MAX.to_bits();
    for sampler in [
        [1, 0, 0x0004_0404, 0, 0x101, border, 8, 9, 10, 0, max],
        [2, 0x54, 0x0003_0303, 0, 0x104, 0, 0, 0, 0, 0, max],
        [3, 0x115, 0x0003_0303, 0, 0x101, 0, 0, 0, 0, 0, max],
        [4, 0x195, 0x0003_0303, 0, 0x101, 0, 0, 0, 0, 0, max],
    ] {
        commands.extend(command(98307, &sampler));
        let record = [descriptor::SAMPLER, sampler[0], 0, 0, 0, 0, 0, 0];
        guest.write(SEGMENT + PAGE + u64::from(sampler[0]) * 32, &bytes(&record));
    }
    let mut heaps = va(VA).to_vec();
    heaps.extend(va(VA + PAGE));
    commands.extend(command(98311, &heaps));
    e.execute(&commands);

    let quarter = |n: u32| (n as f32 / 15.0).to_bits();
    let one = 1.0f32.to_bits();
    let cases: [(&str, [u32; 4]); 8] = [
        // All four taps past the edge take the border.
        (
            "gather4 r0.xyzw, l(-1.0, -1.0, 0, 0), t0.xyzw, s1.x",
            [border; 4],
        ),
        (
            "gather4 r0.xyzw, l(0.5, 0.5, 0, 0), t0.xyzw, s1.x",
            [3, 4, 2, 1],
        ),
        (
            "ld r0.xyzw, l(0, 0, 0, 0), t1.xyzw",
            [2, 3, 4, 1].map(quarter),
        ),
        // The bottom row is past the edge, whose border keeps its bits;
        // red is bits 8 to 11.
        (
            "gather4 r0.xyzw, l(0.5, 0.5, 0, 0), t1.xyzw, s1.x",
            [border, border, quarter(11), quarter(2)],
        ),
        (
            "ld r0.xyzw, l(0, 0, 0, 0), t2.xyzw",
            [1, 2, 3, 4].map(quarter),
        ),
        // A footprint of 1.5 texels rounds to the second level.
        (
            "sample_d r0.xyzw, l(0.5, 0.5, 0, 0), t3.xyzw, s2, l(0.75, 0, 0, 0), l(0, 0.75, 0, 0)",
            [one, 0, 0, one],
        ),
        // Between levels of 0 and 255, which a weighted average would mix.
        (
            "sample_l r0.xyzw, l(0.5, 0.5, 0, 0), t3.xyzw, s3, l(0.5)",
            [0, 0, 0, one],
        ),
        (
            "sample_l r0.xyzw, l(0.5, 0.5, 0, 0), t3.xyzw, s4, l(0.5)",
            [one, 0, 0, one],
        ),
    ];
    for (n, (op, expected)) in (0u32..).zip(cases) {
        let mut tokens = sm4::assemble(&format!(
            "
            cs_5_0
            dcl_sampler s1, mode_default
            dcl_sampler s2, mode_default
            dcl_sampler s3, mode_default
            dcl_sampler s4, mode_default
            dcl_resource_texture2d (uint,uint,uint,uint) t0
            dcl_resource_texture2d (float,float,float,float) t1
            dcl_resource_texture2d (float,float,float,float) t2
            dcl_resource_texture2d (float,float,float,float) t3
            dcl_uav_raw u0
            dcl_temps 1
            dcl_thread_group 1, 1, 1
            {op}
            store_raw u0.xyzw, l(0), r0.xyzw
            ret
        "
        ));
        tokens.extend([0x08a9_2d13, 5]);
        tokens.extend([1, 0, 0, 3, source::TABLE, 0, 0]);
        for s in 1..3 {
            tokens.extend([3, 0, s, s, source::TABLE, s, 0]);
        }
        tokens.extend([3, 0, 3, 4, source::TABLE, 0, 3]);
        tokens.extend([2, 0, 0, 0, source::DESCRIPTOR, 4, 0]);
        let sid = 30 + n;
        bind_shader(&p, sid, 6, &tokens);
        let at = OUT + u64::from(n) * 256;
        let mut root = vec![1, 0, 0, 1, 2, 0];
        root.extend(va(VA + at));
        let mut batch = command(98310, &root);
        batch.extend(command(1253, &[1, 1, 1]));
        e.execute(&batch);
        let result = guest.read(SEGMENT + at, 16);
        for (word, want) in result.as_chunks::<4>().0.iter().zip(expected) {
            // UNORM4 can multiply by a rounded reciprocal. Keep integers,
            // borders and the exact mip endpoints bit-for-bit.
            let ulps = u32::from((quarter(1)..one).contains(&want));
            let got = u32::from_le_bytes(*word);
            assert!(
                got.abs_diff(want) <= ulps,
                "{op}: {got:#x}, expected {want:#x}"
            );
        }
    }
    // Both 4-bit images copy out as they came in, and a B4G4R4A4 clear to
    // (2, 3, 4, 1) / 15 copies out as D3D packs it.
    let copy_out = |sid: u32| {
        e.execute(&copy_and_barrier(sid, [2, 1], VA + 9 * PAGE, 256, false));
        guest.read(SEGMENT + 9 * PAGE, 4)
    };
    for sid in [SURFACE + 1, SURFACE + 2] {
        assert_eq!(copy_out(sid), [0x34, 0x12, 0xcd, 0xab]);
    }
    p.send(1187, &[5, SURFACE + 1, 6, 3, 0, 0, 1]);
    let mut clear = vec![5];
    clear.extend(floats(&[2, 3, 4, 1].map(|n| n as f32 / 15.0)));
    p.send(1176, &clear);
    assert_eq!(copy_out(SURFACE + 1), [0x34, 0x12, 0x34, 0x12]);
}
