//! `dx.op` calls that compute, or that read and write a stage's interface.
use crate::entry::{Class, Element};
use crate::lower::{Location, Lower, temp_read, temp_write};
use crate::module::{Constant, Definition, Type, ValueId};
use crate::tokens::{Components, Index, Operand, kind, op};
use crate::{Error, Result};

/// The fewest operands, its number among them, of an operation that indexes
/// them unchecked.
fn operands(number: u32) -> usize {
    match number {
        71 | 76 => 2,
        59 | 70 | 72 | 75 => 3,
        68 | 89 | 139 => 4,
        54 | 88 => 5,
        87 => 6,
        55 | 78 | 79 | 81 => 7,
        56 | 66 | 67 | 69 | 140 => 9,
        60 | 73 => 10,
        61 | 62 | 64 | 65 | 74 => 11,
        63 => 16,
        _ => 0,
    }
}

impl Lower<'_> {
    /// A call: every one in DXIL is `dx.op`, with its number first.
    pub fn call(
        &mut self,
        result: Option<ValueId>,
        callee: ValueId,
        args: &[ValueId],
    ) -> Result<()> {
        let Definition::Function(function) = self.module.value(callee)?.definition else {
            return Err(Error::Malformed("call of no function"));
        };
        let name = &self.module.functions[function].name;
        // DXC marks where local arrays live from shader model 6.6 on; the
        // lanes they take stay theirs throughout.
        if name.starts_with("llvm.lifetime.") {
            return Ok(());
        }
        if !name.starts_with("dx.op.") {
            return Err(Error::Unsupported("call of a function outside dx.op"));
        }
        let number = args
            .first()
            .and_then(|&id| self.constant_int(id))
            .ok_or(Error::Malformed("dx.op without its number"))?;
        self.operation(number as u32, result, args)
    }

    fn operation(&mut self, number: u32, result: Option<ValueId>, args: &[ValueId]) -> Result<()> {
        let arg = |at: usize| {
            args.get(at)
                .copied()
                .ok_or(Error::Malformed("dx.op argument"))
        };
        let out = || result.ok_or(Error::Malformed("dx.op without a result"));
        if args.len() < operands(number) {
            return Err(Error::Malformed("dx.op argument"));
        }
        if matches!(number, 30..=34 | 37..=40 | 48 | 49) && self.is_wide(arg(1)?)? {
            return self.wide_operation(number, out()?, args);
        }
        // The ones that map to a single instruction, over scalars.
        let single = match number {
            21 => Some((op::EXP, 1)),
            22 => Some((op::FRC, 1)),
            23 => Some((op::LOG, 1)),
            24 => Some((op::SQRT, 1)),
            25 => Some((op::RSQ, 1)),
            26 => Some((op::ROUND_NE, 1)),
            27 => Some((op::ROUND_NI, 1)),
            28 => Some((op::ROUND_PI, 1)),
            29 => Some((op::ROUND_Z, 1)),
            30 => Some((op::BFREV, 1)),
            31 => Some((op::COUNTBITS, 1)),
            32 => Some((op::FIRSTBIT_LO, 1)),
            33 => Some((op::FIRSTBIT_HI, 1)),
            34 => Some((op::FIRSTBIT_SHI, 1)),
            35 => Some((op::MAX, 2)),
            36 => Some((op::MIN, 2)),
            37 => Some((op::IMAX, 2)),
            38 => Some((op::IMIN, 2)),
            39 => Some((op::UMAX, 2)),
            40 => Some((op::UMIN, 2)),
            46 => Some((op::MAD, 3)),
            48 => Some((op::IMAD, 3)),
            49 => Some((op::UMAD, 3)),
            51 => Some((op::IBFE, 3)),
            52 => Some((op::UBFE, 3)),
            53 => Some((op::BFI, 4)),
            83 => Some((op::DERIV_RTX_COARSE, 1)),
            84 => Some((op::DERIV_RTY_COARSE, 1)),
            85 => Some((op::DERIV_RTX_FINE, 1)),
            86 => Some((op::DERIV_RTY_FINE, 1)),
            130 => Some((op::F32_TO_F16, 1)),
            131 => Some((op::F16_TO_F32, 1)),
            _ => None,
        };
        let short = self.native16
            && matches!(number, 30 | 33 | 34 | 37 | 38)
            && matches!(self.ty(arg(1)?)?, Type::Integer(16));
        if let Some((opcode, count)) = single {
            let mut sources = Vec::with_capacity(count);
            for at in 1..=count {
                // Signed minimum, maximum and first set bit read an i16 as
                // signed.
                sources.push(if short && matches!(number, 34 | 37 | 38) {
                    self.signed_source(arg(at)?)?
                } else {
                    self.source(arg(at)?)?
                });
            }
            let dest = self.define(out()?);
            let mut operands = vec![&dest];
            operands.extend(&sources);
            self.out.emit(opcode, &operands);
            if short && matches!(number, 30 | 33 | 34) {
                self.short_bits(number, out()?)?;
            }
            return Ok(());
        }
        match number {
            4 => self.load_input(out()?, args),
            5 | 106 => self.store_output(number == 106, args),
            6 => {
                let source = self.source(arg(1)?)?.with_modifier(2);
                let dest = self.define(out()?);
                self.out.emit(op::MOV, &[&dest, &source]);
                Ok(())
            }
            7 => {
                let source = self.source(arg(1)?)?;
                let dest = self.define(out()?);
                self.out.control(op::MOV, 1 << 2, &[&dest, &source]);
                Ok(())
            }
            8..=11 => self.classify(number, out()?, arg(1)?),
            12..=14 => self.trigonometry(number, out()?, arg(1)?),
            41..=45 => self.two_results(number, out()?, arg(1)?, arg(2)?),
            54..=56 => self.dot(number - 52, out()?, &args[1..]),
            57 => self.create_handle(out()?, args),
            82 => {
                let condition = self.source(arg(1)?)?;
                self.out.control(op::DISCARD, 1 << 7, &[&condition]);
                Ok(())
            }
            87..=89 => self.evaluate(number, out()?, args),
            80 => self.barrier(arg(1)?),
            110..=123 | 135 | 136 | 165..=167 | 221 => self.wave(number, result, args),
            // A handle's properties restate what the resource's metadata says.
            216 => self.annotate_handle(out()?, args),
            217 => self.handle_from_binding(out()?, args),
            218 => {
                let index = self.index(arg(1)?, 0)?;
                let sampler = self
                    .constant_int(arg(2)?)
                    .ok_or(Error::Malformed("heap handle"))?;
                let location = Location::HeapHandle {
                    index,
                    sampler: sampler & 1 != 0,
                };
                self.locations.insert(out()?, location);
                Ok(())
            }
            219 => self.unpack(out()?, args),
            220 => self.pack(out()?, args),
            // The view's index, the first of the view words a view-instanced
            // draw sets.
            138 => {
                self.shared.view = true;
                let words = Operand::new(
                    kind::CONSTANT_BUFFER,
                    Components::Select(0),
                    vec![
                        Index::Immediate(crate::declare::view_buffer(self.entry)),
                        Index::Immediate(0),
                        Index::Immediate(0),
                    ],
                );
                let dest = self.define(out()?);
                self.out.emit(op::MOV, &[&dest, &words]);
                Ok(())
            }
            163 | 164 => self.packed_dot(number == 163, out()?, arg(1)?, arg(2)?, arg(3)?),
            90 => self.alias(
                out()?,
                Operand::register(
                    kind::INPUT,
                    self.entry.sample_index_row(),
                    Components::Select(0),
                ),
            ),
            91 => self.alias(
                out()?,
                Operand::new(kind::COVERAGE, Components::One, Vec::new()),
            ),
            93..=95 => {
                let lane =
                    self.constant_int(arg(1)?)
                        .ok_or(Error::Malformed("thread ID component"))? as u32;
                let register = match number {
                    93 => kind::THREAD_ID,
                    94 => kind::GROUP_ID,
                    _ => kind::THREAD_ID_IN_GROUP,
                };
                self.alias(
                    out()?,
                    Operand::new(register, Components::Select(lane), Vec::new()),
                )
            }
            96 => self.alias(
                out()?,
                Operand::new(kind::THREAD_INDEX_IN_GROUP, Components::One, Vec::new()),
            ),
            97..=99 => {
                let stream = self
                    .constant_int(arg(1)?)
                    .ok_or(Error::Malformed("stream"))? as u32;
                let opcode = match number {
                    97 => op::EMIT_STREAM,
                    98 => op::CUT_STREAM,
                    _ => op::EMIT_THEN_CUT_STREAM,
                };
                let stream = Operand::register(kind::STREAM, stream, Components::None);
                self.out.emit(opcode, &[&stream]);
                Ok(())
            }
            100 => self.alias(
                out()?,
                Operand::new(kind::GS_INSTANCE_ID, Components::One, Vec::new()),
            ),
            103 | 104 => self.load_patch(number == 103, out()?, args),
            105 => {
                let lane = self
                    .constant_int(arg(1)?)
                    .ok_or(Error::Malformed("domain component"))? as u32;
                self.alias(
                    out()?,
                    Operand::new(kind::DOMAIN_POINT, Components::Select(lane), Vec::new()),
                )
            }
            107 => self.alias(
                out()?,
                Operand::new(kind::OUTPUT_CONTROL_POINT_ID, Components::One, Vec::new()),
            ),
            108 => self.alias(
                out()?,
                Operand::new(kind::PRIMITIVE_ID, Components::One, Vec::new()),
            ),
            124..=129 => {
                let source = self.source(arg(1)?)?;
                let dest = self.define(out()?);
                self.out.emit(op::MOV, &[&dest, &source]);
                Ok(())
            }
            _ => self.resource_operation(number, result, args),
        }
    }

    /// A value that is another register, which nothing ever overwrites.
    fn alias(&mut self, result: ValueId, source: Operand) -> Result<()> {
        self.locations.insert(result, Location::Scalar(source));
        Ok(())
    }

    fn classify(&mut self, number: u32, result: ValueId, value: ValueId) -> Result<()> {
        const INFINITY: u32 = 0x7f80_0000;
        const SMALLEST: u32 = 0x0080_0000;
        let source = self.source(value)?;
        let absolute = source.clone().with_modifier(2);
        let dest = self.define(result);
        match number {
            8 => self.out.emit(op::NE, &[&dest, &source, &source]),
            9 => self
                .out
                .emit(op::EQ, &[&dest, &absolute, &Operand::literal(INFINITY)]),
            10 => self
                .out
                .emit(op::LT, &[&dest, &absolute, &Operand::literal(INFINITY)]),
            _ => {
                let (low, high) = (self.lane(), self.lane());
                self.out.emit(
                    op::GE,
                    &[&temp_write(low), &absolute, &Operand::literal(SMALLEST)],
                );
                self.out.emit(
                    op::LT,
                    &[&temp_write(high), &absolute, &Operand::literal(INFINITY)],
                );
                self.out
                    .emit(op::AND, &[&dest, &temp_read(low), &temp_read(high)]);
            }
        }
        Ok(())
    }

    fn trigonometry(&mut self, number: u32, result: ValueId, value: ValueId) -> Result<()> {
        let source = self.source(value)?;
        let dest = self.define(result);
        match number {
            12 => self
                .out
                .emit(op::SINCOS, &[&Operand::null(), &dest, &source]),
            13 => self
                .out
                .emit(op::SINCOS, &[&dest, &Operand::null(), &source]),
            _ => {
                let (sine, cosine) = (self.lane(), self.lane());
                self.out.emit(
                    op::SINCOS,
                    &[&temp_write(sine), &temp_write(cosine), &source],
                );
                self.out
                    .emit(op::DIV, &[&dest, &temp_read(sine), &temp_read(cosine)]);
            }
        }
        Ok(())
    }

    /// Operations that return a pair, as their first field and then their second.
    fn two_results(&mut self, number: u32, result: ValueId, a: ValueId, b: ValueId) -> Result<()> {
        let (a, b) = (self.source(a)?, self.source(b)?);
        let (first, second) = (self.lane(), self.lane());
        let (first_out, second_out) = (temp_write(first), temp_write(second));
        match number {
            // High, then low, as DXBC orders the destinations.
            41 => self.out.emit(op::IMUL, &[&first_out, &second_out, &a, &b]),
            42 => self.out.emit(op::UMUL, &[&first_out, &second_out, &a, &b]),
            // Quotient, then remainder.
            43 => self.out.emit(op::UDIV, &[&first_out, &second_out, &a, &b]),
            // Sum or difference, then carry or borrow.
            44 => self.out.emit(op::UADDC, &[&first_out, &second_out, &a, &b]),
            _ => self.out.emit(op::USUBB, &[&first_out, &second_out, &a, &b]),
        }
        self.locations.insert(
            result,
            Location::Fields(vec![temp_read(first), temp_read(second)]),
        );
        Ok(())
    }

    fn dot(&mut self, lanes: u32, result: ValueId, args: &[ValueId]) -> Result<()> {
        let lanes = lanes as usize;
        let a = self.vector_of(&args[..lanes])?;
        let b = self.vector_of(&args[lanes..lanes * 2])?;
        let opcode = match lanes {
            2 => op::DP2,
            3 => op::DP3,
            _ => op::DP4,
        };
        let dest = self.define(result);
        self.out.emit(
            opcode,
            &[&dest, &Operand::temp_vector(a), &Operand::temp_vector(b)],
        );
        Ok(())
    }

    /// `dot4add_i8packed` and `dot4add_u8packed`: the accumulator plus the
    /// products of the four bytes packed in each word, wrapping.
    fn packed_dot(
        &mut self,
        signed: bool,
        result: ValueId,
        accumulator: ValueId,
        a: ValueId,
        b: ValueId,
    ) -> Result<()> {
        let extract = if signed { op::IBFE } else { op::UBFE };
        let [a, b] = [self.source(a)?, self.source(b)?];
        let mut sum = self.source(accumulator)?;
        for byte in 0..4 {
            let [width, offset] = [8, 8 * byte].map(Operand::literal);
            let x = self.compute(extract, &[&width, &offset, &a]);
            let y = self.compute(extract, &[&width, &offset, &b]);
            sum = self.compute(op::IMAD, &[&x, &y, &sum]);
        }
        let dest = self.define(result);
        self.out.emit(op::MOV, &[&dest, &sum]);
        Ok(())
    }

    fn create_handle(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let word = |at: usize| {
            args.get(at)
                .and_then(|&id| self.constant_int(id))
                .ok_or(Error::Malformed("handle"))
        };
        let class = match word(1)? {
            0 => Class::ShaderResource,
            1 => Class::UnorderedAccess,
            2 => Class::ConstantBuffer,
            3 => Class::Sampler,
            _ => return Err(Error::Malformed("handle class")),
        };
        let id = word(2)? as u32;
        let register = *args.get(3).ok_or(Error::Malformed("handle"))?;
        let index = self.index(register, 0)?;
        self.locations.insert(
            result,
            Location::Handle(crate::lower::Handle { class, id, index }),
        );
        Ok(())
    }

    /// `createHandleFromBinding`: a resource named by its class, space and
    /// first register, as shader model 6.6 names every bound one.
    fn handle_from_binding(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let bind = *args.get(1).ok_or(Error::Malformed("handle"))?;
        let [lower, _, space, class] = match self.constant(bind) {
            Some(Constant::Null) => [0; 4],
            Some(Constant::Aggregate(fields)) if fields.len() == 4 => {
                let mut words = [0; 4];
                for (word, &field) in words.iter_mut().zip(fields) {
                    *word = self
                        .constant_int(field)
                        .ok_or(Error::Malformed("resource binding"))?
                        as u32;
                }
                words
            }
            _ => return Err(Error::Malformed("resource binding")),
        };
        let class = match class {
            0 => Class::ShaderResource,
            1 => Class::UnorderedAccess,
            2 => Class::ConstantBuffer,
            3 => Class::Sampler,
            _ => return Err(Error::Malformed("handle class")),
        };
        let id = self
            .entry
            .resources
            .iter()
            .find(|r| r.class == class && r.space == space && r.lower == lower)
            .ok_or(Error::Malformed("binding of no resource"))?
            .id;
        let register = *args.get(2).ok_or(Error::Malformed("handle"))?;
        let index = self.index(register, 0)?;
        self.locations.insert(
            result,
            Location::Handle(crate::lower::Handle { class, id, index }),
        );
        Ok(())
    }

    /// `annotateHandle`: a bound resource's handle as it is, or a heap's
    /// descriptor typed by the properties, as a register of the heap range of
    /// that type. Kinds the device has no view for are refused.
    fn annotate_handle(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let handle = *args.get(1).ok_or(Error::Malformed("annotation"))?;
        let (index, sampler) = match self.locations.get(&handle) {
            Some(Location::HeapHandle { index, sampler }) => (index.clone(), *sampler),
            _ => {
                let handle = self.handle(handle)?;
                self.locations.insert(result, Location::Handle(handle));
                return Ok(());
            }
        };
        let properties = *args.get(2).ok_or(Error::Malformed("annotation"))?;
        let [basic, typed] = match self.constant(properties) {
            Some(Constant::Null) => [0; 2],
            Some(Constant::Aggregate(fields)) if fields.len() == 2 => {
                let word = |at: usize| {
                    self.constant_int(fields[at])
                        .ok_or(Error::Malformed("resource properties"))
                };
                [word(0)? as u32, word(1)? as u32]
            }
            _ => return Err(Error::Malformed("resource properties")),
        };
        let shape = basic & 255;
        let uav = basic & 1 << 12 != 0;
        let flag = basic & 1 << 15 != 0;
        let class = match shape {
            13 => Class::ConstantBuffer,
            14 => Class::Sampler,
            1..=12 if uav => Class::UnorderedAccess,
            1..=12 => Class::ShaderResource,
            _ => return Err(Error::Unsupported("a heap resource kind")),
        };
        if sampler != (class == Class::Sampler)
            || basic & 1 << 13 != 0
            || class == Class::UnorderedAccess && (flag || matches!(shape, 3 | 8))
        {
            return Err(Error::Unsupported("a heap resource's properties"));
        }
        let kind = crate::entry::Resource {
            class,
            id: 0,
            space: thufur_driver_protocol::dx12::HEAP_SPACE,
            lower: 0,
            upper: u32::MAX,
            shape: if class == Class::ShaderResource || class == Class::UnorderedAccess {
                shape
            } else {
                0
            },
            size: match shape {
                12 | 13 => typed,
                _ => 0,
            },
            returns: if matches!(shape, 1..=10) {
                crate::entry::returns(typed & 255)
            } else {
                5
            },
            coherent: basic & 1 << 14 != 0,
            counter: false,
            comparison: class == Class::Sampler && flag,
            samples: if matches!(shape, 3 | 8) {
                typed >> 16 & 255
            } else {
                0
            },
        };
        let id = self.shared.heap_range(self.entry, kind)?;
        let handle = crate::lower::Handle { class, id, index };
        self.locations.insert(result, Location::Handle(handle));
        Ok(())
    }

    /// A reversal or a highest set bit of an i16 counted within its 16 bits:
    /// the 32-bit result's reversal shifted down, or its index from the top
    /// less the 16 bits above, with none found staying all ones.
    fn short_bits(&mut self, number: u32, result: ValueId) -> Result<()> {
        let word = self.source(result)?;
        let narrowed = if number == 30 {
            self.compute(op::USHR, &[&word, &Operand::literal(16)])
        } else {
            let found = self.compute(op::INE, &[&word, &Operand::literal(u32::MAX)]);
            let less = self.compute(op::IADD, &[&word, &Operand::literal(-16i32 as u32)]);
            self.compute(op::MOVC, &[&found, &less, &word])
        };
        self.locations.insert(result, Location::Scalar(narrowed));
        Ok(())
    }

    /// `unpack_u8u32` and `unpack_s8s32`: a word's four bytes, extended.
    fn unpack(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let signed = self
            .constant_int(*args.get(1).ok_or(Error::Malformed("unpack"))?)
            .ok_or(Error::Malformed("unpack mode"))?
            == 1;
        if !matches!(self.ty(result)?, Type::Struct { elements, .. } if elements.len() == 4
            && matches!(self.module.ty(elements[0]), Ok(Type::Integer(32))))
        {
            return Err(Error::Unsupported("16-bit types"));
        }
        let packed = self.source(*args.get(2).ok_or(Error::Malformed("unpack"))?)?;
        let extract = if signed { op::IBFE } else { op::UBFE };
        let fields = (0..4)
            .map(|byte| {
                let [width, offset] = [8, 8 * byte].map(Operand::literal);
                self.compute(extract, &[&width, &offset, &packed])
            })
            .collect();
        self.locations.insert(result, Location::Fields(fields));
        Ok(())
    }

    /// `pack_u8`, `pack_clamp_u8` and `pack_clamp_s8`: four values' low
    /// bytes in one word, truncated or clamped first.
    fn pack(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let mode = self
            .constant_int(*args.get(1).ok_or(Error::Malformed("pack"))?)
            .ok_or(Error::Malformed("pack mode"))?;
        let range = match mode {
            0 => None,
            1 => Some((0, 255)),
            2 => Some((-128i32 as u32, 127)),
            _ => return Err(Error::Malformed("pack mode")),
        };
        let mut word = Operand::literal(0);
        for byte in 0..4 {
            let value = *args.get(2 + byte).ok_or(Error::Malformed("pack"))?;
            if !matches!(self.ty(value)?, Type::Integer(32)) {
                return Err(Error::Unsupported("16-bit types"));
            }
            let mut value = self.source(value)?;
            if let Some((low, high)) = range {
                value = self.compute(op::IMAX, &[&value, &Operand::literal(low)]);
                value = self.compute(op::IMIN, &[&value, &Operand::literal(high)]);
            }
            let [width, offset] = [8, 8 * byte as u32].map(Operand::literal);
            word = self.compute(op::BFI, &[&width, &offset, &value, &word]);
        }
        let dest = self.define(result);
        self.out.emit(op::MOV, &[&dest, &word]);
        Ok(())
    }

    fn barrier(&mut self, mode: ValueId) -> Result<()> {
        let mode = self
            .constant_int(mode)
            .ok_or(Error::Malformed("barrier mode"))? as u32;
        let mut control = 0;
        // Group sync, UAVs across all groups, UAVs in the group, group memory.
        for (bit, flag) in [(1, 1 << 0), (2, 1 << 3), (4, 1 << 2), (8, 1 << 1)] {
            if mode & bit != 0 {
                control |= flag;
            }
        }
        self.out.control(op::SYNC, control, &[]);
        Ok(())
    }

    fn element<'e>(elements: &'e [Element], id: ValueId, lower: &Lower<'_>) -> Result<&'e Element> {
        let id = lower
            .constant_int(id)
            .ok_or(Error::Malformed("signature element"))? as u32;
        elements
            .iter()
            .find(|element| element.id == id)
            .ok_or(Error::Malformed("signature element"))
    }

    /// Which register and lane of an element a call names; a row from a
    /// value indexes within the element's declared range.
    fn place(&mut self, element: &Element, row: ValueId, column: ValueId) -> Result<(Index, u32)> {
        let column = self
            .constant_int(column)
            .and_then(|column| u32::try_from(column).ok())
            .ok_or(Error::Malformed("signature column"))?;
        // Without a register there is no first column.
        let first = if element.start_row == u32::MAX {
            0
        } else {
            element.start_column
        };
        let lane = first.saturating_add(column);
        if lane > 3 {
            return Err(Error::Malformed("signature column"));
        }
        Ok((self.index(row, element.start_row)?, lane))
    }

    /// A value read from an interface register: one indexed by a value is
    /// copied, since the lane holding its index may change later.
    fn read_interface(&mut self, result: ValueId, source: Operand) -> Result<()> {
        if source
            .indices
            .iter()
            .any(|index| matches!(index, Index::Relative(..)))
        {
            let dest = self.define(result);
            self.out.emit(op::MOV, &[&dest, &source]);
            return Ok(());
        }
        self.alias(result, source)
    }

    fn load_input(&mut self, result: ValueId, args: &[ValueId]) -> Result<()> {
        let &[_, id, row, column, vertex] = args else {
            return Err(Error::Malformed("loadInput"));
        };
        let element = Self::element(&self.entry.inputs, id, self)?.clone();
        let (register, lane) = self.place(&element, row, column)?;
        let select = Components::Select(lane);
        let source = match self.kind {
            2..=4 => {
                let vertex = self.index(vertex, 0)?;
                let file = if self.kind == 2 || self.kind == 3 && !self.in_patch_function {
                    kind::INPUT
                } else {
                    kind::INPUT_CONTROL_POINT
                };
                Operand::new(file, select, vec![vertex, register])
            }
            _ => Operand::new(kind::INPUT, select, vec![register]),
        };
        self.read_interface(result, source)
    }

    fn load_patch(&mut self, control_point: bool, result: ValueId, args: &[ValueId]) -> Result<()> {
        let (id, row, column) = match args {
            &[_, id, row, column, ..] => (id, row, column),
            _ => return Err(Error::Malformed("patch load")),
        };
        let elements = if control_point {
            &self.entry.outputs
        } else {
            &self.entry.patch
        };
        let element = Self::element(elements, id, self)?.clone();
        let (register, lane) = self.place(&element, row, column)?;
        let select = Components::Select(lane);
        let source = if control_point {
            let vertex = *args.get(4).ok_or(Error::Malformed("patch load"))?;
            let vertex = self.index(vertex, 0)?;
            Operand::new(kind::OUTPUT_CONTROL_POINT, select, vec![vertex, register])
        } else {
            Operand::new(kind::PATCH_CONSTANT, select, vec![register])
        };
        self.read_interface(result, source)
    }

    fn store_output(&mut self, patch: bool, args: &[ValueId]) -> Result<()> {
        let &[_, id, row, column, value] = args else {
            return Err(Error::Malformed("storeOutput"));
        };
        // An undefined value leaves the register as it is.
        if self.is_undef(value) {
            return Ok(());
        }
        let elements = if patch {
            &self.entry.patch
        } else {
            &self.entry.outputs
        };
        let element = Self::element(elements, id, self)?.clone();
        let semantic = element.semantic;
        let (register, lane) = self.place(&element, row, column)?;
        let dest = match semantic {
            14 => Operand::new(kind::OUTPUT_COVERAGE, Components::One, Vec::new()),
            17 => Operand::new(kind::OUTPUT_DEPTH, Components::One, Vec::new()),
            18 => Operand::new(kind::OUTPUT_DEPTH_LE, Components::One, Vec::new()),
            19 => Operand::new(kind::OUTPUT_DEPTH_GE, Components::One, Vec::new()),
            20 => return Err(Error::Unsupported("a stencil reference output")),
            _ => Operand::new(kind::OUTPUT, Components::Mask(1 << lane), vec![register]),
        };
        let source = if element.short_signed {
            self.signed_source(value)?
        } else {
            self.source(value)?
        };
        self.out.emit(op::MOV, &[&dest, &source]);
        Ok(())
    }

    fn evaluate(&mut self, number: u32, result: ValueId, args: &[ValueId]) -> Result<()> {
        let element = Self::element(&self.entry.inputs, args[1], self)?.clone();
        let (register, lane) = self.place(&element, args[2], args[3])?;
        let input = Operand::new(kind::INPUT, Components::Select(lane), vec![register]);
        match number {
            87 => {
                let offset = self.vector_of(&args[4..6])?;
                let dest = self.define(result);
                self.out.emit(
                    op::EVAL_SNAPPED,
                    &[&dest, &input, &Operand::temp_vector(offset)],
                );
            }
            88 => {
                let sample = self.source(args[4])?;
                let dest = self.define(result);
                self.out
                    .emit(op::EVAL_SAMPLE_INDEX, &[&dest, &input, &sample]);
            }
            _ => {
                let dest = self.define(result);
                self.out.emit(op::EVAL_CENTROID, &[&dest, &input]);
            }
        }
        Ok(())
    }
}
