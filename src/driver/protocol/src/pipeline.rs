//! Pre-compiles pipelines ahead of execution via `PIPELINE_NEEDED` and `PIPELINE_SCAN`.
//!
//! Compilation can take seconds, which would trigger Windows' GPU timeout (TDR) if
//! a batch stalls at the head of the render node (Windows resubmits a preempted
//! batch first again, sees no progress, and resets the engine). Drivers therefore
//! send state and marks ahead in a `PIPELINE_SCAN` batch that completes immediately
//! while the device compiles in the background, then wait on `REG_PIPELINES_BUILDING`
//! before submitting work. Scanning stops at the first command that is neither
//! state nor work, since a definition may change what later bindings name.
use crate::{registers::*, word};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Draw = PIPELINE_DRAW,
    DrawIndirect = PIPELINE_DRAW_INDIRECT,
    DrawAuto = PIPELINE_DRAW_AUTO,
    Dispatch = PIPELINE_DISPATCH,
    DispatchIndirect = PIPELINE_DISPATCH_INDIRECT,
}

impl Kind {
    fn decode(value: u32) -> Option<Self> {
        Some(match value {
            PIPELINE_DRAW => Self::Draw,
            PIPELINE_DRAW_INDIRECT => Self::DrawIndirect,
            PIPELINE_DRAW_AUTO => Self::DrawAuto,
            PIPELINE_DISPATCH => Self::Dispatch,
            PIPELINE_DISPATCH_INDIRECT => Self::DispatchIndirect,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Needed {
    pub slot: u32,
    pub kind: Kind,
}

impl Needed {
    pub const BYTES: usize = 8;

    pub fn words(self) -> [u32; 2] {
        [self.slot, self.kind as u32]
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        (data.len() == Self::BYTES && word(data, 0) < PIPELINE_SLOTS).then_some(())?;
        Some(Self {
            slot: word(data, 0),
            kind: Kind::decode(word(data, 4))?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    State,
    Work,
    Stop,
}

pub fn class(opcode: u32) -> Class {
    match opcode {
        // Shader stages, constant buffers and their offsets, resources,
        // samplers, input layout, vertex and index buffers, topology,
        // targets, blend, depth, rasterizer, viewports, scissors, stream
        // output and UAVs.
        1148..=1151
        | 1157..=1164
        | 1174
        | 1175
        | 1206
        | 1220..=1225
        | 1250
        | 1268
        | 1284..=1287 => Class::State,
        // Draws, dispatches, clears, copies, transfers, updates, mipmap
        // generation, queries, predication, fences, structure counts, and
        // the pipeline commands themselves.
        1101
        | 1102
        | 1152..=1156
        | 1169..=1172
        | 1176..=1179
        | 1181
        | 1182
        | 1209
        | 1210
        | 1215
        | 1216
        | 1238
        | 1240..=1244
        | 1247..=1249
        | 1251..=1254
        | 1258 => Class::Work,
        CLEAR_VIEW | SET_PIPELINE | PIPELINE_NEEDED | PIPELINE_SCAN => Class::Work,
        D12_VERTEX_BUFFERS | D12_INDEX_BUFFER | D12_DYNAMIC => Class::State,
        // Runtime data and non-binding ops do not affect pipeline state; treating
        // D12_ROOT as Stop would serialize pipeline compilation to one per draw.
        D12_ROOT | D12_HEAPS | D12_COPY_BUFFER | D12_COPY_IMAGE | D12_BARRIER | D12_FILL
        | D12_INDIRECT | D12_RESOLVE | D12_PREDICATE => Class::Work,
        _ => Class::Stop,
    }
}
