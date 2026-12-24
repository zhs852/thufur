//! SM5 memory: each buffer a stage declares is a storage buffer of words,
//! bound at `STORAGE` by its place among the stage's buffers in key
//! order, the order of the device's graphics plan, and a buffer with a
//! counter has it at `COUNTERS` plus the same place. A byte per view at
//! `STORAGE_BOUND` holds its word offset, or zero for an unbound buffer
//! that reads zero and takes no writes. A compute shader's
//! group-shared memory is an array of words for each declaration. A typed
//! UAV buffer the stage only writes is also a storage texel buffer at
//! `TYPED` plus its place, whose view's format converts what it stores.
//!
//! Every access checks its words against the bound range, as D3D asks of
//! one past it: zero for a read, nothing for a write. Typed buffers are
//! taken as words, which holds for the formats SM5 reads typed (R32); a
//! D3D12 typed buffer decodes the layout its descriptor holds (`codec`).
use super::{COUNTERS, Numeric, SRVS, STORAGE, STORAGE_BOUND, STORAGE_PRESENT, TYPED};
use crate::bytecode::{
    CONSTANT_STORAGE_BASE, Error, Instruction, Opcode, Operand as Register, SHARED, STORAGE as KIND,
};
use crate::dx::root::{ROOT_BLOCK_WORDS, RangeKind, buffer_range, resource_range};
use crate::spirv::{Emitter, failure};
use rspirv::dr::Operand;
use rspirv::spirv::{self, Decoration, Scope, StorageClass, Word};
use thufur_driver_protocol::dx12::descriptor;

/// Where a buffer access lands: the words' variable, its storage class,
/// how many words it has, the bytes of one structure (zero for raw) and
/// whether it is bound at all.
pub(super) struct Memory {
    pub(super) variable: Word,
    pub(super) class: StorageClass,
    prefix: Word,
    pub(super) words: Word,
    pub(super) stride: u32,
    pub(super) typed: bool,
    pub(super) bound: Word,
    /// A D3D12 typed buffer's element layout, its descriptor's elements
    /// and their bytes apart.
    pub(super) codec: Option<Codec>,
}

#[derive(Clone, Copy)]
pub(super) struct Codec {
    pub(super) layout: Word,
    pub(super) elements: Word,
    pub(super) stride: Word,
}

/// The variables of a stage's memory, by key.
#[derive(Default)]
pub(in crate::spirv) struct Variables {
    /// The array of storage descriptors and the block type of an element.
    buffers: Option<(Word, Word)>,
    counters: std::collections::BTreeMap<u32, Word>,
    shared: std::collections::BTreeMap<u32, (Word, u32)>,
    /// The texel buffers of typed buffers the stage only writes: each
    /// one's variable, image type and numeric type.
    texels: std::collections::BTreeMap<u32, (Word, Word, Numeric)>,
    /// The group's locks for 64-bit atomics on its shared words.
    pub(super) locks: Option<Word>,
}

