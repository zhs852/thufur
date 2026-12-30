//! D3D12 root-block binding. Guest heap bytes can change at any time, so
//! every read validates the descriptor and mismatches read as unbound; an
//! unmapped VA reads and discards the root block's own first words.
use super::resources::Image;
use super::{HEAP_SETS, ROOT_ADDRESS, STORAGE_VIEWS, VIEW_PARAM_BYTES};
use crate::bytecode::Error;
use crate::dx::root::{ELEMENT_BITS, RangeKind, Root, Source, resource_range};
use crate::reflection::ROOT_WORDS_OFFSET;
use crate::spirv::{Emitter, failure};
use rspirv::dr::Operand;
use rspirv::spirv::{self, Capability, Decoration, MemoryAccess, StorageClass, Word};
use std::collections::BTreeMap;
use thufur_driver_protocol::dx12::{DESCRIPTOR_BYTES, descriptor, view_class};

/// The root block's fields, as words from its start.
const WINDOWS: u32 = 2;
const VIEW_PARAMS: u32 = 6;
const SAMPLER_PARAMS: u32 = 10;
const HEAPS: u32 = 14;
const WINDOW_BITS: u32 = 18;
const WINDOW_COUNT: u32 = 19;
const VIEW_COUNT: u32 = 20;
const WORDS: u32 = ROOT_WORDS_OFFSET / 4;

pub(in crate::spirv) struct Heap {
    pub(super) ulong: Word,
    pub(super) words: Word,
    word: Word,
    push: Word,
    /// The view arrays, by image type and binding.
    arrays: BTreeMap<(Word, u32), Word>,
    mutable_views: bool,
    samplers: Option<Word>,
}

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub(super) kind: Word,
    pub(super) view: Word,
    pub(super) bytes: Word,
    pub(super) stride: Word,
    pub(super) va: Word,
}

