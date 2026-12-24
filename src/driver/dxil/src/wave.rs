//! Wave and quad operations, as the device's private wave instruction.
use crate::lower::{Arguments, Location, Lower, temp_read, temp_write};
use crate::module::ValueId;
use crate::tokens::{Operand, op};
use crate::wide::Pair;
use crate::{Error, Result};
use thufur_driver_protocol::dx12::wave::{OPCODE, Operation};

/// The lanes of a wave: Apple GPUs run 32-wide SIMD groups, and the driver
/// reports this count as the wave's.
const LANES: u32 = 32;

impl Lower<'_> {
    /// `dx.op` 110 to 123, 135, 136, 165 to 167 and 221.
    pub(crate) fn wave(
        &mut self,
        number: u32,
        result: Option<ValueId>,
        args: Arguments<'_>,
    ) -> Result<()> {
        let result = result.ok_or(Error::Malformed("wave operation without a result"))?;
        let kind = |at: usize| -> Result<u32> {
            self.constant_int(args.at(at)?)
                .map(|value| value as u32)
                .ok_or(Error::Malformed("wave operation kind"))
        };
        if matches!(number, 115 | 117..=123) && self.is_wide(args.at(1)?)? {
            return self.wide_wave(number, result, args);
        }
        let operation = match number {
            110 => Operation::IsFirst,
            111 => Operation::LaneIndex,
            112 => {
                let dest = self.define(result);
                self.out.emit(op::MOV, &[&dest, &Operand::literal(LANES)]);
                return Ok(());
            }
            113 => Operation::AnyTrue,
            114 => Operation::AllTrue,
            115 if self.is_float(args.at(1)?)? => Operation::AllEqualFloat,
            115 => Operation::AllEqual,
            116 => return self.ballot(result, args.at(1)?),
            117 => Operation::ReadLane,
            118 => Operation::ReadFirst,
            119 => {
                let float = self.is_float(args.at(1)?)?;
                let unsigned = kind(3)? == 1;
                match (kind(2)?, float, unsigned) {
                    (0, true, _) => Operation::SumFloat,
                    (0, false, _) => Operation::Sum,
                    (1, true, _) => Operation::ProductFloat,
                    (1, false, _) => Operation::Product,
                    (2, true, _) => Operation::MinFloat,
                    (2, false, false) => Operation::IMin,
                    (2, false, true) => Operation::UMin,
                    (3, true, _) => Operation::MaxFloat,
                    (3, false, false) => Operation::IMax,
                    (3, false, true) => Operation::UMax,
                    _ => return Err(Error::Malformed("wave reduction kind")),
                }
            }
            120 => match kind(2)? {
                0 => Operation::And,
                1 => Operation::Or,
                2 => Operation::Xor,
                _ => return Err(Error::Malformed("wave bit operation kind")),
            },
            121 => match (kind(2)?, self.is_float(args.at(1)?)?) {
                (0, true) => Operation::PrefixSumFloat,
                (0, false) => Operation::PrefixSum,
                (1, true) => Operation::PrefixProductFloat,
                (1, false) => Operation::PrefixProduct,
                _ => return Err(Error::Malformed("wave prefix kind")),
            },
            122 => Operation::QuadReadLane,
            123 => match kind(2)? {
                0 => Operation::QuadSwapX,
                1 => Operation::QuadSwapY,
                2 => Operation::QuadSwapDiagonal,
                _ => return Err(Error::Malformed("quad operation kind")),
            },
            135 => {
                // The ballot's set lanes.
                let ballot = self.ballot_register(args.at(1)?)?;
                let dest = self.define(result);
                self.out
                    .emit(op::COUNTBITS, &[&dest, &Operand::temp_lane(ballot, 0)]);
                return Ok(());
            }
            136 => Operation::PrefixCount,
            165 => return self.wave_match(result, args.at(1)?),
            166 => return self.multi_prefix(result, args),
            167 => return self.multi_prefix_count(result, args),
            221 => Operation::IsHelper,
            _ => return Err(Error::Malformed("not a wave operation")),
        };
        let mut sources = Vec::with_capacity(operation.sources());
        for at in 1..=operation.sources() {
            // A signed reduction reads an i16 as signed.
            sources.push(if matches!(operation, Operation::IMin | Operation::IMax) {
                self.signed_source(args.at(at)?)?
            } else {
                self.source(args.at(at)?)?
            });
        }
        let dest = self.define(result);
        let mut operands = vec![&dest];
        operands.extend(&sources);
        self.out.control(OPCODE, operation.control(), &operands);
        Ok(())
    }

    /// A register whose first lane holds the lanes where `condition` is
    /// true, a bit each, and whose others hold zero.
    fn ballot_register(&mut self, condition: ValueId) -> Result<u32> {
        let condition = self.source(condition)?;
        Ok(self.ballot_of(&condition))
    }

    /// The device writes a ballot's lanes to the first component alone, so
    /// it takes a register of its own.
    fn ballot_of(&mut self, condition: &Operand) -> u32 {
        let register = self.register();
        self.out.control(
            OPCODE,
            Operation::Ballot.control(),
            &[&Operand::temp_write(register, 0xf), condition],
        );
        register
    }

    /// `WaveActiveBallot`, four words of lanes.
    fn ballot(&mut self, result: ValueId, condition: ValueId) -> Result<()> {
        let register = self.ballot_register(condition)?;
        let fields = (0..4).map(|lane| temp_read((register, lane))).collect();
        self.locations.insert(result, Location::Fields(fields));
        Ok(())
    }

    fn wave_lane(&mut self, operation: Operation, sources: &[&Operand]) -> Operand {
        let lane = self.lane();
        let dest = temp_write(lane);
        let mut operands = vec![&dest];
        operands.extend_from_slice(sources);
        self.out.control(OPCODE, operation.control(), &operands);
        temp_read(lane)
    }

    /// A wave operation over 64-bit values: word by word where the words
    /// stay apart, otherwise a loop over the active lanes, lowest first,
    /// that folds each lane's value read from it.
    fn wide_wave(&mut self, number: u32, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let kinds: Vec<Option<u32>> = (0..4)
            .map(|at| {
                args.at(at)
                    .ok()
                    .and_then(|id| self.constant_int(id))
                    .map(|value| value as u32)
            })
            .collect();
        let kind = |at: usize| kinds[at].ok_or(Error::Malformed("wave operation kind"));
        let value = self.wide(args.at(1)?)?;
        let words = |this: &mut Self, operation: Operation, extra: &[&Operand]| -> Pair {
            value.clone().map(|word| {
                let mut sources = vec![&word];
                sources.extend_from_slice(extra);
                this.wave_lane(operation, &sources)
            })
        };
        let pair = match number {
            115 => {
                let [low, high] = words(self, Operation::AllEqual, &[]);
                let dest = self.define(result);
                self.out.emit(op::AND, &[&dest, &low, &high]);
                return Ok(());
            }
            117 => {
                let lane = self.source(args.at(2)?)?;
                words(self, Operation::ReadLane, &[&lane])
            }
            118 => words(self, Operation::ReadFirst, &[]),
            120 => {
                let operation = match kind(2)? {
                    0 => Operation::And,
                    1 => Operation::Or,
                    2 => Operation::Xor,
                    _ => return Err(Error::Malformed("wave bit operation kind")),
                };
                words(self, operation, &[])
            }
            122 => {
                let lane = self.source(args.at(2)?)?;
                words(self, Operation::QuadReadLane, &[&lane])
            }
            123 => {
                let operation = match kind(2)? {
                    0 => Operation::QuadSwapX,
                    1 => Operation::QuadSwapY,
                    2 => Operation::QuadSwapDiagonal,
                    _ => return Err(Error::Malformed("quad operation kind")),
                };
                words(self, operation, &[])
            }
            _ => {
                let fold = kind(2)?;
                let signed = kind(3)? == 0;
                if number == 121 && fold > 1 || fold > 3 {
                    return Err(Error::Malformed("wave reduction kind"));
                }
                self.fold_lanes(&value, fold, signed, number == 121)
            }
        };
        let dest = self.define_wide(result);
        self.store_pair(&dest, &pair);
        Ok(())
    }

    /// Sum, product, min or max (`fold` 0 to 3) of the active lanes' values,
    /// or of the lower lanes' alone for a prefix.
    fn fold_lanes(&mut self, value: &Pair, fold: u32, signed: bool, prefix: bool) -> Pair {
        let top = if signed { 0x8000_0000 } else { 0 };
        let identity = match fold {
            0 => [0, 0],
            1 => [1, 0],
            2 => [u32::MAX, u32::MAX ^ top],
            _ => [0, top],
        };
        let lanes = if prefix { Lanes::Below } else { Lanes::All };
        let folded = self.fold_active(&identity, value, lanes, |this, acc, other| {
            let acc = [acc[0].clone(), acc[1].clone()];
            let other = [other[0].clone(), other[1].clone()];
            let folded = match fold {
                0 => this.add_pairs(&acc, &other),
                1 => this.multiply_pairs(&acc, &other),
                _ => {
                    let take = if fold == 2 {
                        this.below(&other, &acc, signed)
                    } else {
                        this.below(&acc, &other, signed)
                    };
                    this.select_pair(&take, &other, &acc)
                }
            };
            folded.to_vec()
        });
        [folded[0].clone(), folded[1].clone()]
    }

    /// A loop over the active lanes, lowest first, that reads each lane's
    /// words of `value` and folds them into an accumulator that starts as
    /// `identity`, for the lanes `lanes` admits. The loop is uniform, so the
    /// lane reads inside it see every active lane.
    fn fold_active(
        &mut self,
        identity: &[u32],
        value: &[Operand],
        lanes: Lanes,
        step: impl FnOnce(&mut Self, &[Operand], &[Operand]) -> Vec<Operand>,
    ) -> Vec<Operand> {
        let state = self.register();
        let acc: Vec<Operand> = (0..identity.len() as u32)
            .map(|lane| temp_read((state, lane)))
            .collect();
        let [mask, own] = [2, 3].map(|lane| temp_read((state, lane)));
        let write = |lane: u32| temp_write((state, lane));
        for (lane, &word) in identity.iter().enumerate() {
            self.out
                .emit(op::MOV, &[&write(lane as u32), &Operand::literal(word)]);
        }
        let ballot = self.ballot_of(&Operand::literal(u32::MAX));
        self.out
            .emit(op::MOV, &[&write(2), &Operand::temp_lane(ballot, 0)]);
        if !matches!(lanes, Lanes::All) {
            let index = self.wave_lane(Operation::LaneIndex, &[]);
            self.out.emit(op::MOV, &[&write(3), &index]);
        }
        self.out.emit(op::LOOP, &[]);
        self.out.control(op::IF, 0, &[&mask]);
        self.out.emit(op::BREAK, &[]);
        self.out.emit(op::END_IF, &[]);
        let lane = self.compute(op::FIRSTBIT_LO, &[&mask]);
        let rest = self.compute(op::IADD, &[&mask, &Operand::literal(u32::MAX)]);
        self.out.emit(op::AND, &[&write(2), &mask, &rest]);
        let other: Vec<Operand> = value
            .iter()
            .map(|word| self.wave_lane(Operation::ReadLane, &[word, &lane]))
            .collect();
        let folded = step(self, &acc, &other);
        let admitted = match &lanes {
            Lanes::All => None,
            Lanes::Below => Some(self.compute(op::ULT, &[&lane, &own])),
            Lanes::BelowIn(partition) => {
                let below = self.compute(op::ULT, &[&lane, &own]);
                let member = self.compute(op::IBFE, &[&Operand::literal(1), &lane, partition]);
                Some(self.compute(op::AND, &[&below, &member]))
            }
        };
        for (at, word) in folded.iter().enumerate() {
            match &admitted {
                Some(admitted) => self
                    .out
                    .emit(op::MOVC, &[&write(at as u32), admitted, word, &acc[at]]),
                None => self.out.emit(op::MOV, &[&write(at as u32), word]),
            }
        }
        self.out.emit(op::END_LOOP, &[]);
        acc
    }

    /// `WaveMatch`: the lanes whose value has the same bits as this lane's,
    /// found one value at a time from the lowest lane not yet matched.
    fn wave_match(&mut self, result: ValueId, value: ValueId) -> Result<()> {
        let words = if self.is_wide(value)? {
            self.wide(value)?.to_vec()
        } else {
            vec![self.source(value)?]
        };
        let state = self.register();
        let [remaining, matched] = [0, 1].map(|lane| temp_read((state, lane)));
        let write = |lane: u32| temp_write((state, lane));
        let active = self.ballot_of(&Operand::literal(u32::MAX));
        self.out
            .emit(op::MOV, &[&write(0), &Operand::temp_lane(active, 0)]);
        self.out.emit(op::MOV, &[&write(1), &Operand::literal(0)]);
        self.out.emit(op::LOOP, &[]);
        self.out.control(op::IF, 0, &[&remaining]);
        self.out.emit(op::BREAK, &[]);
        self.out.emit(op::END_IF, &[]);
        let lane = self.compute(op::FIRSTBIT_LO, &[&remaining]);
        let mut equal: Option<Operand> = None;
        for word in &words {
            let theirs = self.wave_lane(Operation::ReadLane, &[word, &lane]);
            let same = self.compute(op::IEQ, &[word, &theirs]);
            equal = Some(match equal {
                Some(earlier) => self.compute(op::AND, &[&earlier, &same]),
                None => same,
            });
        }
        let equal = equal.ok_or(Error::Malformed("wave match value"))?;
        let group = Operand::temp_lane(self.ballot_of(&equal), 0);
        self.out
            .emit(op::MOVC, &[&write(1), &equal, &group, &matched]);
        let others = self.compute(op::NOT, &[&group]);
        self.out.emit(op::AND, &[&write(0), &remaining, &others]);
        self.out.emit(op::END_LOOP, &[]);
        let zero = Operand::literal(0);
        self.locations.insert(
            result,
            Location::Fields(vec![matched, zero.clone(), zero.clone(), zero]),
        );
        Ok(())
    }

    /// `WaveMultiPrefixOp`: a prefix over the lower lanes in this lane's
    /// partition, whose first word holds the 32 lanes a wave has.
    fn multi_prefix(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let kind = self
            .constant_int(args.at(6)?)
            .ok_or(Error::Malformed("wave operation kind"))?;
        let partition = self.source(args.at(2)?)?;
        let lanes = Lanes::BelowIn(partition);
        if self.is_wide(args.at(1)?)? {
            let value = self.wide(args.at(1)?)?;
            let identity = match kind {
                1 => [u32::MAX; 2],
                4 => [1, 0],
                0 | 2 | 3 => [0, 0],
                _ => return Err(Error::Malformed("wave prefix kind")),
            };
            let folded = self.fold_active(&identity, &value, lanes, |this, acc, other| {
                let acc = [acc[0].clone(), acc[1].clone()];
                let other = [other[0].clone(), other[1].clone()];
                let words = match kind {
                    0 => this.add_pairs(&acc, &other),
                    4 => this.multiply_pairs(&acc, &other),
                    _ => {
                        let bits = [op::AND, op::OR, op::XOR][kind as usize - 1];
                        [0, 1].map(|at| this.compute(bits, &[&acc[at], &other[at]]))
                    }
                };
                words.to_vec()
            });
            let dest = self.define_wide(result);
            self.store_pair(&dest, &[folded[0].clone(), folded[1].clone()]);
            return Ok(());
        }
        let float = self.is_float(args.at(1)?)?;
        let (opcode, identity) = match (kind, float) {
            (0, true) => (op::ADD, 0),
            (0, false) => (op::IADD, 0),
            (1, false) => (op::AND, u32::MAX),
            (2, false) => (op::OR, 0),
            (3, false) => (op::XOR, 0),
            (4, true) => (op::MUL, 1.0f32.to_bits()),
            (4, false) => (op::IMUL, 1),
            _ => return Err(Error::Malformed("wave prefix kind")),
        };
        let value = self.source(args.at(1)?)?;
        let folded = self.fold_active(&[identity], &[value], lanes, |this, acc, other| {
            vec![if opcode == op::IMUL {
                // `imul` writes the high word first.
                let lane = this.lane();
                this.out.emit(
                    op::IMUL,
                    &[&Operand::null(), &temp_write(lane), &acc[0], &other[0]],
                );
                temp_read(lane)
            } else {
                this.compute(opcode, &[&acc[0], &other[0]])
            }]
        });
        let dest = self.define(result);
        self.out.emit(op::MOV, &[&dest, &folded[0]]);
        Ok(())
    }

    /// `WaveMultiPrefixCountBits`: the lower lanes in this lane's partition
    /// where the condition holds.
    fn multi_prefix_count(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let condition = self.source(args.at(1)?)?;
        let partition = self.source(args.at(2)?)?;
        let ballot = Operand::temp_lane(self.ballot_of(&condition), 0);
        let own = self.wave_lane(Operation::LaneIndex, &[]);
        let bit = self.compute(op::ISHL, &[&Operand::literal(1), &own]);
        let lower = self.compute(op::IADD, &[&bit, &Operand::literal(u32::MAX)]);
        let set = self.compute(op::AND, &[&ballot, &partition]);
        let counted = self.compute(op::AND, &[&set, &lower]);
        let dest = self.define(result);
        self.out.emit(op::COUNTBITS, &[&dest, &counted]);
        Ok(())
    }
}

/// The lanes a fold over the active lanes takes in.
enum Lanes {
    All,
    /// Those below this lane.
    Below,
    /// Those below this lane whose bit is set in a mask of lanes.
    BelowIn(Operand),
}