impl Emitter<'_> {
    pub(in crate::spirv) fn declare_memory(&mut self, set: u32) -> Result<(), Error> {
        let Some(bindings) = self.p.dx.as_ref() else {
            return Ok(());
        };
        for (&key, shared) in &bindings.compute.shared {
            let length = self.uint(shared.words);
            let array = self.b.type_array(self.t.uint, length);
            let variable = self.global(array, StorageClass::Workgroup, None);
            self.dx.memory.shared.insert(key, (variable, shared.words));
        }
        // A D3D12 shader reads its buffers through the root block.
        if bindings.buffers.is_empty() || bindings.root.is_some() {
            return Ok(());
        }
        // A class may select a buffer at run time. The table follows
        // the device's binding order even when all indices are static.
        let words = self.b.type_runtime_array(self.t.uint);
        self.decorate(words, Decoration::ArrayStride, &[4]);
        let block = self.b.type_struct([words]);
        self.b
            .member_decorate(block, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        self.decorate(block, Decoration::BufferBlock, &[]);
        let views = 0..SRVS;
        let uavs = SRVS..CONSTANT_STORAGE_BASE;
        let constants = CONSTANT_STORAGE_BASE..CONSTANT_STORAGE_BASE + 14;
        let count = self.uint(bindings.buffers.len() as u32);
        let array = self.b.type_array(block, count);
        let variable = self.global(array, StorageClass::Uniform, None);
        self.decorate(variable, Decoration::DescriptorSet, &[set]);
        self.decorate(variable, Decoration::Binding, &[STORAGE]);
        if !bindings.buffers.keys().any(|key| uavs.contains(key)) {
            self.decorate(variable, Decoration::NonWritable, &[]);
        }
        if bindings.buffers.values().any(|b| b.coherent) {
            self.decorate(variable, Decoration::Coherent, &[]);
        }
        self.dx.memory.buffers = Some((variable, block));
        for (position, (&key, buffer)) in bindings.buffers.iter().enumerate() {
            let known = constants.contains(&key)
                || views.contains(&key)
                || uavs.contains(&key) && !buffer.element;
            if !known {
                return Err(failure());
            }
            if let Some(returns) = buffer.typed
                && !buffer.typed_read
                && uavs.contains(&key)
            {
                let numeric = match returns {
                    3 => Numeric::Signed,
                    4 => Numeric::Unsigned,
                    _ => Numeric::Float,
                };
                let scalar = match numeric {
                    Numeric::Float => self.t.float,
                    Numeric::Unsigned => self.t.uint,
                    Numeric::Signed => self.t.int,
                };
                for capability in [
                    spirv::Capability::ImageBuffer,
                    spirv::Capability::StorageImageWriteWithoutFormat,
                    spirv::Capability::ImageQuery,
                ] {
                    self.b.capability(capability);
                }
                let ty = self.b.type_image(
                    scalar,
                    spirv::Dim::DimBuffer,
                    0,
                    0,
                    0,
                    2,
                    spirv::ImageFormat::Unknown,
                    None,
                );
                let variable = self.global(ty, StorageClass::UniformConstant, None);
                if buffer.coherent {
                    self.decorate(variable, Decoration::Coherent, &[]);
                }
                self.decorate(variable, Decoration::NonReadable, &[]);
                self.decorate(variable, Decoration::DescriptorSet, &[set]);
                self.decorate(variable, Decoration::Binding, &[TYPED + position as u32]);
                self.dx.memory.texels.insert(key, (variable, ty, numeric));
            }
            if buffer.counter != crate::dx::Counter::None {
                let variable = self.global(block, StorageClass::Uniform, None);
                self.decorate(variable, Decoration::DescriptorSet, &[set]);
                self.decorate(variable, Decoration::Binding, &[COUNTERS + position as u32]);
                self.dx.memory.counters.insert(key, variable);
            }
        }
        Ok(())
    }

    fn buffer_position(&self, key: u32) -> Result<u32, Error> {
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        bindings
            .buffers
            .keys()
            .position(|&k| k == key)
            .map(|k| k as u32)
            .ok_or_else(failure)
    }

    fn memory_bound(&mut self, key: u32) -> Result<Word, Error> {
        let position = self.buffer_position(key)?;
        let word = self.integer_bits(STORAGE_BOUND + position / 4)?;
        self.bits_set(word, STORAGE_PRESENT << (8 * (position % 4)))
    }

    /// The byte for the selected view gives the word offset in its aligned descriptor.
    fn buffer_memory(&mut self, position: Word, stride: u32, typed: bool) -> Result<Memory, Error> {
        let (table, block) = self.dx.memory.buffers.ok_or_else(failure)?;
        let variable = self.chain(block, StorageClass::Uniform, table, &[position])?;
        let words = self
            .b
            .array_length(self.t.uint, None, variable, 0)
            .map_err(|_| failure())?;
        let (four, width) = (self.uint(4), self.uint(8));
        let index = self
            .b
            .u_div(self.t.uint, None, position, four)
            .map_err(|_| failure())?;
        let word = self.integer_at(STORAGE_BOUND, index)?;
        let lane = self
            .b
            .u_mod(self.t.uint, None, position, four)
            .map_err(|_| failure())?;
        let shift = self
            .b
            .i_mul(self.t.uint, None, lane, width)
            .map_err(|_| failure())?;
        let byte = self
            .b
            .bit_field_u_extract(self.t.uint, None, word, shift, width)
            .map_err(|_| failure())?;
        let mask = self.uint(STORAGE_PRESENT - 1);
        let prefix = self
            .b
            .bitwise_and(self.t.uint, None, byte, mask)
            .map_err(|_| failure())?;
        let bound = self.bits_set(byte, STORAGE_PRESENT)?;
        let words = self
            .b
            .i_sub(self.t.uint, None, words, prefix)
            .map_err(|_| failure())?;
        Ok(Memory {
            variable,
            class: StorageClass::Uniform,
            prefix,
            words,
            stride,
            typed,
            bound,
            codec: None,
        })
    }

    pub(super) fn memory(&mut self, resource: Register) -> Result<Memory, Error> {
        let key = resource.index() as u32;
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        if resource.kind() == SHARED {
            let &(variable, words) = self.dx.memory.shared.get(&key).ok_or_else(failure)?;
            let stride = bindings
                .compute
                .shared
                .get(&key)
                .ok_or_else(failure)?
                .stride;
            return Ok(Memory {
                variable,
                class: StorageClass::Workgroup,
                prefix: self.uint(0),
                words: self.uint(words),
                stride,
                typed: false,
                bound: self.boolean(true),
                codec: None,
            });
        }
        if resource.kind() != KIND {
            return Err(failure());
        }
        if bindings.root.is_some() {
            let element = self.element(resource)?;
            return self.root_memory(key, element);
        }
        if resource.relative.is_some() {
            return Err(failure());
        }
        let buffer = bindings.buffers.get(&key).ok_or_else(failure)?;
        let (stride, typed) = (buffer.stride, buffer.typed.is_some());
        let position = self.uint(self.buffer_position(key)?);
        self.buffer_memory(position, stride, typed)
    }

    /// A D3D12 buffer: through a descriptor in the heap, a root
    /// descriptor's VA, or the root block's own constants. An unbound one
    /// has no words.
    fn root_memory(&mut self, key: u32, element: Word) -> Result<Memory, Error> {
        use crate::dx::root::{RangeKind, Source};
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        let buffer = bindings.buffers.get(&key).ok_or_else(failure)?;
        let (stride, typed) = (buffer.stride, buffer.typed.is_some());
        // Buffers a packed range selects come with the shaders that need
        // them.
        if buffer.indexed {
            return Err(failure());
        }
        let (kind, id) = buffer_range(key);
        let source = self.root().ok_or_else(failure)?.source(kind, id);
        let wanted = match (kind, stride != 0, typed) {
            (RangeKind::Cbv, ..) => descriptor::CBV,
            (RangeKind::Srv, _, true) => descriptor::SRV_TYPED,
            (RangeKind::Srv, true, _) => descriptor::SRV_STRUCTURED,
            (RangeKind::Srv, ..) => descriptor::SRV_RAW,
            (_, _, true) => descriptor::UAV_TYPED,
            (_, true, _) => descriptor::UAV_STRUCTURED,
            _ => descriptor::UAV_RAW,
        };
        let mut codec = None;
        let (variable, words, bound) = match source {
            Some(Source::Table { .. } | Source::Heap { .. }) => {
                let index = self.table_index(kind, id, element)?.ok_or_else(failure)?;
                let (address, words, bound, typed_codec) =
                    self.described(index, wanted, typed, None)?;
                codec = typed_codec;
                (address, words, bound)
            }
            Some(Source::Descriptor { word }) => {
                let word = self.uint(word);
                let va = self.root_va(word)?;
                let (address, mapped, room) = self.translate(va)?;
                let limit = self.uint(0x3fff_fffc);
                (address, self.fitting(room, limit)?, mapped)
            }
            Some(Source::Constants { word }) => {
                let address = self.root_constants(word)?;
                let words = self.uint(ROOT_BLOCK_WORDS - word);
                (address, words, self.boolean(true))
            }
            Some(Source::Static { .. }) | None => {
                let address = self.root_constants(0)?;
                (address, self.uint(0), self.boolean(false))
            }
        };
        Ok(Memory {
            variable,
            class: StorageClass::PhysicalStorageBuffer,
            prefix: self.uint(0),
            words,
            stride,
            typed,
            bound,
            codec,
        })
    }

    /// The words a window holds from an address on, `room` bytes, at most
    /// `limit`.
    fn fitting(&mut self, room: Word, limit: Word) -> Result<Word, Error> {
        let uint = self.t.uint;
        let ulong = self.b.type_int(64, 0);
        let four = self.ulong(4)?;
        let words = self
            .b
            .u_div(ulong, None, room, four)
            .map_err(|_| failure())?;
        let limit64 = self
            .b
            .u_convert(ulong, None, limit)
            .map_err(|_| failure())?;
        let less = (self.b)
            .u_less_than(self.t.boolean, None, words, limit64)
            .map_err(|_| failure())?;
        let words = self.b.u_convert(uint, None, words).map_err(|_| failure())?;
        self.select(uint, less, words, limit)
    }

    /// The buffer heap descriptor `index` views, if its kind is `wanted`:
    /// its words' address, how many there are, whether it is bound and, for
    /// a typed one, how its elements decode.
    fn described(
        &mut self,
        index: Word,
        wanted: u32,
        typed: bool,
        stride: Option<u32>,
    ) -> Result<(Word, Word, Word, Option<Codec>), Error> {
        let uint = self.t.uint;
        let zero = self.uint(0);
        let r = self.record(0, index)?;
        let mask = self.uint(255);
        let held = (self.b)
            .bitwise_and(uint, None, r.kind, mask)
            .map_err(|_| failure())?;
        let wanted = self.uint(wanted);
        let matches = (self.b)
            .i_equal(self.t.boolean, None, held, wanted)
            .map_err(|_| failure())?;
        let (address, mapped, room) = self.translate(r.va)?;
        let four = self.uint(4);
        // A typed buffer's last element may end inside a word.
        let bytes = if typed {
            let three = self.uint(3);
            self.add_u(r.bytes, three)?
        } else {
            r.bytes
        };
        let limit = (self.b)
            .u_div(uint, None, bytes, four)
            .map_err(|_| failure())?;
        let words = self.fitting(room, limit)?;
        let mut bound = self.all(&[matches, mapped])?;
        if let Some(stride) = stride {
            let stride = self.uint(stride);
            let same = (self.b)
                .i_equal(self.t.boolean, None, r.stride, stride)
                .map_err(|_| failure())?;
            bound = self.all(&[bound, same])?;
        }
        let mut codec = None;
        if typed {
            let one = self.uint(1);
            let none = self.b.i_equal(self.t.boolean, None, r.stride, zero);
            let none = none.map_err(|_| failure())?;
            let stride = self.select(uint, none, one, r.stride)?;
            let elements = self.b.u_div(uint, None, r.bytes, stride);
            let elements = elements.map_err(|_| failure())?;
            let elements = self.select(uint, none, zero, elements)?;
            codec = Some(Codec {
                layout: r.view,
                elements,
                stride,
            });
        }
        let words = self.select(uint, bound, words, zero)?;
        Ok((address, words, bound, codec))
    }

    /// Whether a buffer operand selects its SRV at run time.
    fn indexed_buffer(&self, resource: Register) -> bool {
        resource.kind() == KIND
            && (self.p.dx.as_ref())
                .and_then(|b| b.buffers.get(&(resource.index() as u32)))
                .is_some_and(|b| b.indexed)
    }

    /// An SRV buffer a dynamic array index selects, raw or of structures
    /// `stride` bytes long, which its descriptor must match.
    fn indexed_memory(&mut self, resource: Register, stride: u32) -> Result<Memory, Error> {
        if self.root().is_none() {
            self.b
                .capability(spirv::Capability::StorageBufferArrayDynamicIndexing);
            let (slot, row) = self.stage_view(resource)?;
            let mut memory = self.buffer_memory(slot, stride, false)?;
            let actual = self.lane(self.t.uint, row, 2)?;
            let expected = self.uint(stride);
            let matched = self
                .b
                .i_equal(self.t.boolean, None, actual, expected)
                .map_err(|_| failure())?;
            let size = self.lane(self.t.uint, row, 3)?;
            let zero = self.uint(0);
            let present = self.less(zero, size)?;
            memory.bound = self.all(&[memory.bound, matched, present])?;
            return Ok(memory);
        }
        let raw = self.packed_raw(resource)?;
        let index = self.packed_index(raw, RangeKind::Srv, false)?;
        let (wanted, matched) = if stride == 0 {
            (descriptor::SRV_RAW, None)
        } else {
            (descriptor::SRV_STRUCTURED, Some(stride))
        };
        let (variable, words, bound, _) = self.described(index, wanted, false, matched)?;
        Ok(Memory {
            variable,
            class: StorageClass::PhysicalStorageBuffer,
            prefix: self.uint(0),
            words,
            stride,
            typed: false,
            bound,
            codec: None,
        })
    }

    /// `bufinfo` of an SRV buffer a dynamic array index selects: a raw
    /// one's bytes or a structured or typed one's elements.
    fn indexed_info(&mut self, resource: Register) -> Result<Word, Error> {
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        if self.root().is_none() {
            let (_, row) = self.stage_view(resource)?;
            let count = self.lane(uint, row, 3)?;
            let count = self.splat(self.t.uvec4, count)?;
            return self.cast(self.t.vec4, count);
        }
        let raw = self.packed_raw(resource)?;
        let index = self.packed_index(raw, RangeKind::Srv, false)?;
        let r = self.record(0, index)?;
        let mask = self.uint(255);
        let kind = (self.b)
            .bitwise_and(uint, None, r.kind, mask)
            .map_err(|_| failure())?;
        let is = |e: &mut Self, wanted: u32| -> Result<Word, Error> {
            let wanted = e.uint(wanted);
            e.b.i_equal(boolean, None, kind, wanted)
                .map_err(|_| failure())
        };
        let raw = is(self, descriptor::SRV_RAW)?;
        let structured = is(self, descriptor::SRV_STRUCTURED)?;
        let typed = is(self, descriptor::SRV_TYPED)?;
        let zero = self.uint(0);
        let strided = (self.b)
            .i_not_equal(boolean, None, r.stride, zero)
            .map_err(|_| failure())?;
        let elements_kind = (self.b)
            .logical_or(boolean, None, structured, typed)
            .map_err(|_| failure())?;
        let counted = self.all(&[elements_kind, strided])?;
        let one = self.uint(1);
        let divisor = self.select(uint, strided, r.stride, one)?;
        let elements = (self.b)
            .u_div(uint, None, r.bytes, divisor)
            .map_err(|_| failure())?;
        let count = self.select(uint, counted, elements, zero)?;
        let count = self.select(uint, raw, r.bytes, count)?;
        let count = self.splat(self.t.uvec4, count)?;
        self.cast(self.t.vec4, count)
    }

    /// `ConstantLoadIndexed`: row `index + offset.y` of the constant buffer
    /// a dynamic array index, `bank + offset.x`, selects; zero past it.
    pub(in crate::spirv) fn constant_load_indexed(
        &mut self,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let uint = self.t.uint;
        let bank = self.unsigned_x(source(1)?)?;
        let row = self.unsigned_x(source(2)?)?;
        let offset = source(3)?;
        let (bank_offset, row_offset) = (self.unsigned_x(offset)?, self.unsigned_y(offset)?);
        let bank = self.add_u(bank, bank_offset)?;
        let row = self.add_u(row, row_offset)?;
        let m = if self.root().is_some() {
            let index = self.packed_index(bank, RangeKind::Cbv, false)?;
            let (variable, words, bound, _) =
                self.described(index, descriptor::CBV, false, None)?;
            Memory {
                variable,
                class: StorageClass::PhysicalStorageBuffer,
                prefix: self.uint(0),
                words,
                stride: 0,
                typed: false,
                bound,
                codec: None,
            }
        } else {
            self.b
                .capability(spirv::Capability::StorageBufferArrayDynamicIndexing);
            let (zero, count) = (self.uint(0), self.uint(14));
            let inside = self.less(bank, count)?;
            let bank = self.select(uint, inside, bank, zero)?;
            let first = self.uint(self.buffer_position(CONSTANT_STORAGE_BASE)?);
            let position = self.add_u(first, bank)?;
            let mut m = self.buffer_memory(position, 0, false)?;
            m.bound = self.all(&[inside, m.bound])?;
            m
        };
        self.constant_row(&m, row)
    }

    fn constant_row(&mut self, m: &Memory, row: Word) -> Result<Word, Error> {
        let uint = self.t.uint;
        let four = self.uint(4);
        let vectors = (self.b)
            .u_div(uint, None, m.words, four)
            .map_err(|_| failure())?;
        let inside = self.less(row, vectors)?;
        let inside = self.all(&[m.bound, inside])?;
        let first = self.b.i_mul(uint, None, row, four).map_err(|_| failure())?;
        let mut lanes = [0; 4];
        for (lane, value) in lanes.iter_mut().enumerate() {
            let step = self.uint(lane as u32);
            let at = self.add_u(first, step)?;
            *value = self.read_word(m, at, inside)?;
        }
        let value = (self.b)
            .composite_construct(self.t.uvec4, None, lanes)
            .map_err(|_| failure())?;
        let value = self.cast(self.t.vec4, value)?;
        let zero = self.vec4([0.; 4]);
        let inside = self.splat(self.t.bvec4, inside)?;
        self.select(self.t.vec4, inside, value, zero)
    }

    /// `ld` of a D3D12 typed SRV buffer: element `element`, decoded as its
    /// descriptor's layout says.
    pub(super) fn typed_view_load(&mut self, a: Register, element: Word) -> Result<Word, Error> {
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        let resource = bindings.resources.get(a.index()).ok_or_else(failure)?;
        let index = if bindings.indexed_shapes != 0 && resource.index < 128 {
            let raw = self.packed_raw(a)?;
            Some(self.packed_index(raw, RangeKind::Srv, true)?)
        } else {
            if a.relative.is_some() {
                return Err(failure());
            }
            let (kind, id) = resource_range(u32::from(resource.index));
            let zero = self.uint(0);
            self.table_index(kind, id, zero)?
        };
        let Some(index) = index else {
            return Ok(self.vec4([0.; 4]));
        };
        let (variable, words, bound, codec) =
            self.described(index, descriptor::SRV_TYPED, true, None)?;
        let codec = codec.ok_or_else(failure)?;
        let m = Memory {
            variable,
            class: StorageClass::PhysicalStorageBuffer,
            prefix: self.uint(0),
            words,
            stride: 0,
            typed: true,
            bound,
            codec: Some(codec),
        };
        self.codec_load(&m, codec, element)
    }

    pub(super) fn word_pointer(&mut self, m: &Memory, word: Word) -> Result<Word, Error> {
        if m.class == StorageClass::PhysicalStorageBuffer {
            self.word_pointer_at(m.variable, word)
        } else if m.class == StorageClass::Workgroup {
            self.chain(self.t.uint, m.class, m.variable, &[word])
        } else {
            let member = self.int(0);
            let word = self.add_u(m.prefix, word)?;
            self.chain(self.t.uint, m.class, m.variable, &[member, word])
        }
    }

    /// The word at `at`, which reads past the range harmlessly: robust
    /// buffer access keeps a descriptor's read inside its buffer, and a
    /// D3D12 read outside reads the first word, which is always there.
    fn read_word(&mut self, m: &Memory, at: Word, within: Word) -> Result<Word, Error> {
        if m.class != StorageClass::PhysicalStorageBuffer {
            let pointer = self.word_pointer(m, at)?;
            return self.load(self.t.uint, pointer);
        }
        let zero = self.uint(0);
        let at = self.select(self.t.uint, within, at, zero)?;
        self.word_at(m.variable, at)
    }

    fn write_word(&mut self, m: &Memory, at: Word, value: Word) -> Result<(), Error> {
        let pointer = self.word_pointer(m, at)?;
        if m.class != StorageClass::PhysicalStorageBuffer {
            return self.store(pointer, value);
        }
        self.b
            .store(
                pointer,
                value,
                Some(spirv::MemoryAccess::ALIGNED),
                [Operand::LiteralBit32(4)],
            )
            .map_err(|_| failure())
    }

    pub(super) fn unsigned_x(&mut self, source: Word) -> Result<Word, Error> {
        let value = self.cast(self.t.uvec4, source)?;
        self.lane(self.t.uint, value, 0)
    }

    pub(super) fn unsigned_y(&mut self, source: Word) -> Result<Word, Error> {
        let value = self.cast(self.t.uvec4, source)?;
        self.lane(self.t.uint, value, 1)
    }

    pub(super) fn all(&mut self, conditions: &[Word]) -> Result<Word, Error> {
        let mut all = conditions[0];
        for &c in &conditions[1..] {
            all = self
                .b
                .logical_and(self.t.boolean, None, all, c)
                .map_err(|_| failure())?;
        }
        Ok(all)
    }

    pub(super) fn less(&mut self, a: Word, b: Word) -> Result<Word, Error> {
        self.b
            .u_less_than(self.t.boolean, None, a, b)
            .map_err(|_| failure())
    }

    pub(super) fn add_u(&mut self, a: Word, b: Word) -> Result<Word, Error> {
        self.b.i_add(self.t.uint, None, a, b).map_err(|_| failure())
    }

    /// The structures a structured buffer holds whole.
    fn elements(&mut self, m: &Memory) -> Result<Word, Error> {
        if m.stride == 0 {
            return Ok(m.words);
        }
        let words = self.uint(m.stride / 4);
        self.b
            .u_div(self.t.uint, None, m.words, words)
            .map_err(|_| failure())
    }

    /// The first word an access addresses, and whether its structure is
    /// inside the buffer: for raw memory a byte offset, for structured a
    /// structure and a byte offset in it, for typed an element.
    pub(super) fn first_word(
        &mut self,
        m: &Memory,
        element: Word,
        offset: Option<Word>,
    ) -> Result<(Word, Word), Error> {
        let four = self.uint(4);
        if m.typed {
            return Ok((element, self.boolean(true)));
        }
        if m.stride == 0 {
            let word = self
                .b
                .u_div(self.t.uint, None, element, four)
                .map_err(|_| failure())?;
            return Ok((word, self.boolean(true)));
        }
        let elements = self.elements(m)?;
        let inside = self.less(element, elements)?;
        let words = self.uint(m.stride / 4);
        let base = self
            .b
            .i_mul(self.t.uint, None, element, words)
            .map_err(|_| failure())?;
        let offset = offset.ok_or_else(failure)?;
        let offset = self
            .b
            .u_div(self.t.uint, None, offset, four)
            .map_err(|_| failure())?;
        Ok((self.add_u(base, offset)?, inside))
    }

    /// `ld_raw`, `ld_structured` and typed loads: the components the
    /// resource's swizzle names, zero outside the buffer.
    pub(in crate::spirv) fn memory_load(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let structured = i.op == Opcode::StructuredLoad;
        let resource = i.operands[if structured { 3 } else { 2 }];
        let m = if self.indexed_buffer(resource) {
            self.indexed_memory(resource, i.memory_stride.ok_or_else(failure)?)?
        } else {
            self.memory(resource)?
        };
        let element = self.unsigned_x(source(1)?)?;
        let offset = if structured {
            Some(self.unsigned_x(source(2)?)?)
        } else {
            None
        };
        if let Some(codec) = m.codec {
            let value = self.codec_load(&m, codec, element)?;
            let lanes: Vec<u32> = (0..4)
                .map(|lane| (resource.swizzle() >> (2 * lane)) & 3)
                .collect();
            return self.shuffle(self.t.vec4, value, value, &lanes);
        }
        let (first, inside) = self.first_word(&m, element, offset)?;
        let zero = self.uint(0);
        let mut lanes = [zero; 4];
        if i.op == Opcode::TypedLoad {
            let inside = self.less(first, m.words)?;
            let inside = self.all(&[m.bound, inside])?;
            let word = self.read_word(&m, first, inside)?;
            lanes[0] = self.select(self.t.uint, inside, word, zero)?;
            let float = self
                .p
                .dx
                .as_ref()
                .and_then(|b| b.buffers.get(&(resource.index() as u32)))
                .is_some_and(|b| b.typed == Some(5));
            let one = self.uint(if float { 1f32.to_bits() } else { 1 });
            lanes[3] = self.select(self.t.uint, m.bound, one, zero)?;
        } else {
            let mut words = [zero; 4];
            for (component, word) in words.iter_mut().enumerate() {
                let step = self.uint(component as u32);
                let at = self.add_u(first, step)?;
                let within = self.less(at, m.words)?;
                let within = self.all(&[m.bound, inside, within])?;
                let value = self.read_word(&m, at, within)?;
                *word = self.select(self.t.uint, within, value, zero)?;
            }
            for (lane, value) in lanes.iter_mut().enumerate() {
                *value = words[((resource.swizzle() >> (2 * lane)) & 3) as usize];
            }
        }
        let value = self
            .b
            .composite_construct(self.t.uvec4, None, lanes)
            .map_err(|_| failure())?;
        let value = self.cast(self.t.vec4, value)?;
        if i.op != Opcode::TypedLoad {
            return Ok(value);
        }
        let lanes: Vec<u32> = (0..4)
            .map(|lane| (resource.swizzle() >> (2 * lane)) & 3)
            .collect();
        self.shuffle(self.t.vec4, value, value, &lanes)
    }

    /// `store_raw`, `store_structured` and typed stores: each component the
    /// destination's mask writes, where it is inside the buffer.
    pub(in crate::spirv) fn memory_store(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<(), Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let structured = i.op == Opcode::StructuredStore;
        let target = i.operands[0];
        if let Some(&texels) = self.dx.memory.texels.get(&(target.index() as u32)) {
            return self.texel_store(target.index() as u32, texels, source(1)?, source(2)?);
        }
        let m = self.memory(target)?;
        let element = self.unsigned_x(source(1)?)?;
        let offset = if structured {
            Some(self.unsigned_x(source(2)?)?)
        } else {
            None
        };
        if let Some(codec) = m.codec {
            return self.codec_store(&m, codec, element, source(2)?);
        }
        let value = self.cast(self.t.uvec4, source(if structured { 3 } else { 2 })?)?;
        let (first, inside) = self.first_word(&m, element, offset)?;
        let mask = if i.op == Opcode::TypedStore {
            1
        } else {
            target.mask()
        };
        for lane in (0..4).filter(|lane| mask & 1 << lane != 0) {
            let step = self.uint(lane);
            let at = self.add_u(first, step)?;
            let within = self.less(at, m.words)?;
            let within = self.all(&[m.bound, inside, within])?;
            let word = self.lane(self.t.uint, value, lane)?;
            self.when(within, |e| e.write_word(&m, at, word))?;
        }
        Ok(())
    }

    /// Where element `element` of a D3D12 typed buffer starts, as a word
    /// and a bit in it, its bytes, and whether all of them are inside.
    fn codec_element(
        &mut self,
        m: &Memory,
        codec: Codec,
        element: Word,
    ) -> Result<(Word, Word, Word, Word), Error> {
        let uint = self.t.uint;
        let bytes = self.element_bytes(codec.layout)?;
        let offset = self
            .b
            .i_mul(uint, None, element, codec.stride)
            .map_err(|_| failure())?;
        let end = self.add_u(offset, bytes)?;
        let four = self.uint(4);
        let room = self
            .b
            .i_mul(uint, None, m.words, four)
            .map_err(|_| failure())?;
        let fits = self
            .b
            .u_less_than_equal(self.t.boolean, None, end, room)
            .map_err(|_| failure())?;
        let counted = self.less(element, codec.elements)?;
        let valid = self.all(&[m.bound, counted, fits])?;
        let two = self.uint(2);
        let word = self
            .b
            .shift_right_logical(uint, None, offset, two)
            .map_err(|_| failure())?;
        let three = self.uint(3);
        let bit = self
            .b
            .bitwise_and(uint, None, offset, three)
            .map_err(|_| failure())?;
        let bit = self
            .b
            .shift_left_logical(uint, None, bit, three)
            .map_err(|_| failure())?;
        Ok((word, bit, bytes, valid))
    }

    /// An element of a D3D12 typed buffer, decoded; zero outside it.
    fn codec_load(&mut self, m: &Memory, codec: Codec, element: Word) -> Result<Word, Error> {
        let uint = self.t.uint;
        let (word, bit, bytes, valid) = self.codec_element(m, codec, element)?;
        let zero = self.uint(0);
        let mut words = [zero; 4];
        for (k, out) in words.iter_mut().enumerate() {
            let step = self.uint(k as u32);
            let at = self.add_u(word, step)?;
            let start = self.uint(4 * k as u32);
            let held = self.less(start, bytes)?;
            let within = self.all(&[valid, held])?;
            let value = self.read_word(m, at, within)?;
            *out = self.select(uint, within, value, zero)?;
        }
        // An element narrower than a word sits at its byte in it.
        words[0] = self
            .b
            .shift_right_logical(uint, None, words[0], bit)
            .map_err(|_| failure())?;
        let value = self.unpack(codec.layout, words)?;
        let nothing = self.vec4([0.; 4]);
        let valid = self.splat(self.t.bvec4, valid)?;
        self.select(self.t.vec4, valid, value, nothing)
    }

    /// Encodes and stores an element of a D3D12 typed buffer where it is
    /// inside it. Elements narrower than a word share theirs with their
    /// neighbours, so they take their bits with atomics.
    fn codec_store(
        &mut self,
        m: &Memory,
        codec: Codec,
        element: Word,
        value: Word,
    ) -> Result<(), Error> {
        let uint = self.t.uint;
        let (word, bit, bytes, valid) = self.codec_element(m, codec, element)?;
        let words = self.pack(codec.layout, value)?;
        let four = self.uint(4);
        let narrow = self.less(bytes, four)?;
        let whole = self
            .b
            .logical_not(self.t.boolean, None, narrow)
            .map_err(|_| failure())?;
        for (k, &value) in words.iter().enumerate() {
            let step = self.uint(k as u32);
            let at = self.add_u(word, step)?;
            let start = self.uint(4 * k as u32);
            let held = self.less(start, bytes)?;
            let within = self.all(&[valid, whole, held])?;
            self.when(within, |e| e.write_word(m, at, value))?;
        }
        let narrow = self.all(&[valid, narrow])?;
        self.when(narrow, |e| {
            let eight = e.uint(8);
            let width = e.b.i_mul(uint, None, bytes, eight).map_err(|_| failure())?;
            let thirty_two = e.uint(32);
            let unused =
                e.b.i_sub(uint, None, thirty_two, width)
                    .map_err(|_| failure())?;
            let all = e.uint(u32::MAX);
            let mask =
                e.b.shift_right_logical(uint, None, all, unused)
                    .map_err(|_| failure())?;
            let mask =
                e.b.shift_left_logical(uint, None, mask, bit)
                    .map_err(|_| failure())?;
            let bits =
                e.b.shift_left_logical(uint, None, words[0], bit)
                    .map_err(|_| failure())?;
            let bits =
                e.b.bitwise_and(uint, None, bits, mask)
                    .map_err(|_| failure())?;
            let kept = e.b.not(uint, None, mask).map_err(|_| failure())?;
            let pointer = e.word_pointer(m, word)?;
            e.atomic_word(Opcode::AtomicAnd, pointer, Scope::Device, kept, None)?;
            e.atomic_word(Opcode::AtomicOr, pointer, Scope::Device, bits, None)?;
            Ok(())
        })
    }

    /// The elements of a written typed buffer's view, and whether the
    /// device bound it.
    fn texel_count(
        &mut self,
        key: u32,
        (variable, ty, _): (Word, Word, Numeric),
    ) -> Result<(Word, Word), Error> {
        let view = self.load(ty, variable)?;
        let count = self
            .b
            .image_query_size(self.t.uint, None, view)
            .map_err(|_| failure())?;
        Ok((count, self.memory_bound(key)?))
    }

    /// A typed store to a buffer the stage only writes: all four lanes,
    /// which the view's format converts, where the element is inside it.
    fn texel_store(
        &mut self,
        key: u32,
        texels: (Word, Word, Numeric),
        address: Word,
        value: Word,
    ) -> Result<(), Error> {
        let (variable, ty, numeric) = texels;
        let element = self.unsigned_x(address)?;
        let (count, bound) = self.texel_count(key, texels)?;
        let inside = self.less(element, count)?;
        let valid = self.all(&[bound, inside])?;
        let value = match numeric {
            Numeric::Float => value,
            numeric => {
                let ty = self.texel_type(numeric);
                self.cast(ty, value)?
            }
        };
        self.when(valid, |e| {
            let view = e.load(ty, variable)?;
            e.b.image_write(view, element, value, None, [])
                .map_err(|_| failure())
        })
    }

    /// `bufinfo` of a buffer: its bytes when raw, otherwise its elements.
    pub(in crate::spirv) fn memory_info(&mut self, i: &Instruction) -> Result<Word, Error> {
        let key = i.operands[1].index() as u32;
        if let Some(&texels) = self.dx.memory.texels.get(&key) {
            let (count, bound) = self.texel_count(key, texels)?;
            let zero = self.uint(0);
            let count = self.select(self.t.uint, bound, count, zero)?;
            let count = self.splat(self.t.uvec4, count)?;
            return self.cast(self.t.vec4, count);
        }
        if self.indexed_buffer(i.operands[1]) {
            return self.indexed_info(i.operands[1]);
        }
        let m = self.memory(i.operands[1])?;
        let count = if let Some(codec) = m.codec {
            codec.elements
        } else if m.stride == 0 && !m.typed {
            let four = self.uint(4);
            self.b
                .i_mul(self.t.uint, None, m.words, four)
                .map_err(|_| failure())?
        } else {
            self.elements(&m)?
        };
        let zero = self.uint(0);
        let count = self.select(self.t.uint, m.bound, count, zero)?;
        let count = self.splat(self.t.uvec4, count)?;
        self.cast(self.t.vec4, count)
    }

    /// An atomic operation on a word of a buffer or of group-shared memory,
    /// relaxed as D3D's are; its result is the word it found, in every lane.
    pub(in crate::spirv) fn memory_atomic(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        use Opcode::*;
        if i.operands[1].kind() == 10 {
            return self.image_atomic(i, sources);
        }
        let source = |k: usize| sources[k].ok_or_else(failure);
        let m = self.memory(i.operands[1])?;
        let address = source(2)?;
        let element = self.unsigned_x(address)?;
        let offset = if m.stride != 0 && !m.typed {
            Some(self.unsigned_y(address)?)
        } else {
            None
        };
        let (word, inside) = self.first_word(&m, element, offset)?;
        let within = self.less(word, m.words)?;
        let within = self.all(&[m.bound, inside, within])?;
        let value = self.unsigned_x(source(3)?)?;
        let exchange = if i.op == AtomicCompareExchange {
            Some(self.unsigned_x(source(4)?)?)
        } else {
            None
        };
        let scope = if m.class == StorageClass::Workgroup {
            Scope::Workgroup
        } else {
            Scope::Device
        };
        let zero = self.uint(0);
        let found = self.private(self.t.uint, zero);
        self.when(within, |e| {
            let pointer = e.word_pointer(&m, word)?;
            let result = e.atomic_word(i.op, pointer, scope, value, exchange)?;
            e.store(found, result)
        })?;
        let found = self.load(self.t.uint, found)?;
        let found = self.splat(self.t.uvec4, found)?;
        self.cast(self.t.vec4, found)
    }

    /// D3D's atomic `op` on the word at `pointer`, relaxed: the word it
    /// found. A compare-exchange stores `exchange` where it finds `value`.
    pub(super) fn atomic_word(
        &mut self,
        op: Opcode,
        pointer: Word,
        scope: Scope,
        value: Word,
        exchange: Option<Word>,
    ) -> Result<Word, Error> {
        use Opcode::*;
        let (uint, scope, relaxed) = (self.t.uint, self.uint(scope as u32), self.uint(0));
        let b = &mut self.b;
        match op {
            AtomicAdd => b.atomic_i_add(uint, None, pointer, scope, relaxed, value),
            AtomicAnd => b.atomic_and(uint, None, pointer, scope, relaxed, value),
            AtomicOr => b.atomic_or(uint, None, pointer, scope, relaxed, value),
            AtomicXor => b.atomic_xor(uint, None, pointer, scope, relaxed, value),
            AtomicExchange => b.atomic_exchange(uint, None, pointer, scope, relaxed, value),
            AtomicIMin => b.atomic_s_min(uint, None, pointer, scope, relaxed, value),
            AtomicIMax => b.atomic_s_max(uint, None, pointer, scope, relaxed, value),
            AtomicUMin => b.atomic_u_min(uint, None, pointer, scope, relaxed, value),
            AtomicUMax => b.atomic_u_max(uint, None, pointer, scope, relaxed, value),
            AtomicCompareExchange => b.atomic_compare_exchange(
                uint,
                None,
                pointer,
                scope,
                relaxed,
                relaxed,
                exchange.ok_or_else(failure)?,
                value,
            ),
            _ => return Err(failure()),
        }
        .map_err(|_| failure())
    }

    /// `imm_atomic_alloc` and `imm_atomic_consume`: the counter's index
    /// before an increment, or after a decrement.
    pub(in crate::spirv) fn memory_counter(&mut self, i: &Instruction) -> Result<Word, Error> {
        let key = i.operands[1].index() as u32;
        let zero = self.uint(0);
        let (pointer, bound) = if self.root().is_some() {
            let (kind, id) = buffer_range(key);
            let Some(index) = self.table_index(kind, id, zero)? else {
                let none = self.float(0.);
                return self.splat(self.t.vec4, none);
            };
            self.heap_counter(index)?
        } else {
            let &counter = self.dx.memory.counters.get(&key).ok_or_else(failure)?;
            let member = self.int(0);
            let pointer =
                self.chain(self.t.uint, StorageClass::Uniform, counter, &[member, zero])?;
            (pointer, self.memory_bound(key)?)
        };
        let found = self.private(self.t.uint, zero);
        let allocate = i.op == Opcode::CounterAllocate;
        self.when(bound, |e| {
            let (uint, scope, relaxed, one) =
                (e.t.uint, e.uint(Scope::Device as u32), e.uint(0), e.uint(1));
            let result = if allocate {
                e.b.atomic_i_add(uint, None, pointer, scope, relaxed, one)
            } else {
                let old = e.b.atomic_i_sub(uint, None, pointer, scope, relaxed, one);
                old.and_then(|old| e.b.i_sub(uint, None, old, one))
            }
            .map_err(|_| failure())?;
            e.store(found, result)
        })?;
        let found = self.load(self.t.uint, found)?;
        let found = self.splat(self.t.uvec4, found)?;
        self.cast(self.t.vec4, found)
    }

    /// `sync`: a fence on the memory its flags name, and with the group
    /// flag a barrier all the group's threads reach.
    pub(in crate::spirv) fn memory_barrier(&mut self, i: &Instruction) -> Result<(), Error> {
        let mut semantics = spirv::MemorySemantics::empty();
        if i.token & 0x1000 != 0 {
            semantics |= spirv::MemorySemantics::WORKGROUP_MEMORY;
        }
        if i.token & 0x6000 != 0 {
            semantics |=
                spirv::MemorySemantics::UNIFORM_MEMORY | spirv::MemorySemantics::IMAGE_MEMORY;
        }
        if !semantics.is_empty() {
            semantics |= spirv::MemorySemantics::ACQUIRE_RELEASE;
        }
        let scope = if i.token & 0x4000 != 0 {
            Scope::Device
        } else {
            Scope::Workgroup
        };
        let (memory, semantics) = (self.uint(scope as u32), self.uint(semantics.bits()));
        if i.token & 0x800 != 0 {
            let group = self.uint(Scope::Workgroup as u32);
            self.b
                .control_barrier(group, memory, semantics)
                .map_err(|_| failure())
        } else {
            self.b
                .memory_barrier(memory, semantics)
                .map_err(|_| failure())
        }
    }

    /// `ConstantLoad`: the vector at a constant buffer's offset plus an
    /// index, zero past the bound range.
    pub(in crate::spirv) fn constant_load(
        &mut self,
        i: &Instruction,
        sources: &[Option<Word>; 5],
    ) -> Result<Word, Error> {
        let source = |k: usize| sources[k].ok_or_else(failure);
        let m = self.memory(i.operands[2])?;
        let index = self.unsigned_x(source(1)?)?;
        let offset = self.unsigned_x(source(3)?)?;
        let vector = self.add_u(index, offset)?;
        self.constant_row(&m, vector)
    }
}
