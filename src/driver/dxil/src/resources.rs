use crate::entry::{Class, Resource};
use crate::lower::{Arguments, Handle, Location, Lower, temp_read};
use crate::module::{Type, ValueId};
use crate::tokens::{Components, Index, Operand, kind, op};
use crate::wide::Pair;
use crate::{Error, Result};
use thufur_driver_protocol::dx12::atomic::{OPCODE, Operation};

const XYZW: Components = Components::Swizzle(0xe4);
const TYPED_BUFFER: u32 = 10;
const RAW_BUFFER: u32 = 11;
const STRUCTURED_BUFFER: u32 = 12;

/// Extension words saying what a resource is, as FXC gives them, after any
/// words already there.
fn describe(resource: &Resource, mut words: Vec<u32>) -> Vec<u32> {
    let stride = if resource.shape == STRUCTURED_BUFFER {
        resource.size
    } else {
        0
    };
    let returns = if matches!(resource.shape, RAW_BUFFER | STRUCTURED_BUFFER) {
        6
    } else {
        resource.returns
    };
    words.push(2 | crate::declare::dimension(resource.shape) << 6 | stride << 11);
    words.push(3 | (returns * 0x1111) << 6);
    let last = words.len() - 1;
    for word in &mut words[..last] {
        *word |= 1 << 31;
    }
    words
}

/// The words two 64-bit fields take, from their mask.
fn words_of(fields: u32) -> u32 {
    ((fields & 1) * 3) | ((fields & 2) * 6)
}

fn is_multisampled(resource: &Resource) -> bool {
    matches!(resource.shape, 3 | 8)
}

/// What a sampling call adds to its coordinates and offsets.
enum Sampling {
    Plain,
    Bias(ValueId),
    Level(ValueId),
    Gradients(Vec<ValueId>),
    Compare(ValueId),
    CompareLevelZero(ValueId),
}

