//! Group-shared memory has no 64-bit view, so 64-bit shared atomics serialize
//! through a hashed spinlock taken one subgroup lane at a time to avoid
//! intra-subgroup deadlock. R32G32_UINT image atomics use the device's paired
//! R64_UINT view.
use super::memory::Memory;
use crate::bytecode::{Error, Instruction, Opcode, SHARED};
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{Capability, GlslStd450Op, MemorySemantics, Scope, StorageClass, Word};

const GROUP_LOCKS: u32 = 32;

impl Emitter<'_> {
    pub(in crate::spirv) fn wide_atomic(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let resource = i.operands[1];
        // Buffers outside a root signature come with the shaders that need
        // them.
        if self.root().is_none() {
            return Err(failure());
        }
        if resource.kind() == 10 {
            return self.wide_image_atomic(i, sources);
        }
        let m = self.memory(resource)?;
        let address = self.cast(self.t.uvec4, source(2)?)?;
        let x = self.lane(self.t.uint, address, 0)?;
        let (word, inside) = if let Some(codec) = m.codec {
            // An element is the pair, as the view's format must have it.
            let eight = self.uint(8);
            let wide = (self.b)
                .i_equal(self.t.boolean, None, codec.stride, eight)
                .map_err(|_| failure())?;
            let listed = self.less(x, codec.elements)?;
            let two = self.uint(2);
            let word = self
                .b
                .i_mul(self.t.uint, None, x, two)
                .map_err(|_| failure())?;
            (word, self.all(&[wide, listed])?)
        } else if m.typed {
            return Err(failure());
        } else {
            let y = self.lane(self.t.uint, address, 1)?;
            self.first_word(&m, x, Some(y))?
        };
        let one = self.uint(1);
        let second = self.add_u(word, one)?;
        let within = self.less(second, m.words)?;
        let valid = self.all(&[m.bound, inside, within])?;
        let (operation, value, compare) = self.wide_operands(i, sources)?;
        let found = self.pair_found()?;
        self.when(valid, |e| {
            let old = if resource.kind() == SHARED {
                e.locked(&m, word, operation, value, compare)?
            } else {
                let pointer = e.pair_pointer(&m, word)?;
                e.native(pointer, operation, value, compare)?
            };
            e.store(found, old)
        })?;
        self.wide_result(found)
    }

    fn wide_image_atomic(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let texture = i.operands[1];
        let image = self.storage_image(texture)?;
        let address = sources[2].ok_or_else(failure)?;
        let (coordinate, inside) = self.texel(image, texture.index(), address)?;
        let (wide, held) = self.wide_view(image)?;
        let valid = self.all(&[inside, held])?;
        let (operation, value, compare) = self.wide_operands(i, sources)?;
        let found = self.pair_found()?;
        self.when(valid, |e| {
            let ulong = e.b.type_int(64, 0);
            let ty = e.b.type_pointer(None, StorageClass::Image, ulong);
            let sample = e.uint(0);
            let pointer =
                e.b.image_texel_pointer(ty, None, wide, coordinate, sample)
                    .map_err(|_| failure())?;
            let old = e.native(pointer, operation, value, compare)?;
            e.store(found, old)
        })?;
        self.wide_result(found)
    }

    fn wide_operands(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<(u32, Word, Option<Word>), Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let (compare, value) = if i.op == Opcode::WideAtomicCompareExchange {
            (Some(self.pair_of(source(3)?)?), self.pair_of(source(4)?)?)
        } else {
            (None, self.pair_of(source(3)?)?)
        };
        Ok(((i.token >> 20) & 15, value, compare))
    }

    fn pair_found(&mut self) -> Result<Word, Error> {
        let ulong = self.b.type_int(64, 0);
        let nothing = self.b.constant_null(ulong);
        let found = self.private(ulong, nothing);
        self.store(found, nothing)?;
        Ok(found)
    }

    fn wide_result(&mut self, found: Word) -> Result<Word, Error> {
        let ulong = self.b.type_int(64, 0);
        let found = self.load(ulong, found)?;
        let uvec2 = self.b.type_vector(self.t.uint, 2);
        let pair = (self.b)
            .bitcast(uvec2, None, found)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        let (low, high) = (
            self.lane(self.t.uint, pair, 0)?,
            self.lane(self.t.uint, pair, 1)?,
        );
        let value = (self.b)
            .composite_construct(self.t.uvec4, None, [low, high, zero, zero])
            .map_err(|_| failure())?;
        self.cast(self.t.vec4, value)
    }

    fn pair_of(&mut self, source: Word) -> Result<Word, Error> {
        let value = self.cast(self.t.uvec4, source)?;
        let uvec2 = self.b.type_vector(self.t.uint, 2);
        let pair = self.shuffle(uvec2, value, value, &[0, 1])?;
        let ulong = self.b.type_int(64, 0);
        self.b.bitcast(ulong, None, pair).map_err(|_| failure())
    }

    fn pair_pointer(&mut self, m: &Memory, word: Word) -> Result<Word, Error> {
        let ulong = self.b.type_int(64, 0);
        let four = self.ulong(4)?;
        let offset = self.b.u_convert(ulong, None, word).map_err(|_| failure())?;
        let offset = self
            .b
            .i_mul(ulong, None, offset, four)
            .map_err(|_| failure())?;
        let at = (self.b)
            .i_add(ulong, None, m.variable, offset)
            .map_err(|_| failure())?;
        let pointer = self.pointer(StorageClass::PhysicalStorageBuffer, ulong);
        (self.b)
            .convert_u_to_ptr(pointer, None, at)
            .map_err(|_| failure())
    }

    fn native(
        &mut self,
        pointer: Word,
        operation: u32,
        value: Word,
        compare: Option<Word>,
    ) -> Result<Word, Error> {
        self.b.capability(Capability::Int64Atomics);
        let ulong = self.b.type_int(64, 0);
        let (scope, relaxed) = (self.uint(Scope::Device as u32), self.uint(0));
        let b = &mut self.b;
        match (compare, operation) {
            (Some(compare), _) => b.atomic_compare_exchange(
                ulong, None, pointer, scope, relaxed, relaxed, value, compare,
            ),
            (None, 0) => b.atomic_i_add(ulong, None, pointer, scope, relaxed, value),
            (None, 1) => b.atomic_and(ulong, None, pointer, scope, relaxed, value),
            (None, 2) => b.atomic_or(ulong, None, pointer, scope, relaxed, value),
            (None, 3) => b.atomic_xor(ulong, None, pointer, scope, relaxed, value),
            (None, 4) => b.atomic_s_min(ulong, None, pointer, scope, relaxed, value),
            (None, 5) => b.atomic_s_max(ulong, None, pointer, scope, relaxed, value),
            (None, 6) => b.atomic_u_min(ulong, None, pointer, scope, relaxed, value),
            (None, 7) => b.atomic_u_max(ulong, None, pointer, scope, relaxed, value),
            (None, 8) => b.atomic_exchange(ulong, None, pointer, scope, relaxed, value),
            _ => return Err(failure()),
        }
        .map_err(|_| failure())
    }

    fn combined(
        &mut self,
        operation: u32,
        old: Word,
        value: Word,
        compare: Option<Word>,
    ) -> Result<Word, Error> {
        let ulong = self.b.type_int(64, 0);
        if let Some(compare) = compare {
            let same = (self.b)
                .i_equal(self.t.boolean, None, old, compare)
                .map_err(|_| failure())?;
            return self.select(ulong, same, value, old);
        }
        let glsl = |e: &mut Self, op: GlslStd450Op| e.glsl(ulong, op, &[old, value]);
        let b = &mut self.b;
        match operation {
            0 => b.i_add(ulong, None, old, value),
            1 => b.bitwise_and(ulong, None, old, value),
            2 => b.bitwise_or(ulong, None, old, value),
            3 => b.bitwise_xor(ulong, None, old, value),
            4 => return glsl(self, GlslStd450Op::SMin),
            5 => return glsl(self, GlslStd450Op::SMax),
            6 => return glsl(self, GlslStd450Op::UMin),
            7 => return glsl(self, GlslStd450Op::UMax),
            8 => return Ok(value),
            _ => return Err(failure()),
        }
        .map_err(|_| failure())
    }

    fn locked(
        &mut self,
        m: &Memory,
        word: Word,
        operation: u32,
        value: Word,
        compare: Option<Word>,
    ) -> Result<Word, Error> {
        self.b.capability(Capability::GroupNonUniform);
        self.b.set_version(1, 3);
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let ulong = self.b.type_int(64, 0);
        let uvec2 = self.b.type_vector(uint, 2);
        let locks = self.group_locks()?;
        let one = self.uint(1);
        let pair = (self.b)
            .shift_right_logical(uint, None, word, one)
            .map_err(|_| failure())?;
        let mask = self.uint(GROUP_LOCKS - 1);
        let slot = self
            .b
            .bitwise_and(uint, None, pair, mask)
            .map_err(|_| failure())?;
        let lock = self.chain(uint, StorageClass::Workgroup, locks, &[slot])?;
        let second = self.add_u(word, one)?;
        let words = [self.word_pointer(m, word)?, self.word_pointer(m, second)?];
        let no = self.boolean(false);
        let done = self.private(boolean, no);
        self.store(done, no)?;
        let nothing = self.b.constant_null(ulong);
        let found = self.private(ulong, nothing);
        let group = self.uint(Scope::Workgroup as u32);
        let subgroup = self.uint(Scope::Subgroup as u32);
        let shared = MemorySemantics::WORKGROUP_MEMORY;
        let (acquire, release, relaxed) = (
            self.uint((shared | MemorySemantics::ACQUIRE).bits()),
            self.uint((shared | MemorySemantics::RELEASE).bits()),
            self.uint(0),
        );
        self.repeat(done, |e| {
            let elected = (e.b)
                .group_non_uniform_elect(boolean, None, subgroup)
                .map_err(|_| failure())?;
            e.when(elected, |e| {
                let held = e.private(boolean, no);
                e.store(held, no)?;
                e.repeat(held, |e| {
                    let previous = (e.b)
                        .atomic_exchange(uint, None, lock, group, acquire, one)
                        .map_err(|_| failure())?;
                    let zero = e.uint(0);
                    let free = (e.b)
                        .i_equal(boolean, None, previous, zero)
                        .map_err(|_| failure())?;
                    e.store(held, free)
                })?;
                let mut halves = [0; 2];
                for (half, &pointer) in halves.iter_mut().zip(&words) {
                    *half = (e.b)
                        .atomic_load(uint, None, pointer, group, relaxed)
                        .map_err(|_| failure())?;
                }
                let old = (e.b)
                    .composite_construct(uvec2, None, halves)
                    .map_err(|_| failure())?;
                let old = e.b.bitcast(ulong, None, old).map_err(|_| failure())?;
                let new = e.combined(operation, old, value, compare)?;
                let new = e.b.bitcast(uvec2, None, new).map_err(|_| failure())?;
                for (lane, &pointer) in words.iter().enumerate() {
                    let half = e.lane(uint, new, lane as u32)?;
                    (e.b)
                        .atomic_store(pointer, group, relaxed, half)
                        .map_err(|_| failure())?;
                }
                let zero = e.uint(0);
                (e.b)
                    .atomic_store(lock, group, release, zero)
                    .map_err(|_| failure())?;
                e.store(found, old)?;
                let yes = e.boolean(true);
                e.store(done, yes)
            })
        })?;
        self.load(ulong, found)
    }

    fn group_locks(&mut self) -> Result<Word, Error> {
        if let Some(locks) = self.dx.memory.locks {
            return Ok(locks);
        }
        let length = self.uint(GROUP_LOCKS);
        let array = self.b.type_array(self.t.uint, length);
        let free = self.b.constant_null(array);
        let locks = self.global(array, StorageClass::Workgroup, Some(free));
        self.dx.memory.locks = Some(locks);
        Ok(locks)
    }

    fn repeat(
        &mut self,
        until: Word,
        body: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let (header, start, next, merge) = (self.b.id(), self.b.id(), self.b.id(), self.b.id());
        self.branch(header)?;
        self.block(header)?;
        (self.b)
            .loop_merge(merge, next, rspirv::spirv::LoopControl::NONE, [])
            .map_err(|_| failure())?;
        self.branch(start)?;
        self.block(start)?;
        body(self)?;
        self.branch(next)?;
        self.block(next)?;
        let finished = self.load(self.t.boolean, until)?;
        (self.b)
            .branch_conditional(finished, merge, header, [])
            .map_err(|_| failure())?;
        self.block(merge)
    }
}
