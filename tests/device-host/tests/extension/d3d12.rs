//! D3D12 on the native extension, as the Windows driver binds it.
use super::*;
use thufur_driver_protocol::registers::{
    D3D12_MIN_MAX_FILTERING, D12_BARRIER, D12_COPY_IMAGE, D12_SURFACE, FORMAT_SPARSE,
    REG_D3D12_FEATURES, REG_FORMAT_FEATURES, REG_FORMAT_QUERY,
};

const SPACE: u32 = 3;
/// In the second window of 2 GiB, so the window table is in use.
const VA: u64 = 1 << 31;
const PAGE: u64 = thufur_driver_protocol::registers::PAGE_BYTES;

const SURFACE: u32 = 0x4000_0001;

use thufur_device_host::command3d as command;

const HEAP: u64 = VA;
const CONSTANTS: u64 = VA + PAGE;
const STAGING: u64 = VA + 2 * PAGE;
const TEXTURE: u64 = VA + 4 * PAGE;
const UAVS: u64 = VA + 10 * PAGE;
const WIDE: u64 = VA + 11 * PAGE;
const READBACK: u64 = VA + 15 * PAGE;
const FLOATS: u32 = 25;
const TEXTURE_RECORD: [u32; 8] = [descriptor::SRV_IMAGE, 11, 0, 0, 0, 0, 0, 0];

fn surface(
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

fn copy_and_barrier(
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

fn bind_shader(p: &Pipeline, sid: u32, stage: u32, tokens: &[u32]) {
    let offset = p.define_shader(sid, stage, tokens, 6);
    p.send(1203, &[p.cid, sid, p.shaders(), offset]);
    p.send(1150, &[sid, stage]);
}

fn check_draw(p: &Pipeline, e: &Extension, commands: &[u32], expected: [f32; 4]) {
    p.clear([1.0, 0.0, 0.0, 1.0]);
    e.execute(commands);
    p.filled(expected);
}

fn va(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

fn setup(guest: &Guest) -> (Pipeline<'_>, Extension<'_>) {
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

/// D3D12's binding: a descriptor the guest writes in its heap reaches a view
/// and a constant buffer through VA windows, and a surface placed by VA keeps
/// its pixels when paging moves it.
#[test]
#[ignore = "needs a backend: make check"]
fn d3d12() {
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
    let (p, e) = setup(&guest);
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
    let guest = p.guest;
    p.send(1161, &[u32::MAX; 9]);
    // Forced-sample passes without targets at pixel frequency, as Godot's
    // Forward+ draws through Dozen: 4 to 16 forced samples over the upper-left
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
    for (width, height, samples) in [(30, 17, 4u32), (30, 17, 8), (30, 17, 16), (480, 270, 4)] {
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

/// Compute reading images through root tables: an integer image gathered
/// with an integer border, a B4G4R4A4 image, which the backend holds turned to its
/// ABGR4 and copies turn back, the same bits as A4B4G4R4 through the swizzle
/// the driver gives that view, and DDI 0102's anisotropic filter with a point
/// mip; s1 and s2 each find their own descriptor.
#[test]
#[ignore = "needs a backend: make check"]
fn d3d12_sampling() {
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
    let reduction = e.get(REG_D3D12_FEATURES) & D3D12_MIN_MAX_FILTERING != 0;
    e.set(REG_FORMAT_QUERY, images[0].0.into());
    assert!(reduction || e.get(REG_FORMAT_FEATURES) & FORMAT_SPARSE == 0);
    let samplers = [
        [1, 0, 0x0004_0404, 0, 0x101, border, 8, 9, 10, 0, max],
        [2, 0x54, 0x0003_0303, 0, 0x104, 0, 0, 0, 0, 0, max],
        [3, 0x115, 0x0003_0303, 0, 0x101, 0, 0, 0, 0, 0, max],
        [4, 0x195, 0x0003_0303, 0, 0x101, 0, 0, 0, 0, 0, max],
    ];
    for sampler in &samplers[..if reduction { 4 } else { 2 }] {
        commands.extend(command(98307, sampler));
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
    let count = if reduction { 8 } else { 6 };
    for (n, (op, expected)) in (0u32..count).zip(cases) {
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