impl Lower<'_> {
    pub fn resource_operation(
        &mut self,
        number: u32,
        result: Option<ValueId>,
        args: Arguments<'_>,
    ) -> Result<()> {
        let out = || result.ok_or(Error::Malformed("dx.op without a result"));
        match number {
            59 => self.cbuffer_load(out()?, args),
            60 => self.sample(out()?, args, Sampling::Plain, args.at(10).ok()),
            61 => self.sample(out()?, args, Sampling::Bias(args.at(10)?), args.at(11).ok()),
            62 => self.sample(out()?, args, Sampling::Level(args.at(10)?), None),
            63 => self.sample(
                out()?,
                args,
                Sampling::Gradients(args.range(10..16)?.to_vec()),
                args.at(16).ok(),
            ),
            64 => self.sample(
                out()?,
                args,
                Sampling::Compare(args.at(10)?),
                args.at(11).ok(),
            ),
            65 => self.sample(out()?, args, Sampling::CompareLevelZero(args.at(10)?), None),
            66 => self.texture_load(out()?, args),
            67 => self.texture_store(args),
            68 | 139 => self.buffer_load(out()?, args),
            69 | 140 => self.buffer_store(args),
            70 => self.update_counter(out()?, args),
            71 => {
                let status = self.source(args.at(1)?)?;
                let dest = self.define(out()?);
                self.out
                    .emit(op::CHECK_ACCESS_FULLY_MAPPED, &[&dest, &status]);
                Ok(())
            }
            72 => self.dimensions(out()?, args),
            73 | 74 => self.gather(number == 74, out()?, args),
            75 => {
                let handle = self.handle(args.at(1)?)?;
                let texture = self.resource_operand(&handle, XYZW);
                let sample = self.source(args.at(2)?)?;
                self.sample_position(out()?, &texture, &sample)
            }
            76 => {
                let target = Operand::new(kind::RASTERIZER, XYZW, Vec::new());
                let sample = self.source(args.at(1)?)?;
                self.sample_position(out()?, &target, &sample)
            }
            77 => {
                let target = Operand::new(kind::RASTERIZER, Components::Select(0), Vec::new());
                let dest = self.define(out()?);
                self.out.control(op::SAMPLE_INFO, 1, &[&dest, &target]);
                Ok(())
            }
            78 => self.atomic(out()?, args),
            79 => self.compare_exchange(out()?, args),
            81 => self.calculate_lod(out()?, args),
            _ => Err(Error::Unsupported("a dx.op this front end does not lower")),
        }
    }

    /// A register for what a resource returns, with only the fields read, and
    /// the lane for its status if that is read too.
    fn returned(&mut self, result: ValueId) -> (Operand, Option<Operand>) {
        let used = self.used.get(&result).copied().unwrap_or(0);
        let register = self.register();
        let status = (used & 1 << 4 != 0).then(|| self.lane());
        self.locations.insert(
            result,
            Location::Aggregate {
                register,
                status: status.map(temp_read),
            },
        );
        let mask = if used & 15 == 0 { 1 } else { used & 15 };
        (
            Operand::temp_write(register, mask),
            status.map(crate::lower::temp_write),
        )
    }

    fn cbuffer_load(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let row = self.index(args.at(2)?, 0)?;
        let buffer = Operand::new(
            kind::CONSTANT_BUFFER,
            XYZW,
            vec![Index::Immediate(handle.id), handle.index, row],
        );
        if let Some(half) = self.short_fields(result, 8)? {
            let register = self.register();
            self.out
                .emit(op::MOV, &[&Operand::temp_write(register, 15), &buffer]);
            // A row of native 16-bit values holds eight, two to a word.
            let fields = (0..8)
                .map(|field| {
                    let word = Operand::temp_lane(register, field / 2);
                    self.short_of(&word, &Operand::literal(16 * (field % 2)), half)
                })
                .collect();
            self.locations.insert(result, Location::Fields(fields));
            return Ok(());
        }
        let (mut dest, _) = self.returned(result);
        // A 64-bit overload's fields take two lanes each.
        if let Type::Struct { elements, .. } = self.ty(result)?
            && let Some(&field) = elements.first()
            && *self.module.ty(field)? == Type::Integer(64)
        {
            dest.components = Components::Mask(0xf);
        }
        self.out.emit(op::MOV, &[&dest, &buffer]);
        Ok(())
    }

    /// An offset's constant lanes as a sample control word, if any is set.
    fn offsets(&self, args: &[ValueId]) -> Result<Vec<u32>> {
        let mut word = 0;
        for (lane, &id) in args.iter().enumerate() {
            if self.is_undef(id) {
                continue;
            }
            let value = self
                .constant_int(id)
                .ok_or(Error::Malformed("texel offset"))? as u32;
            word |= (value & 15) << (9 + lane * 4);
        }
        Ok(if word == 0 {
            Vec::new()
        } else {
            vec![1 | word]
        })
    }

    fn sampler(&self, id: ValueId, components: Components) -> Result<Operand> {
        let handle = self.handle(id)?;
        Ok(self.resource_operand(&handle, components))
    }

    fn sample(
        &mut self,
        result: ValueId,
        args: Arguments<'_>,
        sampling: Sampling,
        clamp: Option<ValueId>,
    ) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        // A comparison reads one lane, which its texture operand selects.
        let compares = matches!(
            sampling,
            Sampling::Compare(_) | Sampling::CompareLevelZero(_)
        );
        let texture = self.resource_operand(
            &handle,
            if compares {
                Components::Swizzle(0)
            } else {
                XYZW
            },
        );
        let sampler = self.sampler(args.at(2)?, Components::None)?;
        let coordinates = Operand::temp_vector(self.vector_of(args.range(3..7)?)?);
        let extensions = describe(&resource, self.offsets(args.range(7..10)?)?);
        let mut extra = Vec::new();
        let (plain, feedback) = match sampling {
            Sampling::Plain => (op::SAMPLE, op::SAMPLE_CLAMP_FEEDBACK),
            Sampling::Bias(bias) => {
                extra.push(self.source(bias)?);
                (op::SAMPLE_B, op::SAMPLE_B_CLAMP_FEEDBACK)
            }
            Sampling::Level(level) => {
                extra.push(self.source(level)?);
                (op::SAMPLE_L, op::SAMPLE_L_FEEDBACK)
            }
            Sampling::Gradients(gradients) => {
                let (x, y) = gradients.split_at(3);
                extra.push(Operand::temp_vector(self.vector_of(x)?));
                extra.push(Operand::temp_vector(self.vector_of(y)?));
                (op::SAMPLE_D, op::SAMPLE_D_CLAMP_FEEDBACK)
            }
            Sampling::Compare(reference) => {
                extra.push(self.source(reference)?);
                (op::SAMPLE_C, op::SAMPLE_C_CLAMP_FEEDBACK)
            }
            Sampling::CompareLevelZero(reference) => {
                extra.push(self.source(reference)?);
                (op::SAMPLE_C_LZ, op::SAMPLE_C_LZ_FEEDBACK)
            }
        };
        // A clamp of zero, as the runtime's conversion of DXBC writes for
        // none, clamps nothing.
        let clamp = match clamp {
            Some(id) if !self.is_undef(id) && !self.is_zero(id) => Some(self.source(id)?),
            _ => None,
        };
        let (dest, status) = self.returned(result);
        let null = Operand::null();
        let tracked = status.is_some() || clamp.is_some();
        let mut operands = vec![&dest];
        if tracked {
            operands.push(status.as_ref().unwrap_or(&null));
        }
        operands.extend([&coordinates, &texture, &sampler]);
        operands.extend(&extra);
        operands.extend(&clamp);
        let opcode = if tracked { feedback } else { plain };
        self.out.with_extensions(opcode, 0, &extensions, &operands);
        Ok(())
    }

    fn gather(&mut self, compare: bool, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let texture = self.resource_operand(&handle, XYZW);
        let channel = self
            .constant_int(args.at(9)?)
            .ok_or(Error::Malformed("gather channel"))? as u32;
        let sampler = self.sampler(args.at(2)?, Components::Swizzle(channel * 0x55))?;
        let coordinates = Operand::temp_vector(self.vector_of(args.range(3..7)?)?);
        let reference = if compare {
            Some(self.source(args.at(10)?)?)
        } else {
            None
        };
        let in_range = |id: ValueId, this: &Self| {
            this.is_undef(id)
                || this
                    .constant_int(id)
                    .is_some_and(|value| (-8..8).contains(&value))
        };
        let immediate = in_range(args.at(7)?, self) && in_range(args.at(8)?, self);
        let (words, offset) = if immediate {
            (self.offsets(args.range(7..9)?)?, None)
        } else {
            (
                Vec::new(),
                Some(Operand::temp_vector(self.vector_of(args.range(7..9)?)?)),
            )
        };
        let extensions = describe(&resource, words);
        let (dest, status) = self.returned(result);
        let null = Operand::null();
        let mut operands = vec![&dest];
        if status.is_some() {
            operands.push(status.as_ref().unwrap_or(&null));
        }
        operands.push(&coordinates);
        operands.extend(&offset);
        operands.extend([&texture, &sampler]);
        operands.extend(&reference);
        let opcode = match (status.is_some(), offset.is_some(), compare) {
            (false, false, false) => op::GATHER4,
            (false, false, true) => op::GATHER4_C,
            (false, true, false) => op::GATHER4_PO,
            (false, true, true) => op::GATHER4_PO_C,
            (true, false, false) => op::GATHER4_FEEDBACK,
            (true, false, true) => op::GATHER4_C_FEEDBACK,
            (true, true, false) => op::GATHER4_PO_FEEDBACK,
            (true, true, true) => op::GATHER4_PO_C_FEEDBACK,
        };
        self.out.with_extensions(opcode, 0, &extensions, &operands);
        Ok(())
    }

    fn texture_load(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let texture = self.resource_operand(&handle, XYZW);
        let (level, coordinates) = (args.at(2)?, args.range(3..6)?);
        if handle.class == Class::UnorderedAccess {
            let address = Operand::temp_vector(self.vector_of(coordinates)?);
            let (dest, status) = self.returned(result);
            if status.is_some() {
                return Err(Error::Unsupported("a status from a typed UAV load"));
            }
            let extensions = describe(&resource, Vec::new());
            self.out.with_extensions(
                op::LD_UAV_TYPED,
                0,
                &extensions,
                &[&dest, &address, &texture],
            );
            return Ok(());
        }
        let extensions = describe(&resource, self.offsets(args.range(6..9)?)?);
        let multisampled = is_multisampled(&resource);
        let address = if multisampled {
            self.vector_of(coordinates)?
        } else {
            let mut lanes = coordinates.to_vec();
            lanes.push(level);
            self.vector_of(&lanes)?
        };
        let address = Operand::temp_vector(address);
        let sample = if multisampled {
            Some(self.source(level)?)
        } else {
            None
        };
        let (dest, status) = self.returned(result);
        let null = Operand::null();
        let mut operands = vec![&dest];
        if status.is_some() {
            operands.push(status.as_ref().unwrap_or(&null));
        }
        operands.extend([&address, &texture]);
        operands.extend(&sample);
        let opcode = match (multisampled, status.is_some()) {
            (false, false) => op::LD,
            (true, false) => op::LD_MS,
            (false, true) => op::LD_FEEDBACK,
            (true, true) => op::LD_MS_FEEDBACK,
        };
        self.out.with_extensions(opcode, 0, &extensions, &operands);
        Ok(())
    }

    fn texture_store(&mut self, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let uav = self.resource_operand(&handle, Components::Mask(15));
        let address = Operand::temp_vector(self.vector_of(args.range(2..5)?)?);
        let value = Operand::temp_vector(self.vector_of(args.range(5..9)?)?);
        let extensions = describe(&resource, Vec::new());
        self.out.with_extensions(
            op::STORE_UAV_TYPED,
            0,
            &extensions,
            &[&uav, &address, &value],
        );
        Ok(())
    }

    fn buffer_load(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        if let Type::Struct { elements, .. } = self.ty(result)?
            && let Some(&field) = elements.first()
            && *self.module.ty(field)? == Type::Integer(64)
        {
            return self.wide_buffer_load(result, &handle, &resource, args);
        }
        if matches!(resource.shape, RAW_BUFFER | STRUCTURED_BUFFER)
            && let Some(half) = self.short_fields(result, 4)?
        {
            return self.short_buffer_load(result, &handle, &resource, args, half);
        }
        let buffer = self.resource_operand(&handle, XYZW);
        let index = self.source(args.at(2)?)?;
        let extensions = describe(&resource, Vec::new());
        let structured = resource.shape == STRUCTURED_BUFFER;
        let offset = if structured {
            Some(self.source(args.at(3)?)?)
        } else {
            None
        };
        let (dest, status) = self.returned(result);
        let typed_uav = handle.class == Class::UnorderedAccess && resource.shape == TYPED_BUFFER;
        if status.is_some() && (resource.shape != TYPED_BUFFER || typed_uav) {
            return Err(Error::Unsupported("a status from a buffer load"));
        }
        let null = Operand::null();
        let mut operands = vec![&dest];
        if status.is_some() {
            operands.push(status.as_ref().unwrap_or(&null));
        }
        operands.push(&index);
        operands.extend(&offset);
        operands.push(&buffer);
        let opcode = match resource.shape {
            RAW_BUFFER => op::LD_RAW,
            STRUCTURED_BUFFER => op::LD_STRUCTURED,
            _ if typed_uav => op::LD_UAV_TYPED,
            _ if status.is_some() => op::LD_FEEDBACK,
            _ => op::LD,
        };
        self.out.with_extensions(opcode, 0, &extensions, &operands);
        Ok(())
    }

    fn buffer_store(&mut self, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        if self.is_wide(args.at(4)?)? {
            return self.wide_buffer_store(&handle, &resource, args);
        }
        if self.native16
            && matches!(resource.shape, RAW_BUFFER | STRUCTURED_BUFFER)
            && matches!(self.ty(args.at(4)?)?, Type::Half | Type::Integer(16))
        {
            return self.short_buffer_store(&handle, &resource, args);
        }
        let index = self.source(args.at(2)?)?;
        let value = Operand::temp_vector(self.vector_of(args.range(4..8)?)?);
        let written = self
            .constant_int(args.at(8)?)
            .ok_or(Error::Malformed("store mask"))? as u32;
        match resource.shape {
            RAW_BUFFER => {
                let uav = self.resource_operand(&handle, Components::Mask(written));
                self.out.emit(op::STORE_RAW, &[&uav, &index, &value]);
            }
            STRUCTURED_BUFFER => {
                let uav = self.resource_operand(&handle, Components::Mask(written));
                let offset = self.source(args.at(3)?)?;
                self.out
                    .emit(op::STORE_STRUCTURED, &[&uav, &index, &offset, &value]);
            }
            _ => {
                let uav = self.resource_operand(&handle, Components::Mask(15));
                let extensions = describe(&resource, Vec::new());
                self.out.with_extensions(
                    op::STORE_UAV_TYPED,
                    0,
                    &extensions,
                    &[&uav, &index, &value],
                );
            }
        }
        Ok(())
    }

    /// Whether a native shader's load returns `count` 16-bit fields, and
    /// whether they are f16.
    fn short_fields(&self, result: ValueId, count: usize) -> Result<Option<bool>> {
        if !self.native16 {
            return Ok(None);
        }
        let Type::Struct { elements, .. } = self.ty(result)? else {
            return Ok(None);
        };
        let Some(&field) = elements.first() else {
            return Ok(None);
        };
        let values = elements.len() - usize::from(elements.len() > count);
        Ok(match self.module.ty(field)? {
            Type::Half if values >= count => Some(true),
            Type::Integer(16) if values >= count => Some(false),
            _ => None,
        })
    }

    /// The 16 bits of `word` at bit `shift`, as an f16's f32 or an i16.
    fn short_of(&mut self, word: &Operand, shift: &Operand, half: bool) -> Operand {
        let bits = self.compute(op::UBFE, &[&Operand::literal(16), shift, word]);
        if half {
            self.compute(op::F16_TO_F32, &[&bits])
        } else {
            bits
        }
    }

    /// A raw or structured buffer's byte address of 16-bit field `field`,
    /// as the word holding it and the bit its half starts at.
    fn short_address(
        &mut self,
        resource: &Resource,
        args: Arguments<'_>,
        field: u32,
    ) -> Result<(Operand, Option<Operand>, Operand)> {
        let base = if resource.shape == STRUCTURED_BUFFER {
            self.source(args.at(3)?)?
        } else {
            self.source(args.at(2)?)?
        };
        let at = self.compute(op::IADD, &[&base, &Operand::literal(2 * field)]);
        let aligned = self.compute(op::AND, &[&at, &Operand::literal(!3)]);
        let bit = self.compute(op::ISHL, &[&at, &Operand::literal(3)]);
        let shift = self.compute(op::AND, &[&bit, &Operand::literal(16)]);
        Ok(if resource.shape == STRUCTURED_BUFFER {
            (self.source(args.at(2)?)?, Some(aligned), shift)
        } else {
            (aligned, None, shift)
        })
    }

    /// `rawBufferLoad` of native 16-bit fields, each the half of the word
    /// its byte address selects.
    fn short_buffer_load(
        &mut self,
        result: ValueId,
        handle: &Handle,
        resource: &Resource,
        args: Arguments<'_>,
        half: bool,
    ) -> Result<()> {
        let used = self.used.get(&result).copied().unwrap_or(0);
        if used & 1 << 4 != 0 {
            return Err(Error::Unsupported("a status from a buffer load"));
        }
        // The word at the address, whichever lane takes it.
        let buffer = self.resource_operand(handle, Components::Swizzle(0));
        let extensions = describe(resource, Vec::new());
        let opcode = if resource.shape == RAW_BUFFER {
            op::LD_RAW
        } else {
            op::LD_STRUCTURED
        };
        let mut fields = Vec::with_capacity(4);
        for field in 0..4 {
            if used & 1 << field == 0 {
                fields.push(Operand::literal(0));
                continue;
            }
            let (index, offset, shift) = self.short_address(resource, args, field)?;
            let lane = self.lane();
            let mut operands = vec![&index];
            operands.extend(&offset);
            let dest = crate::lower::temp_write(lane);
            let mut all = vec![&dest];
            all.extend(operands);
            all.push(&buffer);
            self.out.with_extensions(opcode, 0, &extensions, &all);
            fields.push(self.short_of(&temp_read(lane), &shift, half));
        }
        self.locations.insert(result, Location::Fields(fields));
        Ok(())
    }

    /// `rawBufferStore` of native 16-bit values: each merges into the word
    /// its byte address selects with an atomic AND and OR, so that a store to
    /// the word's other half, by another thread, stays.
    fn short_buffer_store(
        &mut self,
        handle: &Handle,
        resource: &Resource,
        args: Arguments<'_>,
    ) -> Result<()> {
        let written = self
            .constant_int(args.at(8)?)
            .ok_or(Error::Malformed("store mask"))? as u32;
        let half = *self.ty(args.at(4)?)? == Type::Half;
        let uav = self.resource_operand(handle, Components::None);
        for field in 0..4 {
            if written & 1 << field == 0 {
                continue;
            }
            let value = self.source(args.at(4 + field as usize)?)?;
            let bits = if half {
                self.compute(op::F32_TO_F16, &[&value])
            } else {
                self.compute(op::AND, &[&value, &Operand::literal(0xffff)])
            };
            let (index, offset, shift) = self.short_address(resource, args, field)?;
            let address = match offset {
                Some(offset) => Operand::temp_vector(self.vector(&[index, offset])),
                None => index,
            };
            let placed = self.compute(op::ISHL, &[&bits, &shift]);
            let mask = self.compute(op::ISHL, &[&Operand::literal(0xffff), &shift]);
            let keep = self.compute(op::NOT, &[&mask]);
            for (opcode, operand) in [(op::ATOMIC_AND, &keep), (op::ATOMIC_OR, &placed)] {
                let old = crate::lower::temp_write(self.lane());
                self.out.emit(opcode, &[&old, &uav, &address, operand]);
            }
        }
        Ok(())
    }

    /// Where the second register of a 64-bit access goes: 16 bytes on in a
    /// raw buffer's address or a structure's offset.
    fn wide_address(
        &mut self,
        resource: &Resource,
        args: Arguments<'_>,
        half: u32,
    ) -> Result<(Operand, Option<Operand>)> {
        let mut index = self.source(args.at(2)?)?;
        let mut offset = None;
        if resource.shape == STRUCTURED_BUFFER {
            offset = Some(self.source(args.at(3)?)?);
        } else if resource.shape != RAW_BUFFER {
            return Err(Error::Malformed("64-bit values in a typed buffer"));
        }
        if half == 1 {
            let moved = offset.as_ref().unwrap_or(&index).clone();
            let moved = self.compute(op::IADD, &[&moved, &Operand::literal(16)]);
            match offset.as_mut() {
                Some(offset) => *offset = moved,
                None => index = moved,
            }
        }
        Ok((index, offset))
    }

    /// `rawBufferLoad.i64`: up to four 64-bit fields, two to a register.
    fn wide_buffer_load(
        &mut self,
        result: ValueId,
        handle: &Handle,
        resource: &Resource,
        args: Arguments<'_>,
    ) -> Result<()> {
        let used = self.used.get(&result).copied().unwrap_or(0);
        if used & 1 << 4 != 0 {
            return Err(Error::Unsupported("a status from a buffer load"));
        }
        let buffer = self.resource_operand(handle, XYZW);
        let extensions = describe(resource, Vec::new());
        let opcode = if resource.shape == RAW_BUFFER {
            op::LD_RAW
        } else {
            op::LD_STRUCTURED
        };
        let mut fields = Vec::with_capacity(8);
        for half in 0..2 {
            let register = self.register();
            fields.extend((0..4).map(|lane| temp_read((register, lane))));
            let wanted = used >> (2 * half) & 3;
            if wanted == 0 {
                continue;
            }
            let (index, offset) = self.wide_address(resource, args, half)?;
            let dest = Operand::temp_write(register, words_of(wanted));
            let mut operands = vec![&dest, &index];
            operands.extend(&offset);
            operands.push(&buffer);
            self.out.with_extensions(opcode, 0, &extensions, &operands);
        }
        self.locations.insert(result, Location::Fields(fields));
        Ok(())
    }

    /// `rawBufferStore.i64`: up to four 64-bit fields, two to a register.
    fn wide_buffer_store(
        &mut self,
        handle: &Handle,
        resource: &Resource,
        args: Arguments<'_>,
    ) -> Result<()> {
        let written = self
            .constant_int(args.at(8)?)
            .ok_or(Error::Malformed("store mask"))? as u32;
        let mut words = Vec::with_capacity(8);
        for field in 0..4 {
            if written & 1 << field != 0 {
                words.extend(self.wide(args.at(4 + field)?)?);
            } else {
                words.extend([Operand::literal(0), Operand::literal(0)]);
            }
        }
        for half in 0..2 {
            let wanted = written >> (2 * half) & 3;
            if wanted == 0 {
                continue;
            }
            let value = Operand::temp_vector(self.vector(&words[4 * half as usize..][..4]));
            let (index, offset) = self.wide_address(resource, args, half)?;
            let uav = self.resource_operand(handle, Components::Mask(words_of(wanted)));
            match offset {
                Some(offset) => self
                    .out
                    .emit(op::STORE_STRUCTURED, &[&uav, &index, &offset, &value]),
                None => self.out.emit(op::STORE_RAW, &[&uav, &index, &value]),
            }
        }
        Ok(())
    }

    fn update_counter(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let uav = self.resource_operand(&handle, Components::None);
        let increment = self
            .constant_int(args.at(2)?)
            .ok_or(Error::Malformed("counter direction"))?;
        let opcode = if increment > 0 {
            op::ALLOC
        } else {
            op::CONSUME
        };
        let dest = self.define(result);
        self.out.emit(opcode, &[&dest, &uav]);
        Ok(())
    }

    fn dimensions(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let target = self.resource_operand(&handle, XYZW);
        let used = self.used.get(&result).copied().unwrap_or(0);
        let extensions = describe(&resource, Vec::new());
        let (dest, _) = self.returned(result);
        if matches!(
            resource.shape,
            TYPED_BUFFER | RAW_BUFFER | STRUCTURED_BUFFER
        ) {
            self.out
                .with_extensions(op::BUFINFO, 0, &extensions, &[&dest, &target]);
            return Ok(());
        }
        let level = if self.is_undef(args.at(2)?) {
            Operand::literal(0)
        } else {
            self.source(args.at(2)?)?
        };
        // A multisampled texture's last field is how many samples it has.
        let samples = is_multisampled(&resource) && used & 8 != 0;
        let Components::Mask(mask) = dest.components else {
            return Err(Error::Malformed("dimensions"));
        };
        let register = dest.indices[0].clone();
        let Index::Immediate(register) = register else {
            return Err(Error::Malformed("dimensions"));
        };
        if !samples || mask & 7 != 0 {
            let levels = Operand::temp_write(register, if samples { mask & 7 } else { mask });
            self.out
                .with_extensions(op::RESINFO, 2, &extensions, &[&levels, &level, &target]);
        }
        if samples {
            let count = self.resource_operand(&handle, Components::Swizzle(0));
            self.out.control(
                op::SAMPLE_INFO,
                1,
                &[&Operand::temp_write(register, 8), &count],
            );
        }
        Ok(())
    }

    fn sample_position(
        &mut self,
        result: ValueId,
        target: &Operand,
        sample: &Operand,
    ) -> Result<()> {
        let (dest, _) = self.returned(result);
        self.out.emit(op::SAMPLE_POS, &[&dest, target, sample]);
        Ok(())
    }

    fn atomic_address(
        &mut self,
        resource: &Resource,
        args: Arguments<'_>,
        first: usize,
    ) -> Result<Operand> {
        match resource.shape {
            RAW_BUFFER | TYPED_BUFFER => self.source(args.at(first)?),
            STRUCTURED_BUFFER => Ok(Operand::temp_vector(
                self.vector_of(args.range(first..first + 2)?)?,
            )),
            _ => Ok(Operand::temp_vector(
                self.vector_of(args.range(first..first + 3)?)?,
            )),
        }
    }

    fn atomic(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let uav = self.resource_operand(&handle, Components::None);
        let opcode = match self.constant_int(args.at(2)?) {
            Some(0) => op::ATOMIC_IADD,
            Some(1) => op::ATOMIC_AND,
            Some(2) => op::ATOMIC_OR,
            Some(3) => op::ATOMIC_XOR,
            Some(4) => op::ATOMIC_IMIN,
            Some(5) => op::ATOMIC_IMAX,
            Some(6) => op::ATOMIC_UMIN,
            Some(7) => op::ATOMIC_UMAX,
            Some(8) => op::ATOMIC_EXCHANGE,
            _ => return Err(Error::Malformed("atomic operation")),
        };
        let address = self.atomic_address(&resource, args, 3)?;
        if self.is_wide(args.at(6)?)? {
            let operation = match opcode {
                op::ATOMIC_IADD => Operation::Add,
                op::ATOMIC_AND => Operation::And,
                op::ATOMIC_OR => Operation::Or,
                op::ATOMIC_XOR => Operation::Xor,
                op::ATOMIC_IMIN => Operation::IMin,
                op::ATOMIC_IMAX => Operation::IMax,
                op::ATOMIC_UMIN => Operation::UMin,
                op::ATOMIC_UMAX => Operation::UMax,
                _ => Operation::Exchange,
            };
            let pair = self.wide_atomic(operation, [&uav, &address], args.range(6..7)?)?;
            self.locations.insert(result, Location::Wide(pair));
            return Ok(());
        }
        let value = self.source(args.at(6)?)?;
        let dest = self.define(result);
        self.out.emit(opcode, &[&dest, &uav, &address, &value]);
        Ok(())
    }

    /// A 64-bit atomic on a UAV or groupshared memory, the device's private
    /// instruction: its values in a register's first two lanes, and the old
    /// value it returns in those of another.
    pub(crate) fn wide_atomic(
        &mut self,
        operation: Operation,
        [target, address]: [&Operand; 2],
        values: &[ValueId],
    ) -> Result<Pair> {
        let mut sources = Vec::with_capacity(values.len());
        for &value in values {
            let words = self.wide(value)?;
            sources.push(Operand::temp_vector(self.vector(&words)));
        }
        let register = self.register();
        let dest = Operand::temp_write(register, 3);
        let mut operands = vec![&dest, target, address];
        operands.extend(&sources);
        self.out.control(OPCODE, operation.control(), &operands);
        Ok([0, 1].map(|lane| temp_read((register, lane))))
    }

    fn compare_exchange(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle = self.handle(args.at(1)?)?;
        let resource = self.resource(&handle)?.clone();
        let uav = self.resource_operand(&handle, Components::None);
        let address = self.atomic_address(&resource, args, 2)?;
        if self.is_wide(args.at(6)?)? {
            let pair = self.wide_atomic(
                Operation::CompareExchange,
                [&uav, &address],
                args.range(5..7)?,
            )?;
            self.locations.insert(result, Location::Wide(pair));
            return Ok(());
        }
        let (compare, value) = (self.source(args.at(5)?)?, self.source(args.at(6)?)?);
        let dest = self.define(result);
        self.out.emit(
            op::ATOMIC_COMPARE_EXCHANGE,
            &[&dest, &uav, &address, &compare, &value],
        );
        Ok(())
    }

    fn calculate_lod(&mut self, result: ValueId, args: Arguments<'_>) -> Result<()> {
        let handle: Handle = self.handle(args.at(1)?)?;
        let texture = self.resource_operand(&handle, XYZW);
        let sampler = self.sampler(args.at(2)?, Components::None)?;
        let coordinates = Operand::temp_vector(self.vector_of(args.range(3..6)?)?);
        let clamped = self
            .constant_int(args.at(6)?)
            .ok_or(Error::Malformed("lod clamp"))?;
        // Clamped in the first lane, and not in the second.
        let dest = self.define(result);
        let lanes = self.register();
        self.out.emit(
            op::LOD,
            &[
                &Operand::temp_write(lanes, 3),
                &coordinates,
                &texture,
                &sampler,
            ],
        );
        let lane = u32::from(clamped == 0);
        self.out
            .emit(op::MOV, &[&dest, &Operand::temp_lane(lanes, lane)]);
        Ok(())
    }
}
