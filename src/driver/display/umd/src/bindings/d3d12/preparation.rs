//! A queue marks each pipeline its draws and dispatches need. The device
//! compiles a pipeline the first time a draw uses it, and a run of cold
//! compiles inside one submission outlasts Windows' two-second GPU timeout;
//! a marked pipeline is built before its submission starts, as D3D11's
//! prepared pipelines are, and the draw then finds it cached.
use crate::protocol::{
    dx12::indirect,
    pipeline::{Class, Kind, Needed, class},
    registers as ext,
};
use std::collections::{BTreeMap, HashSet};

/// Shaders by stage (vertex, pixel, geometry, hull, domain, compute), then
/// blend, sample mask, depth, raster, layout, stream output, the depth and
/// eight color targets, topology and the two viewport flags D3D11 keys on.
const WORDS: usize = 24;
const BLEND: usize = 6;
const DEPTH: usize = 8;
const RASTER: usize = 9;
const LAYOUT: usize = 10;
const STREAM: usize = 11;
const TARGETS: usize = 12;
const TOPOLOGY: usize = 21;
const VIEWPORT: usize = 22;
const KEPT: usize = 8192;

#[derive(Default)]
pub(super) struct Preparation {
    bound: [u32; WORDS],
    prepared: HashSet<[u32; WORDS]>,
    state: BTreeMap<(u32, u32), Vec<u32>>,
}

impl Preparation {
    pub fn observe(&mut self, opcode: u32, words: &[u32]) -> Option<Kind> {
        let (kind, key) = self.follow(opcode, words)?;
        if self.prepared.len() >= KEPT {
            self.prepared.clear();
        }
        self.prepared.insert(key).then_some(kind)
    }

    /// Leaves the tracked state unchanged so the commands can be observed
    /// again as they are appended.
    pub fn ahead<'a>(&mut self, commands: impl Iterator<Item = (u32, &'a [u32])>) -> Vec<u32> {
        let saved = (self.bound, self.state.clone());
        let mut seen = HashSet::new();
        let mut scan = Vec::new();
        for (opcode, words) in commands {
            let Some((kind, key)) = self.follow(opcode, words) else {
                continue;
            };
            if self.prepared.contains(&key) || !seen.insert(key) {
                continue;
            }
            for (&(opcode, _), words) in &self.state {
                scan.extend([opcode, words.len() as u32 * 4]);
                scan.extend_from_slice(words);
            }
            let mark = Needed { slot: 0, kind }.words();
            scan.extend([ext::PIPELINE_NEEDED, mark.len() as u32 * 4]);
            scan.extend(mark);
        }
        (self.bound, self.state) = saved;
        scan
    }

    fn follow(&mut self, opcode: u32, words: &[u32]) -> Option<(Kind, [u32; WORDS])> {
        // Pipelines pull their vertices, so a scan binds no buffers: an old
        // run's address may be gone by the time the scan replays it.
        let buffers = matches!(opcode, ext::D12_VERTEX_BUFFERS | ext::D12_INDEX_BUFFER);
        if class(opcode) == Class::State && !buffers {
            // A stage's shader sets one slot.
            let slot = if opcode == 1150 { words.get(1) } else { None };
            self.state
                .insert((opcode, slot.copied().unwrap_or(0)), words.to_vec());
        }
        let b = &mut self.bound;
        let kind = match (opcode, words) {
            (1150, &[id, stage, ..]) if (1..=6).contains(&stage) => {
                b[stage as usize - 1] = id;
                None
            }
            (1162, &[id, _, _, _, _, mask, ..]) => {
                (b[BLEND], b[BLEND + 1]) = (id, mask);
                None
            }
            (1163, &[id, ..]) => {
                b[DEPTH] = id;
                None
            }
            (1164, &[id, ..]) => {
                b[RASTER] = id;
                None
            }
            (1157, &[id, ..]) => {
                b[LAYOUT] = id;
                None
            }
            (1206, &[id, ..]) => {
                b[STREAM] = id;
                None
            }
            (1161, targets) if targets.len() == 9 => {
                b[TARGETS..TARGETS + 9].copy_from_slice(targets);
                None
            }
            (1160, &[topology]) => {
                b[TOPOLOGY] = topology;
                None
            }
            (1174, &[0, _, _, width, height, near, far, ..]) => {
                let zero = |v: u32| f32::from_bits(v) == 0.0;
                b[VIEWPORT] = u32::from(near != 0 || far != 1.0f32.to_bits());
                b[VIEWPORT + 1] = u32::from(zero(width) || zero(height));
                None
            }
            (1154 | 1155, _) => Some(Kind::Draw),
            (1253, _) => Some(Kind::Dispatch),
            (ext::D12_INDIRECT, words) => Some(
                if words
                    .get(6..)
                    .unwrap_or_default()
                    .chunks(4)
                    .any(|a| a[0] == indirect::DISPATCH)
                {
                    Kind::Dispatch
                } else {
                    Kind::Draw
                },
            ),
            _ => None,
        }?;
        // A dispatch depends on its shader alone, a draw on all but that.
        let mut key = [0; WORDS];
        if kind == Kind::Dispatch {
            key[5] = self.bound[5];
        } else {
            key = self.bound;
            key[5] = 0;
        }
        Some((kind, key))
    }
}
