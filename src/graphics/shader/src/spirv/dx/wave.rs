//! Wave and quad operations over Vulkan subgroups, whose size the device
//! holds at the 32 lanes the guest driver reports. A pixel shader's helper
//! lanes take no part in a wave operation, as in D3D: each runs under a
//! branch the helpers skip, and a helper gets what the lane alone would.
use crate::bytecode::{Error, Instruction, Opcode, Stage};
use crate::spirv::{Emitter, failure};
use rspirv::dr::Builder;
use rspirv::spirv::{BuiltIn, Capability, Decoration, GroupOperation, Scope, StorageClass, Word};

#[derive(Default)]
pub(super) struct Lanes {
    index: Option<Word>,
    helper: Option<Word>,
}

impl Emitter<'_> {
    pub(in crate::spirv) fn wave(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        use Opcode::*;
        self.b.set_version(1, 3);
        self.b.capability(Capability::GroupNonUniform);
        if i.op == WaveIsHelper {
            let helper = self.helper()?;
            let helper = self.splat(self.t.bvec4, helper)?;
            return self.mask(helper);
        }
        let x = match sources[1] {
            Some(x) => x,
            None => self.vec4([0.0; 4]),
        };
        if crate::dx::wave::quad(i.op) {
            return self.quad(i.op, x, sources[2]);
        }
        if self.p.stage != Stage::Fragment {
            return self.over_lanes(i.op, x, sources[2]);
        }
        // A helper lane leaves the subgroup's active lanes for the operation.
        let helper = self.helper()?;
        let lane = (self.b)
            .logical_not(self.t.boolean, None, helper)
            .map_err(|_| failure())?;
        let alone = self.alone(i.op, x)?;
        let nothing = self.vec4([0.0; 4]);
        let result = self.private(self.t.vec4, nothing);
        self.store(result, alone)?;
        self.when(lane, |e| {
            let value = e.over_lanes(i.op, x, sources[2])?;
            e.store(result, value)
        })?;
        self.load(self.t.vec4, result)
    }

    fn over_lanes(&mut self, op: Opcode, x: Word, y: Option<Word>) -> Result<Word, Error> {
        use Opcode::*;
        let (vec4, uvec4, ivec4, boolean) =
            (self.t.vec4, self.t.uvec4, self.t.ivec4, self.t.boolean);
        let subgroup = self.uint(Scope::Subgroup as u32);
        let u = self.cast(uvec4, x)?;
        let zero = self.uvec(0);
        let reduce = |e: &mut Self, ty: Word, operation: GroupOperation, value: Word| {
            e.group_arithmetic(op, ty, operation, value)
        };
        Ok(match op {
            WaveIsFirst => {
                let first = (self.b)
                    .group_non_uniform_elect(boolean, None, subgroup)
                    .map_err(|_| failure())?;
                let first = self.splat(self.t.bvec4, first)?;
                self.mask(first)?
            }
            WaveLaneIndex => {
                let index = self.lane_index()?;
                let index = self.splat(uvec4, index)?;
                self.bits(index)?
            }
            WaveAnyTrue | WaveAllTrue | WaveAllEqual | WaveAllEqualFloat => {
                self.b.capability(Capability::GroupNonUniformVote);
                let set = (self.b)
                    .i_not_equal(self.t.bvec4, None, u, zero)
                    .map_err(|_| failure())?;
                let mut votes = [0; 4];
                for (lane, vote) in votes.iter_mut().enumerate() {
                    let lane = lane as u32;
                    *vote = match op {
                        WaveAnyTrue | WaveAllTrue => {
                            let value = self.lane(boolean, set, lane)?;
                            if op == WaveAnyTrue {
                                self.b.group_non_uniform_any(boolean, None, subgroup, value)
                            } else {
                                self.b.group_non_uniform_all(boolean, None, subgroup, value)
                            }
                        }
                        _ => {
                            let (ty, vector) = if op == WaveAllEqualFloat {
                                (self.t.float, x)
                            } else {
                                (self.t.uint, u)
                            };
                            let value = self.lane(ty, vector, lane)?;
                            (self.b).group_non_uniform_all_equal(boolean, None, subgroup, value)
                        }
                    }
                    .map_err(|_| failure())?;
                }
                let votes = (self.b)
                    .composite_construct(self.t.bvec4, None, votes)
                    .map_err(|_| failure())?;
                self.mask(votes)?
            }
            WaveBallot => {
                self.b.capability(Capability::GroupNonUniformBallot);
                let x = self.lane(self.t.uint, u, 0)?;
                let none = self.uint(0);
                let set = (self.b)
                    .i_not_equal(boolean, None, x, none)
                    .map_err(|_| failure())?;
                let ballot = (self.b)
                    .group_non_uniform_ballot(uvec4, None, subgroup, set)
                    .map_err(|_| failure())?;
                self.bits(ballot)?
            }
            WaveReadFirst => {
                self.b.capability(Capability::GroupNonUniformBallot);
                (self.b)
                    .group_non_uniform_broadcast_first(vec4, None, subgroup, x)
                    .map_err(|_| failure())?
            }
            WaveReadLane => {
                self.b.capability(Capability::GroupNonUniformShuffle);
                let lane = self.cast(uvec4, y.ok_or_else(failure)?)?;
                let lane = self.lane(self.t.uint, lane, 0)?;
                (self.b)
                    .group_non_uniform_shuffle(vec4, None, subgroup, x, lane)
                    .map_err(|_| failure())?
            }
            WaveSumFloat | WaveProductFloat | WaveMinFloat | WaveMaxFloat => {
                reduce(self, vec4, GroupOperation::Reduce, x)?
            }
            WavePrefixSumFloat | WavePrefixProductFloat => {
                reduce(self, vec4, GroupOperation::ExclusiveScan, x)?
            }
            WaveIMin | WaveIMax => {
                let i = self.cast(ivec4, x)?;
                let value = reduce(self, ivec4, GroupOperation::Reduce, i)?;
                self.bits(value)?
            }
            WaveSum | WaveProduct | WaveUMin | WaveUMax | WaveAnd | WaveOr | WaveXor => {
                let value = reduce(self, uvec4, GroupOperation::Reduce, u)?;
                self.bits(value)?
            }
            WavePrefixSum | WavePrefixProduct => {
                let value = reduce(self, uvec4, GroupOperation::ExclusiveScan, u)?;
                self.bits(value)?
            }
            WavePrefixCount => {
                let set = (self.b)
                    .i_not_equal(self.t.bvec4, None, u, zero)
                    .map_err(|_| failure())?;
                let one = self.uvec(1);
                let counted = self.select(uvec4, set, one, zero)?;
                let value = reduce(self, uvec4, GroupOperation::ExclusiveScan, counted)?;
                self.bits(value)?
            }
            _ => return Err(failure()),
        })
    }

    fn group_arithmetic(
        &mut self,
        op: Opcode,
        ty: Word,
        operation: GroupOperation,
        value: Word,
    ) -> Result<Word, Error> {
        use Opcode::*;
        type Op = fn(
            &mut Builder,
            Word,
            Option<Word>,
            Word,
            GroupOperation,
            Word,
            Option<Word>,
        ) -> Result<Word, rspirv::dr::Error>;
        self.b.capability(Capability::GroupNonUniformArithmetic);
        let subgroup = self.uint(Scope::Subgroup as u32);
        let group: Op = match op {
            WaveSumFloat | WavePrefixSumFloat => Builder::group_non_uniform_f_add,
            WaveProductFloat | WavePrefixProductFloat => Builder::group_non_uniform_f_mul,
            WaveMinFloat => Builder::group_non_uniform_f_min,
            WaveMaxFloat => Builder::group_non_uniform_f_max,
            WaveSum | WavePrefixSum | WavePrefixCount => Builder::group_non_uniform_i_add,
            WaveProduct | WavePrefixProduct => Builder::group_non_uniform_i_mul,
            WaveIMin => Builder::group_non_uniform_s_min,
            WaveIMax => Builder::group_non_uniform_s_max,
            WaveUMin => Builder::group_non_uniform_u_min,
            WaveUMax => Builder::group_non_uniform_u_max,
            WaveAnd => Builder::group_non_uniform_bitwise_and,
            WaveOr => Builder::group_non_uniform_bitwise_or,
            WaveXor => Builder::group_non_uniform_bitwise_xor,
            _ => return Err(failure()),
        };
        group(&mut self.b, ty, None, subgroup, operation, value, None).map_err(|_| failure())
    }

    /// A quad operation, in which a pixel shader's helpers take part as
    /// derivatives do.
    fn quad(&mut self, op: Opcode, x: Word, y: Option<Word>) -> Result<Word, Error> {
        use Opcode::*;
        self.b.capability(Capability::GroupNonUniformQuad);
        let (vec4, subgroup) = (self.t.vec4, self.uint(Scope::Subgroup as u32));
        let direction = match op {
            QuadSwapX => 0,
            QuadSwapY => 1,
            QuadSwapDiagonal => 2,
            QuadReadLane => {
                // The lane need not be a constant, which a broadcast's index
                // must be: read each and pick.
                let lane = self.cast(self.t.uvec4, y.ok_or_else(failure)?)?;
                let lane = self.lane(self.t.uint, lane, 0)?;
                let three = self.uint(3);
                let lane = (self.b)
                    .bitwise_and(self.t.uint, None, lane, three)
                    .map_err(|_| failure())?;
                let mut picked = x;
                for index in 0..4 {
                    let index = self.uint(index);
                    let read = (self.b)
                        .group_non_uniform_quad_broadcast(vec4, None, subgroup, x, index)
                        .map_err(|_| failure())?;
                    let this = (self.b)
                        .i_equal(self.t.boolean, None, lane, index)
                        .map_err(|_| failure())?;
                    picked = self.select(vec4, this, read, picked)?;
                }
                return Ok(picked);
            }
            _ => return Err(failure()),
        };
        let direction = self.uint(direction);
        (self.b)
            .group_non_uniform_quad_swap(vec4, None, subgroup, x, direction)
            .map_err(|_| failure())
    }

    /// What a lane that takes no part in its wave gets: the lane alone, at
    /// index 0. D3D leaves it undefined; alone, a loop that waits until the
    /// lane reads its own value first ends at once.
    fn alone(&mut self, op: Opcode, x: Word) -> Result<Word, Error> {
        use Opcode::*;
        let uvec4 = self.t.uvec4;
        let u = self.cast(uvec4, x)?;
        let zero = self.uvec(0);
        Ok(match op {
            WaveIsFirst | WaveAllEqual | WaveAllEqualFloat => {
                let ones = self.uvec(u32::MAX);
                self.bits(ones)?
            }
            WaveLaneIndex | WavePrefixSum | WavePrefixCount | WavePrefixSumFloat => {
                self.bits(zero)?
            }
            WaveAnyTrue | WaveAllTrue => {
                let set = (self.b)
                    .i_not_equal(self.t.bvec4, None, u, zero)
                    .map_err(|_| failure())?;
                self.mask(set)?
            }
            WaveBallot => {
                let x = self.lane(self.t.uint, u, 0)?;
                let none = self.uint(0);
                let set = (self.b)
                    .i_not_equal(self.t.boolean, None, x, none)
                    .map_err(|_| failure())?;
                let one = self.uint(1);
                let bit = self.select(self.t.uint, set, one, none)?;
                let ballot = (self.b)
                    .composite_construct(uvec4, None, [bit, none, none, none])
                    .map_err(|_| failure())?;
                self.bits(ballot)?
            }
            WavePrefixProduct => {
                let one = self.uvec(1);
                self.bits(one)?
            }
            WavePrefixProductFloat => self.vec4([1.0; 4]),
            _ => x,
        })
    }

    fn lane_index(&mut self) -> Result<Word, Error> {
        let variable = match self.dx.lanes.index {
            Some(variable) => variable,
            None => {
                let variable = self.builtin(
                    self.t.uint,
                    StorageClass::Input,
                    BuiltIn::SubgroupLocalInvocationId,
                );
                if self.p.stage == Stage::Fragment {
                    self.decorate(variable, Decoration::Flat, &[]);
                }
                self.dx.lanes.index = Some(variable);
                variable
            }
        };
        self.load(self.t.uint, variable)
    }

    fn helper(&mut self) -> Result<Word, Error> {
        if self.p.stage != Stage::Fragment {
            return Ok(self.boolean(false));
        }
        let variable = match self.dx.lanes.helper {
            Some(variable) => variable,
            None => {
                let variable = self.builtin(
                    self.t.boolean,
                    StorageClass::Input,
                    BuiltIn::HelperInvocation,
                );
                self.dx.lanes.helper = Some(variable);
                variable
            }
        };
        self.load(self.t.boolean, variable)
    }
}