impl Emitter<'_> {
    pub(super) fn root(&self) -> Option<&Root> {
        self.p.dx.as_ref().and_then(|b| b.root.as_ref())
    }

    pub(super) fn declare_heap(&mut self, mutable_views: bool) {
        for capability in [
            Capability::PhysicalStorageBufferAddresses,
            Capability::Int64,
            Capability::RuntimeDescriptorArray,
            Capability::SampledImageArrayNonUniformIndexing,
            Capability::StorageImageArrayNonUniformIndexing,
        ] {
            self.b.capability(capability);
        }
        self.b.extension("SPV_KHR_physical_storage_buffer");
        self.b.extension("SPV_EXT_descriptor_indexing");
        self.b.memory_model(
            spirv::AddressingModel::PhysicalStorageBuffer64,
            spirv::MemoryModel::GLSL450,
        );
        let ulong = self.b.type_int(64, 0);
        let words = self.b.type_runtime_array(self.t.uint);
        self.decorate(words, Decoration::ArrayStride, &[4]);
        let block = self.b.type_struct([words]);
        self.b
            .member_decorate(block, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        self.decorate(block, Decoration::Block, &[]);
        let pointer = self
            .b
            .type_pointer(None, StorageClass::PhysicalStorageBuffer, block);
        let word = self
            .b
            .type_pointer(None, StorageClass::PhysicalStorageBuffer, self.t.uint);
        let constants = self.b.type_struct([ulong]);
        self.b.member_decorate(
            constants,
            0,
            Decoration::Offset,
            [Operand::LiteralBit32(ROOT_ADDRESS)],
        );
        self.decorate(constants, Decoration::Block, &[]);
        let push = self.global(constants, StorageClass::PushConstant, None);
        self.dx.heap = Some(Heap {
            ulong,
            words: pointer,
            word,
            push,
            arrays: BTreeMap::new(),
            mutable_views,
            samplers: None,
        });
    }

    fn heap(&self) -> Result<&Heap, Error> {
        self.dx.heap.as_ref().ok_or_else(failure)
    }

    pub(super) fn ulong(&mut self, value: u64) -> Result<Word, Error> {
        let ty = self.heap()?.ulong;
        Ok(self.b.constant_bit64(ty, value))
    }

    fn root_address(&mut self) -> Result<Word, Error> {
        let (ulong, push) = (self.heap()?.ulong, self.heap()?.push);
        let member = self.int(0);
        let pointer = self.chain(ulong, StorageClass::PushConstant, push, &[member])?;
        self.load(ulong, pointer)
    }

    pub(super) fn word_at(&mut self, address: Word, index: Word) -> Result<Word, Error> {
        let pointer = self.word_pointer_at(address, index)?;
        self.b
            .load(
                self.t.uint,
                None,
                pointer,
                Some(MemoryAccess::ALIGNED),
                [Operand::LiteralBit32(4)],
            )
            .map_err(|_| failure())
    }

    pub(super) fn word_pointer_at(&mut self, address: Word, index: Word) -> Result<Word, Error> {
        let (words, word) = (self.heap()?.words, self.heap()?.word);
        let base = self
            .b
            .convert_u_to_ptr(words, None, address)
            .map_err(|_| failure())?;
        let member = self.int(0);
        self.b
            .access_chain(word, None, base, [member, index])
            .map_err(|_| failure())
    }

    pub(super) fn root_word(&mut self, index: Word) -> Result<Word, Error> {
        let root = self.root_address()?;
        self.word_at(root, index)
    }

    fn root_field(&mut self, word: u32) -> Result<Word, Error> {
        let index = self.uint(word);
        self.root_word(index)
    }

    pub(super) fn pair(&mut self, low: Word, high: Word) -> Result<Word, Error> {
        let ulong = self.heap()?.ulong;
        let low = self.b.u_convert(ulong, None, low).map_err(|_| failure())?;
        let high = self.b.u_convert(ulong, None, high).map_err(|_| failure())?;
        let shift = self.uint(32);
        let high = self
            .b
            .shift_left_logical(ulong, None, high, shift)
            .map_err(|_| failure())?;
        self.b
            .bitwise_or(ulong, None, low, high)
            .map_err(|_| failure())
    }

    fn root_ulong(&mut self, word: u32) -> Result<Word, Error> {
        let low = self.root_field(word)?;
        let high = self.root_field(word + 1)?;
        self.pair(low, high)
    }

    pub(super) fn root_va(&mut self, word: Word) -> Result<Word, Error> {
        let first = self.uint(WORDS);
        let at = self
            .b
            .i_add(self.t.uint, None, word, first)
            .map_err(|_| failure())?;
        let low = self.root_word(at)?;
        let one = self.uint(1);
        let next = self
            .b
            .i_add(self.t.uint, None, at, one)
            .map_err(|_| failure())?;
        let high = self.root_word(next)?;
        self.pair(low, high)
    }

    /// A VA's device address and whether it is mapped, with the bytes of
    /// its window from it on. An unmapped VA's address is the root block's.
    pub(super) fn translate(&mut self, va: Word) -> Result<(Word, Word, Word), Error> {
        let ulong = self.heap()?.ulong;
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let bits = self.root_field(WINDOW_BITS)?;
        let count = self.root_field(WINDOW_COUNT)?;
        let window = self
            .b
            .shift_right_logical(ulong, None, va, bits)
            .map_err(|_| failure())?;
        let limit = self
            .b
            .u_convert(ulong, None, count)
            .map_err(|_| failure())?;
        let inside = self
            .b
            .u_less_than(boolean, None, window, limit)
            .map_err(|_| failure())?;
        let window = self
            .b
            .u_convert(uint, None, window)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        let window = self.select(uint, inside, window, zero)?;
        let table = self.root_ulong(WINDOWS)?;
        let two = self.uint(2);
        let low = self
            .b
            .i_mul(uint, None, window, two)
            .map_err(|_| failure())?;
        let one = self.uint(1);
        let high = self.b.i_add(uint, None, low, one).map_err(|_| failure())?;
        let low = self.word_at(table, low)?;
        let high = self.word_at(table, high)?;
        let base = self.pair(low, high)?;
        let none = self.ulong(0)?;
        let made = self
            .b
            .i_not_equal(boolean, None, base, none)
            .map_err(|_| failure())?;
        let valid = self
            .b
            .logical_and(boolean, None, inside, made)
            .map_err(|_| failure())?;
        let size = self.ulong(1)?;
        let size = self
            .b
            .shift_left_logical(ulong, None, size, bits)
            .map_err(|_| failure())?;
        let ones = self.ulong(1)?;
        let mask = self
            .b
            .i_sub(ulong, None, size, ones)
            .map_err(|_| failure())?;
        let offset = self
            .b
            .bitwise_and(ulong, None, va, mask)
            .map_err(|_| failure())?;
        let address = self
            .b
            .i_add(ulong, None, base, offset)
            .map_err(|_| failure())?;
        let room = self
            .b
            .i_sub(ulong, None, size, offset)
            .map_err(|_| failure())?;
        let root = self.root_address()?;
        let address = self.select(ulong, valid, address, root)?;
        let room = self.select(ulong, valid, room, none)?;
        Ok((address, valid, room))
    }

    fn record_words<const N: usize>(&mut self, heap: u32, index: Word) -> Result<[Word; N], Error> {
        const { assert!(N <= DESCRIPTOR_BYTES as usize / 4) }
        let ulong = self.heap()?.ulong;
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let base = self.root_ulong(HEAPS + 2 * heap)?;
        let none = self.ulong(0)?;
        let present = self
            .b
            .i_not_equal(boolean, None, base, none)
            .map_err(|_| failure())?;
        let index = self
            .b
            .u_convert(ulong, None, index)
            .map_err(|_| failure())?;
        let bytes = self.ulong(u64::from(DESCRIPTOR_BYTES))?;
        let offset = self
            .b
            .i_mul(ulong, None, index, bytes)
            .map_err(|_| failure())?;
        let va = self
            .b
            .i_add(ulong, None, base, offset)
            .map_err(|_| failure())?;
        let (address, mapped, _) = self.translate(va)?;
        let valid = self
            .b
            .logical_and(boolean, None, present, mapped)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        let mut words = [zero; N];
        for (k, word) in words.iter_mut().enumerate() {
            let at = self.uint(k as u32);
            let value = self.word_at(address, at)?;
            *word = self.select(uint, valid, value, zero)?;
        }
        Ok(words)
    }

    pub(super) fn record(&mut self, heap: u32, index: Word) -> Result<Record, Error> {
        let [kind, view, bytes, stride, low, high] = self.record_words(heap, index)?;
        Ok(Record {
            kind,
            view,
            bytes,
            stride,
            va: self.pair(low, high)?,
        })
    }

    /// A structured UAV's counter has its own VA in the last two words.
    pub(super) fn heap_counter(&mut self, index: Word) -> Result<(Word, Word), Error> {
        let [kind, _, bytes, _, _, _, low, high] = self.record_words(0, index)?;
        let va = self.pair(low, high)?;
        let (address, mapped, _) = self.translate(va)?;
        let wanted = self.uint(descriptor::UAV_STRUCTURED);
        let structured = self
            .b
            .i_equal(self.t.boolean, None, kind, wanted)
            .map_err(|_| failure())?;
        let unaligned = self.bits_set(low, 3)?;
        let aligned = self
            .b
            .logical_not(self.t.boolean, None, unaligned)
            .map_err(|_| failure())?;
        let none = self.ulong(0)?;
        let present = self.less(none, va)?;
        let zero = self.uint(0);
        let data = self.less(zero, bytes)?;
        let bound = self.all(&[structured, data, present, aligned, mapped])?;
        Ok((self.word_pointer_at(address, zero)?, bound))
    }

    pub(super) fn table_index(
        &mut self,
        kind: RangeKind,
        id: u32,
        element: Word,
    ) -> Result<Option<Word>, Error> {
        let root = self.root().ok_or_else(failure)?;
        let (source, lower) = (root.source(kind, id), root.range(kind, id).lower);
        let uint = self.t.uint;
        Ok(match source {
            Some(Source::Table { word, offset }) => {
                let base = self.root_field(WORDS + word)?;
                let offset = self.uint(offset);
                let at = self
                    .b
                    .i_add(uint, None, base, offset)
                    .map_err(|_| failure())?;
                Some(
                    self.b
                        .i_add(uint, None, at, element)
                        .map_err(|_| failure())?,
                )
            }
            // A heap's register is its descriptor's number.
            Some(Source::Heap { .. }) => {
                let lower = self.uint(lower);
                Some(
                    self.b
                        .i_add(uint, None, lower, element)
                        .map_err(|_| failure())?,
                )
            }
            _ => None,
        })
    }

    fn in_table(&mut self, value: Word) -> Result<Word, Error> {
        let count = self.root_field(VIEW_COUNT)?;
        self.b
            .u_less_than(self.t.boolean, None, value, count)
            .map_err(|_| failure())
    }

    fn view_param(&mut self, view: Word, word: u32) -> Result<Word, Error> {
        let params = self.root_ulong(VIEW_PARAMS)?;
        let stride = self.uint(VIEW_PARAM_BYTES / 4);
        let at = self
            .b
            .i_mul(self.t.uint, None, view, stride)
            .map_err(|_| failure())?;
        let word = self.uint(word);
        let at = self
            .b
            .i_add(self.t.uint, None, at, word)
            .map_err(|_| failure())?;
        self.word_at(params, at)
    }

    /// Mutable bindings need distinct nulls for sampled and storage access.
    fn null_view(&mut self, storage: bool) -> Result<Word, Error> {
        let index = u32::from(storage && self.heap()?.mutable_views);
        Ok(self.uint(index))
    }

    fn first_view(&mut self) -> Result<Word, Error> {
        let index = 1 + u32::from(self.heap()?.mutable_views);
        Ok(self.uint(index))
    }

    /// The null descriptors have no parameter rows.
    pub(super) fn entry_param(
        &mut self,
        entry: Word,
        held: Word,
        word: u32,
    ) -> Result<Word, Error> {
        let (zero, first) = (self.uint(0), self.first_view()?);
        let view = self
            .b
            .i_sub(self.t.uint, None, entry, first)
            .map_err(|_| failure())?;
        let view = self.select(self.t.uint, held, view, zero)?;
        let value = self.view_param(view, word)?;
        self.select(self.t.uint, held, value, zero)
    }

    /// View parameters must match the descriptor even when a single layer is
    /// read as an array.
    pub(super) fn heap_view(
        &mut self,
        argument: usize,
        class: u32,
        storage: bool,
        element: Word,
    ) -> Result<(Word, Word), Error> {
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        let (kind, id) = resource_range(u32::from(bindings.resources[argument].index));
        let image = if kind == RangeKind::Uav {
            descriptor::UAV_IMAGE
        } else {
            descriptor::SRV_IMAGE
        };
        let Some(index) = self.table_index(kind, id, element)? else {
            return Ok((self.null_view(storage)?, self.uint(0)));
        };
        self.view_entry(image, index, class, storage)
    }

    /// Unpacks a dynamic index or plain range ID to its heap index; returns
    /// `u32::MAX` (past the heap) when omitted from the root signature.
    pub(super) fn packed_index(
        &mut self,
        raw: Word,
        kind: RangeKind,
        registers: bool,
    ) -> Result<Word, Error> {
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let root = self.root().ok_or_else(failure)?;
        let bindings = self.p.dx.as_ref().ok_or_else(failure)?;
        let ids: std::collections::BTreeSet<u32> = (root.ranges.keys())
            .filter(|(range, _)| *range == kind)
            .map(|&(_, id)| id)
            .chain(
                (bindings.resources.iter())
                    .filter(|r| registers && r.index < 128)
                    .map(|r| u32::from(r.index)),
            )
            .collect();
        let bits = self.uint(ELEMENT_BITS);
        let range = (self.b)
            .shift_right_logical(uint, None, raw, bits)
            .map_err(|_| failure())?;
        let zero = self.uint(0);
        let plain = (self.b)
            .i_equal(boolean, None, range, zero)
            .map_err(|_| failure())?;
        let mask = self.uint((1 << ELEMENT_BITS) - 1);
        let element = (self.b)
            .bitwise_and(uint, None, raw, mask)
            .map_err(|_| failure())?;
        let element = self.select(uint, plain, zero, element)?;
        let one = self.uint(1);
        let below = self
            .b
            .i_sub(uint, None, range, one)
            .map_err(|_| failure())?;
        let id = self.select(uint, plain, raw, below)?;
        let mut index = self.uint(u32::MAX);
        for named in ids {
            let Some(at) = self.table_index(kind, named, element)? else {
                continue;
            };
            let named = self.uint(named);
            let this = (self.b)
                .i_equal(boolean, None, id, named)
                .map_err(|_| failure())?;
            index = self.select(uint, this, at, index)?;
        }
        Ok(index)
    }

    pub(super) fn view_entry(
        &mut self,
        image: u32,
        index: Word,
        class: u32,
        storage: bool,
    ) -> Result<(Word, Word), Error> {
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let zero = self.uint(0);
        let r = self.record(0, index)?;
        let wanted = self.uint(image | class << descriptor::CLASS_SHIFT);
        let matches = self
            .b
            .i_equal(boolean, None, r.kind, wanted)
            .map_err(|_| failure())?;
        let required = 1 | if storage { 32 } else { 0 };
        // A mutable slot can be used only with its current descriptor type.
        let access = if self.heap()?.mutable_views { 32 } else { 0 };
        let mask = self.uint(required | access | 15 << 8);
        let mut shape = self.uint(required | (class & 15) << 8);
        let accepted = if let Some((single, offset)) = view_class::single(class) {
            let wanted = self.uint(image | single << descriptor::CLASS_SHIFT);
            let layer = self
                .b
                .i_equal(boolean, None, r.kind, wanted)
                .map_err(|_| failure())?;
            if offset != 0 {
                let plain = if class & 15 == view_class::ARRAY {
                    view_class::PLANE
                } else {
                    view_class::MULTISAMPLE
                };
                let first = self.uint(required | plain << 8);
                shape = self.select(uint, layer, first, shape)?;
            }
            self.b
                .logical_or(boolean, None, matches, layer)
                .map_err(|_| failure())?
        } else {
            matches
        };
        let listed = self.in_table(r.view)?;
        let view = self.select(uint, listed, r.view, zero)?;
        let flags = self.view_param(view, 0)?;
        let held = self
            .b
            .bitwise_and(uint, None, flags, mask)
            .map_err(|_| failure())?;
        let held = self
            .b
            .i_equal(boolean, None, held, shape)
            .map_err(|_| failure())?;
        let bound = self.all(&[accepted, listed, held])?;
        let first = self.first_view()?;
        let null = self.null_view(storage)?;
        let entry = self.add_u(view, first)?;
        let entry = self.select(uint, bound, entry, null)?;
        Ok((entry, self.select(uint, bound, flags, zero)?))
    }

    pub(super) fn heap_array(&mut self, ty: Word, storage: bool) -> Result<Word, Error> {
        let (set, binding) = if storage && !self.heap()?.mutable_views {
            (HEAP_SETS[1], STORAGE_VIEWS)
        } else {
            (HEAP_SETS[0], 0)
        };
        if let Some(&array) = self.heap()?.arrays.get(&(ty, binding)) {
            return Ok(array);
        }
        let runtime = self.b.type_runtime_array(ty);
        let variable = self.global(runtime, StorageClass::UniformConstant, None);
        self.decorate(variable, Decoration::DescriptorSet, &[set]);
        self.decorate(variable, Decoration::Binding, &[binding]);
        self.dx
            .heap
            .as_mut()
            .ok_or_else(failure)?
            .arrays
            .insert((ty, binding), variable);
        Ok(variable)
    }

    /// Bit 6 says a UAV has an R64_UINT alias in the storage array's second half.
    pub(super) fn wide_view(&mut self, image: Image) -> Result<(Word, Word), Error> {
        self.b.capability(Capability::Int64ImageEXT);
        self.b.extension("SPV_EXT_shader_image_int64");
        let shape = image.shape;
        let ulong = self.heap()?.ulong;
        let ty = self.b.type_image(
            ulong,
            shape.dim(),
            0,
            u32::from(shape.arrayed(true)),
            0,
            2,
            spirv::ImageFormat::R64ui,
            None,
        );
        let held = self.bits_set(image.flags.ok_or_else(failure)?, 64)?;
        let capacity = self.root_field(VIEW_COUNT)?;
        let alias = self.add_u(image.entry.ok_or_else(failure)?, capacity)?;
        let zero = self.uint(0);
        let slot = self.select(self.t.uint, held, alias, zero)?;
        let array = self.heap_array(ty, true)?;
        let pointer = self.heap_entry(array, ty, slot)?;
        Ok((pointer, held))
    }

    pub(super) fn heap_entry(&mut self, array: Word, ty: Word, view: Word) -> Result<Word, Error> {
        self.decorate(view, Decoration::NonUniform, &[]);
        let pointer = self.chain(ty, StorageClass::UniformConstant, array, &[view])?;
        self.decorate(pointer, Decoration::NonUniform, &[]);
        Ok(pointer)
    }

    /// Returns `(entry, params_word_6)` (bit 28: unnormalized coords); entry 0
    /// when omitted from the root signature.
    pub(super) fn heap_sampler(&mut self, slot: u32, element: Word) -> Result<(Word, Word), Error> {
        let (uint, boolean) = (self.t.uint, self.t.boolean);
        let root = self.root().ok_or_else(failure)?;
        let source = root.source(RangeKind::Sampler, slot);
        let zero = self.uint(0);
        let index = match source {
            // A static sampler is a range of one.
            Some(Source::Static { index }) => {
                let first = (self.b)
                    .i_equal(boolean, None, element, zero)
                    .map_err(|_| failure())?;
                let index = self.uint(index);
                self.select(uint, first, index, zero)?
            }
            _ => match self.table_index(RangeKind::Sampler, slot, element)? {
                Some(index) => {
                    let r = self.record(1, index)?;
                    let wanted = self.uint(descriptor::SAMPLER);
                    let kind = self
                        .b
                        .i_equal(boolean, None, r.kind, wanted)
                        .map_err(|_| failure())?;
                    let table = self.uint(4096);
                    let inside = self
                        .b
                        .u_less_than(boolean, None, r.view, table)
                        .map_err(|_| failure())?;
                    let valid = self.all(&[kind, inside])?;
                    self.select(uint, valid, r.view, zero)?
                }
                None => zero,
            },
        };
        let array = match self.heap()?.samplers {
            Some(array) => array,
            None => {
                let ty = self.b.type_sampler();
                let runtime = self.b.type_runtime_array(ty);
                let variable = self.global(runtime, StorageClass::UniformConstant, None);
                self.decorate(variable, Decoration::DescriptorSet, &[HEAP_SETS[1]]);
                self.decorate(variable, Decoration::Binding, &[0]);
                self.dx.heap.as_mut().ok_or_else(failure)?.samplers = Some(variable);
                variable
            }
        };
        let ty = self.b.type_sampler();
        let pointer = self.heap_entry(array, ty, index)?;
        let sampler = self.load(ty, pointer)?;
        let params = self.root_ulong(SAMPLER_PARAMS)?;
        let sixteen = self.uint(16);
        let at = self
            .b
            .i_mul(uint, None, index, sixteen)
            .map_err(|_| failure())?;
        let six = self.uint(6);
        let at = self.b.i_add(uint, None, at, six).map_err(|_| failure())?;
        let shadow = self.word_at(params, at)?;
        Ok((sampler, shadow))
    }

    pub(super) fn root_constants(&mut self, word: u32) -> Result<Word, Error> {
        let root = self.root_address()?;
        let offset = self.ulong(u64::from(ROOT_WORDS_OFFSET + 4 * word))?;
        let ulong = self.heap()?.ulong;
        self.b
            .i_add(ulong, None, root, offset)
            .map_err(|_| failure())
    }
}
