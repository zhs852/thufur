//! A minimal DX pipeline: a context with its tables, an 8x8 float render
//! target, a full-screen triangle and a solid-colour pixel shader.
use crate::{
    guest::{Guest, H, W, bytes},
    sm4,
};

pub const INVALID: u32 = u32::MAX;
/// The context's tables, by kind.
const TABLES: [u32; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 9, 10];
/// R32G32B32A32_FLOAT.
const TARGET_FORMAT: u32 = 25;
/// A vertex shader whose vertex IDs, in `$vertex`, make a triangle over the
/// whole target, with more declarations and instructions of its own.
#[macro_export]
macro_rules! fullscreen {
    ($vertex:literal, $declarations:literal, $instructions:literal) => {
        concat!(
            "vs_4_0\ndcl_input_sgv ",
            $vertex,
            ".x, vertex_id\ndcl_output_siv o0.xyzw, position\n",
            $declarations,
            "
            dcl_temps 1
            ishl r0.x, ",
            $vertex,
            ".x, l(1)
            and r0.x, r0.x, l(2)
            and r0.y, ",
            $vertex,
            ".x, l(2)
            utof r0.xy, r0.xyxx
            mad o0.xy, r0.xyxx, l(2.0, -2.0, 0, 0), l(-1.0, 1.0, 0, 0)
            mov o0.zw, l(0, 0, 0.5, 1.0)\n",
            $instructions,
            "\nret"
        )
    };
}
const FULLSCREEN: &str = fullscreen!("v0", "", "");
/// Passes the vertex buffer's element to the pixel stage.
pub const FETCHED: &str = fullscreen!(
    "v1",
    "dcl_input v0.xyzw
    dcl_output o1.xyzw",
    "mov o1.xyzw, v0.xyzw"
);
pub const PASSED: &str = "
    ps_4_0
    dcl_input_ps constant v1.xyzw
    dcl_output o0.xyzw
    mov o0.xyzw, v1.xyzw
    ret
";

pub fn floats(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

/// A pixel shader writing `rgba`.
pub fn solid(rgba: [f32; 4]) -> String {
    let [r, g, b, a] = rgba;
    format!("ps_4_0\ndcl_output o0.xyzw\nmov o0.xyzw, l({r:?}, {g:?}, {b:?}, {a:?})\nret")
}

/// Owns MOBs `mob..mob + 13` on pages `page..page + 15` and the target;
/// suites may add MOBs from `mob + 13` on pages from `page + 16`.
pub struct Pipeline<'a> {
    pub guest: &'a Guest,
    pub cid: u32,
    pub mob: u32,
    pub page: u64,
    pub target: u32,
}

impl<'a> Pipeline<'a> {
    pub fn new(guest: &'a Guest, cid: u32, mob: u32, page: u64, target: u32) -> Self {
        Self {
            guest,
            cid,
            mob,
            page,
            target,
        }
    }

    /// The MOB holding shader code.
    pub fn shaders(&self) -> u32 {
        self.mob + 11
    }

    /// The MOB holding query results.
    pub fn results(&self) -> u32 {
        self.mob + 12
    }

    pub fn send(&self, command: u32, words: &[u32]) {
        self.guest.send_dx(self.cid, command, words);
    }

    pub fn rejects(&self, command: u32, words: &[u32]) {
        self.guest.rejects(command, words, Some(self.cid));
    }

    /// Defines the context, its target and the full-screen draw writing
    /// `pixel`.
    pub fn setup(&self, pixel: [f32; 4]) {
        let (g, c, m, p) = (self.guest, self.cid, self.mob, self.page as u32);
        g.send(1093, &[m, 3, p, 8192]);
        for i in 0..TABLES.len() as u32 {
            g.send(1093, &[m + 1 + i, 3, p + 2 + i, 4096]);
        }
        g.send(1093, &[self.shaders(), 3, p + 12, 8192]);
        g.send(1093, &[self.results(), 3, p + 14, 4096]);
        g.send(1143, &[c]);
        g.send(1145, &[c, m, 0]);
        for (i, kind) in (0..).zip(TABLES) {
            g.send(1207, &[c, m + 1 + i, kind, 0]);
        }
        g.define(self.target, TARGET_FORMAT, W, H, 64);
        self.send(1187, &[0, self.target, TARGET_FORMAT, 3, 0, 0, 1]);
        self.send(1161, &[INVALID, 0]);
        self.send(1160, &[1]);
        // Solid fill and no culling; depth clipping and multisampling on, and
        // lines one pixel wide.
        let line = 1f32.to_bits();
        self.send(1197, &[0, 3 | 1 << 8, 0, 0, 0, 1 | 1 << 16, line, 0]);
        self.send(1164, &[0]);
        self.shader(0, 1, FULLSCREEN, 0);
        self.shader(1, 2, &solid(pixel), 1);
        self.viewport(0, 0, W, H);
    }

    /// Defines shader `sid` of `stage` from `source` in code slot `slot` and
    /// binds it.
    pub fn shader(&self, sid: u32, stage: u32, source: &str, slot: u32) {
        let offset = self.define_shader(sid, stage, &sm4::assemble(source), slot);
        self.guest
            .send(1203, &[self.cid, sid, self.shaders(), offset]);
        self.send(1150, &[sid, stage]);
    }

    /// Defines shader `sid` from `words` in code slot `slot`, unbound, and
    /// returns the code's offset.
    pub fn define_shader(&self, sid: u32, stage: u32, words: &[u32], slot: u32) -> u32 {
        let offset = slot * 1024;
        let code = bytes(words);
        self.guest
            .write((self.page + 12) * 4096 + u64::from(offset), &code);
        self.send(1201, &[sid, stage, code.len() as u32]);
        offset
    }

    pub fn viewport(&self, x: u32, y: u32, width: u32, height: u32) {
        let mut words = vec![0];
        words.extend(floats(&[
            x as f32,
            y as f32,
            width as f32,
            height as f32,
            0.0,
            1.0,
        ]));
        self.send(1174, &words);
    }

    pub fn draw(&self) {
        self.send(1152, &[3, 0]);
    }

    pub fn clear(&self, rgba: [f32; 4]) {
        let mut words = vec![0];
        words.extend(floats(&rgba));
        self.send(1176, &words);
    }

    /// The target's pixels.
    pub fn read(&self) -> Vec<[f32; 4]> {
        self.guest
            .dma(self.target, W, H, 16, None)
            .as_chunks::<16>()
            .0
            .iter()
            .map(|pixel| {
                let (channels, _) = pixel.as_chunks::<4>();
                std::array::from_fn(|i| f32::from_le_bytes(channels[i]))
            })
            .collect()
    }

    /// Asserts that every pixel is `rgba`.
    #[track_caller]
    pub fn filled(&self, rgba: [f32; 4]) {
        for (i, pixel) in self.read().into_iter().enumerate() {
            assert_eq!(pixel, rgba, "pixel {i}");
        }
    }

    /// Bytes of the results MOB.
    pub fn result(&self, offset: u64, size: usize) -> Vec<u8> {
        self.guest.read((self.page + 14) * 4096 + offset, size)
    }
}
