//! Wave and quad operations, which the guest driver lowers into one private
//! opcode (`thufur_driver_protocol::dx12::wave`).
use crate::bytecode::{Opcode, Stage};
use thufur_driver_protocol::dx12::wave::Operation;

pub(crate) use thufur_driver_protocol::dx12::wave::{CONTROLS, OPCODE};

pub(crate) fn operation(token: u32, stage: Stage) -> Option<Opcode> {
    use Opcode::*;
    let operation = Operation::of(token)?;
    if operation.quad() && !matches!(stage, Stage::Fragment | Stage::Compute) {
        return None;
    }
    Some(match operation {
        Operation::IsFirst => WaveIsFirst,
        Operation::LaneIndex => WaveLaneIndex,
        Operation::AnyTrue => WaveAnyTrue,
        Operation::AllTrue => WaveAllTrue,
        Operation::AllEqual => WaveAllEqual,
        Operation::AllEqualFloat => WaveAllEqualFloat,
        Operation::Ballot => WaveBallot,
        Operation::ReadFirst => WaveReadFirst,
        Operation::ReadLane => WaveReadLane,
        Operation::SumFloat => WaveSumFloat,
        Operation::Sum => WaveSum,
        Operation::ProductFloat => WaveProductFloat,
        Operation::Product => WaveProduct,
        Operation::MinFloat => WaveMinFloat,
        Operation::IMin => WaveIMin,
        Operation::UMin => WaveUMin,
        Operation::MaxFloat => WaveMaxFloat,
        Operation::IMax => WaveIMax,
        Operation::UMax => WaveUMax,
        Operation::And => WaveAnd,
        Operation::Or => WaveOr,
        Operation::Xor => WaveXor,
        Operation::PrefixSumFloat => WavePrefixSumFloat,
        Operation::PrefixSum => WavePrefixSum,
        Operation::PrefixProductFloat => WavePrefixProductFloat,
        Operation::PrefixProduct => WavePrefixProduct,
        Operation::PrefixCount => WavePrefixCount,
        Operation::QuadReadLane => QuadReadLane,
        Operation::QuadSwapX => QuadSwapX,
        Operation::QuadSwapY => QuadSwapY,
        Operation::QuadSwapDiagonal => QuadSwapDiagonal,
        Operation::IsHelper => WaveIsHelper,
    })
}

/// An operation within a quad, which in a pixel shader reads its helper
/// lanes as derivatives do.
pub(crate) fn quad(op: Opcode) -> bool {
    use Opcode::*;
    matches!(op, QuadReadLane | QuadSwapX | QuadSwapY | QuadSwapDiagonal)
}
