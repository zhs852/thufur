//! D3D12 binding: a root layout appended to the tokens, and SM5.1's resource
//! ranges rewritten to the SM5.0 forms the parser reads, with each register
//! then resolved through the layout.
use crate::bytecode::{CONSTANT_STORAGE_BASE, DX_SRVS, Error, ErrorKind};
use std::collections::BTreeMap;

use thufur_driver_protocol::dx12::{
    ROOT_LAYOUT_MAGIC as ROOT_MAGIC, ROOT_WORDS, SAMPLER_TABLE, VIEW_WORDS, source,
};

const ENTRY_WORDS: usize = 7;
/// The words a root block holds for the shader.
pub(crate) const ROOT_BLOCK_WORDS: u32 = (ROOT_WORDS + VIEW_WORDS) as u32;
/// The operand kinds of resource ranges.
const SAMPLER: u32 = 6;
const RESOURCE: u32 = 7;
const CONSTANT_BUFFER: u32 = 8;
const UAV: u32 = 30;
/// An element of a range array is `(range + 1) << ELEMENT_BITS | element` in
/// the operand's index, which holds a whole heap of a million descriptors; a
/// smaller index is a one-register range's ID.
pub const ELEMENT_BITS: u32 = 24;
/// Range IDs of constant buffers, and of UAVs, a shader may use: those it
/// declares count up from zero, and a constant element of a constant buffer
/// or UAV array takes one down from the top as its own one-register range.
pub const RANGE_IDS: u32 = 64;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u32)]
pub enum RangeKind {
    Cbv,
    Srv,
    Uav,
    Sampler,
}

impl RangeKind {
    fn from_abi(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Cbv),
            1 => Some(Self::Srv),
            2 => Some(Self::Uav),
            3 => Some(Self::Sampler),
            _ => None,
        }
    }

    fn of_operand(kind: u32) -> Option<Self> {
        match kind {
            SAMPLER => Some(Self::Sampler),
            RESOURCE => Some(Self::Srv),
            CONSTANT_BUFFER => Some(Self::Cbv),
            UAV => Some(Self::Uav),
            _ => None,
        }
    }
}

/// The range kind and ID a texture argument's register belongs to.
pub(crate) fn resource_range(index: u32) -> (RangeKind, u32) {
    if index < DX_SRVS {
        (RangeKind::Srv, index)
    } else {
        (RangeKind::Uav, index - DX_SRVS)
    }
}

/// The range kind and ID of a buffer's key.
pub(crate) fn buffer_range(key: u32) -> (RangeKind, u32) {
    if key < CONSTANT_STORAGE_BASE {
        resource_range(key)
    } else {
        (RangeKind::Cbv, key - CONSTANT_STORAGE_BASE)
    }
}

/// Where a root parameter's range of registers finds its descriptors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    /// A descriptor table: the heap offset in this root word, plus `offset`.
    Table { word: u32, offset: u32 },
    /// A root descriptor: a VA in these two root words.
    Descriptor { word: u32 },
    /// Root constants, read as a constant buffer from these root words.
    Constants { word: u32 },
    /// A static sampler at this index of the sampler table.
    Static { index: u32 },
    /// A descriptor heap from its first descriptor: 0 resources, 1 samplers.
    Heap { heap: u32 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    pub kind: RangeKind,
    pub space: u32,
    pub lower: u32,
    pub upper: u32,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Range {
    pub space: u32,
    pub lower: u32,
    pub upper: u32,
}

pub type Ranges = BTreeMap<(RangeKind, u32), Range>;

/// What a shader bound through a root signature resolves to.
#[derive(Clone, Debug, Default)]
pub struct Root {
    pub entries: Vec<Entry>,
    pub ranges: Ranges,
}

impl Root {
    /// The layout in `tail`, the words after the tokens and any signature.
    pub fn decode(tail: &[u32]) -> Option<Self> {
        let (&[magic, count], entries) = tail.split_first_chunk::<2>()?;
        if magic != ROOT_MAGIC || entries.len() != count as usize * ENTRY_WORDS {
            return None;
        }
        let entries = entries
            .as_chunks::<ENTRY_WORDS>()
            .0
            .iter()
            .map(|e| {
                let limit = match e[4] {
                    source::DESCRIPTOR => ROOT_BLOCK_WORDS - 1,
                    source::STATIC => SAMPLER_TABLE,
                    _ => ROOT_BLOCK_WORDS,
                };
                if e[5] >= limit {
                    return None;
                }
                let source = match e[4] {
                    source::TABLE => Source::Table {
                        word: e[5],
                        offset: e[6],
                    },
                    source::DESCRIPTOR => Source::Descriptor { word: e[5] },
                    source::CONSTANTS => Source::Constants { word: e[5] },
                    source::STATIC => Source::Static { index: e[5] },
                    // Registers number the heap's descriptors from zero.
                    source::HEAP if e[2] == 0 && e[5] == u32::from(e[0] == 3) && e[6] == 0 => {
                        Source::Heap { heap: e[5] }
                    }
                    _ => return None,
                };
                Some(Entry {
                    kind: RangeKind::from_abi(e[0])?,
                    space: e[1],
                    lower: e[2],
                    upper: e[3],
                    source,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            entries,
            ranges: BTreeMap::new(),
        })
    }

    /// Where a register's descriptor is, with the table offset moved to it.
    pub fn source(&self, kind: RangeKind, id: u32) -> Option<Source> {
        let range = self.range(kind, id);
        let entry = self.entries.iter().find(|e| {
            e.kind == kind
                && e.space == range.space
                && e.lower <= range.lower
                && range.lower <= e.upper
        })?;
        Some(match entry.source {
            Source::Table { word, offset } => Source::Table {
                word,
                offset: offset.checked_add(range.lower - entry.lower)?,
            },
            source => source,
        })
    }

    /// A declared range; an SM5.0 register is its own one-element range in
    /// space 0.
    pub fn range(&self, kind: RangeKind, id: u32) -> Range {
        self.ranges.get(&(kind, id)).copied().unwrap_or(Range {
            space: 0,
            lower: id,
            upper: id,
        })
    }
}

struct Rewriter<'a> {
    words: &'a [u32],
    at: usize,
    out: Vec<u32>,
    ranges: Ranges,
    /// Each constant buffer and UAV array's declaration: its words in `out`,
    /// and where its ID is.
    arrays: BTreeMap<(RangeKind, u32), (std::ops::Range<usize>, usize)>,
    /// The range ID each constant element of such an array takes.
    elements: BTreeMap<(RangeKind, u32, u32), u32>,
}

fn framing() -> Error {
    Error {
        offset: 0,
        kind: ErrorKind::Framing,
    }
}

fn domain(at: usize) -> Error {
    Error {
        offset: at * 4,
        kind: ErrorKind::Domain,
    }
}

impl Rewriter<'_> {
    fn next(&mut self) -> Result<u32, Error> {
        let word = *self.words.get(self.at).ok_or_else(framing)?;
        self.at += 1;
        Ok(word)
    }

    fn copy(&mut self) -> Result<u32, Error> {
        let word = self.next()?;
        self.out.push(word);
        Ok(word)
    }

    fn copy_index(&mut self, representation: u32) -> Result<(), Error> {
        match representation {
            0 => {
                self.copy()?;
            }
            1 => {
                self.copy()?;
                self.copy()?;
            }
            2 => self.copy_operand()?,
            3 => {
                self.copy()?;
                self.copy_operand()?;
            }
            4 => {
                self.copy()?;
                self.copy()?;
                self.copy_operand()?;
            }
            _ => return Err(domain(self.at)),
        }
        Ok(())
    }

    /// Reads an index that a range operand holds: its immediate part, and the
    /// words of a relative operand, rewritten.
    fn read_index(&mut self, representation: u32) -> Result<(u32, Option<Vec<u32>>), Error> {
        let immediate = if matches!(representation, 0 | 3) {
            self.next()?
        } else if representation == 2 {
            0
        } else {
            return Err(domain(self.at));
        };
        let relative = if representation >= 2 {
            let start = self.out.len();
            self.copy_operand()?;
            Some(self.out.split_off(start))
        } else {
            None
        };
        Ok((immediate, relative))
    }

    fn copy_operand(&mut self) -> Result<(), Error> {
        let at = self.at;
        let token = self.next()?;
        let kind = (token >> 12) & 255;
        let dimensions = (token >> 20) & 3;
        let extension = token >> 31 != 0;
        let extended = if extension {
            // Divergent indices read correctly, so NonUniformResourceIndex
            // needs nothing.
            Some(self.next()? & !(1 << 17))
        } else {
            None
        };
        if kind == 4 || kind == 5 {
            // Immediates hold one or four words, or two or eight.
            let words = match token & 3 {
                1 => 1,
                2 => 4,
                _ => return Err(domain(at)),
            } * if kind == 5 { 2 } else { 1 };
            self.out.push(token);
            self.out.extend(extended);
            for _ in 0..words {
                self.copy()?;
            }
            return Ok(());
        }
        let Some(range) = RangeKind::of_operand(kind).filter(|_| dimensions >= 2) else {
            self.out.push(token);
            self.out.extend(extended);
            for dimension in 0..dimensions {
                self.copy_index((token >> (22 + dimension * 3)) & 7)?;
            }
            return Ok(());
        };
        // [ID, register] or, for constant buffers, [ID, register, vector].
        if (token >> 22) & 7 != 0 {
            return Err(domain(at));
        }
        let id = self.next()?;
        let declared = *self.ranges.get(&(range, id)).ok_or_else(|| domain(at))?;
        let (register, relative) = self.read_index((token >> 25) & 7)?;
        let element = register.wrapping_sub(declared.lower);
        let single = declared.lower == declared.upper;
        let vector = (range == RangeKind::Cbv).then_some((token >> 28) & 7);
        // A constant element of a constant buffer or UAV array is a range of
        // its own.
        let own = if !single && relative.is_none() && self.arrays.contains_key(&(range, id)) {
            if element > declared.upper - declared.lower {
                return Err(domain(at));
            }
            Some(self.element(range, id, element, declared, at)?)
        } else {
            None
        };
        let id = own.unwrap_or(id);
        if relative.is_none() && (single || own.is_some()) {
            // One register: the ID stands for it, as in SM5.0.
            let index_bits = vector.map_or(0, |v| v << 25);
            self.out
                .push(token & 0x800f_ffff | (dimensions - 1) << 20 | index_bits);
            self.out.extend(extended);
            self.out.push(id);
        } else {
            if id + 1 >= 1 << (32 - ELEMENT_BITS)
                || element >= 1 << ELEMENT_BITS && relative.is_none()
            {
                return Err(domain(at));
            }
            let packed = (id + 1) << ELEMENT_BITS | element & ((1 << ELEMENT_BITS) - 1);
            let representation = if relative.is_some() { 3 } else { 0 };
            let index_bits = representation << 22 | vector.map_or(0, |v| v << 25);
            self.out
                .push(token & 0x800f_ffff | (dimensions - 1) << 20 | index_bits);
            self.out.extend(extended);
            self.out.push(packed);
            self.out.extend(relative.into_iter().flatten());
        }
        if let Some(vector) = vector {
            self.copy_index(vector)?;
        }
        Ok(())
    }

    /// The range ID a constant element of an array takes, declared at the end
    /// as a copy of the array's declaration.
    fn element(
        &mut self,
        range: RangeKind,
        id: u32,
        element: u32,
        declared: Range,
        at: usize,
    ) -> Result<u32, Error> {
        if let Some(&taken) = self.elements.get(&(range, id, element)) {
            return Ok(taken);
        }
        let used = self.elements.keys().filter(|k| k.0 == range).count() as u32;
        let taken = RANGE_IDS
            .checked_sub(used + 1)
            .filter(|taken| !self.ranges.contains_key(&(range, *taken)))
            .ok_or_else(|| domain(at))?;
        let register = declared.lower + element;
        self.ranges.insert(
            (range, taken),
            Range {
                space: declared.space,
                lower: register,
                upper: register,
            },
        );
        self.elements.insert((range, id, element), taken);
        Ok(taken)
    }

    /// A range declaration: `[ID, lower, upper]`, what the opcode adds, and a
    /// space, as `[ID]` or, for a constant buffer, `[ID, size]`.
    fn declaration(&mut self, opcode: u32, opening: usize, end: usize) -> Result<(), Error> {
        let at = self.at;
        let token = self.next()?;
        let kind = (token >> 12) & 255;
        let range = RangeKind::of_operand(kind).ok_or_else(|| domain(at))?;
        if token >> 31 != 0 || token & 0x7ff0_0000 != 3 << 20 {
            return Err(domain(at));
        }
        let (id, lower, upper) = (self.next()?, self.next()?, self.next()?);
        // A constant buffer adds its size.
        let extras = end
            .checked_sub(self.at + 1)
            .filter(|&extras| opcode != 89 || extras > 0)
            .ok_or_else(framing)?;
        if id >= 128 && range != RangeKind::Cbv
            || id >= RANGE_IDS && range == RangeKind::Cbv
            || lower > upper
        {
            return Err(domain(at));
        }
        let mut tail = Vec::with_capacity(extras);
        for _ in 0..extras {
            tail.push(self.next()?);
        }
        let space = self.next()?;
        self.ranges.insert(
            (range, id),
            Range {
                space,
                lower,
                upper,
            },
        );
        let size = (opcode == 89).then(|| tail.remove(0));
        // Only SM5.1 swizzles these declarations, which select no components.
        let swizzle = if matches!(opcode, 156 | 157 | 158 | 161 | 162) {
            0
        } else {
            0xfff
        };
        self.out
            .push(token & (0x800f_f000 | swizzle) | if size.is_some() { 2 } else { 1 } << 20);
        let id_at = self.out.len();
        self.out.push(id);
        self.out.extend(size);
        self.out.extend(tail);
        let length = (self.out.len() - opening) as u32;
        self.out[opening] = self.out[opening] & !(0x7f << 24) | length << 24;
        if lower != upper && matches!(range, RangeKind::Cbv | RangeKind::Uav) {
            self.arrays
                .insert((range, id), (opening..self.out.len(), id_at));
        }
        Ok(())
    }
}

/// SM5.1 tokens as SM5.0 ones, and the ranges they declare.
pub fn lower_sm51(words: &[u32]) -> Result<(Vec<u32>, Ranges), Error> {
    let length = *words.get(1).ok_or_else(framing)? as usize;
    let mut r = Rewriter {
        words: words.get(..length).ok_or_else(framing)?,
        at: 2,
        out: vec![words[0] & !0xff | 0x50, 0],
        ranges: BTreeMap::new(),
        arrays: BTreeMap::new(),
        elements: BTreeMap::new(),
    };
    while r.at < length {
        let token = r.words[r.at];
        let opcode = token & 0x7ff;
        let start = r.at;
        // Custom data, such as an immediate buffer, counts its own length.
        let words_long = if opcode == 53 {
            *r.words.get(r.at + 1).ok_or_else(framing)? as usize
        } else {
            ((token >> 24) & 0x7f) as usize
        };
        let end = start + words_long;
        if words_long == 0 || end > length {
            return Err(framing());
        }
        if matches!(opcode, 88 | 89 | 90 | 156 | 157 | 158 | 161 | 162) {
            let opening = r.out.len();
            r.copy()?;
            let mut more = token >> 31 != 0;
            while more {
                more = r.copy()? >> 31 != 0;
            }
            r.declaration(opcode, opening, end)?;
        } else if opcode == 53 || is_declaration(opcode) {
            for _ in start..end {
                r.copy()?;
            }
        } else {
            let opening = r.out.len();
            r.copy()?;
            let mut more = token >> 31 != 0;
            while more {
                more = r.copy()? >> 31 != 0;
            }
            while r.at < end {
                r.copy_operand()?;
            }
            let long = (r.out.len() - opening) as u32;
            r.out[opening] = r.out[opening] & !(0x7f << 24) | long << 24;
        }
        if r.at != end {
            return Err(domain(start));
        }
    }
    // Each element's declaration follows its array's, under its own ID.
    let mut copies: Vec<(usize, Vec<u32>)> = r
        .elements
        .iter()
        .map(|(&(kind, id, _), &taken)| {
            let (words, id_at) = r.arrays[&(kind, id)].clone();
            let mut copy = r.out[words.clone()].to_vec();
            copy[id_at - words.start] = taken;
            (words.end, copy)
        })
        .collect();
    copies.sort_by_key(|(end, _)| std::cmp::Reverse(*end));
    for (end, copy) in copies {
        r.out.splice(end..end, copy);
    }
    r.out[1] = r.out.len() as u32;
    Ok((r.out, r.ranges))
}

/// Whether an opcode only declares, leaving no range operands to rewrite.
fn is_declaration(opcode: u32) -> bool {
    matches!(opcode, 91..=107 | 143..=155 | 159 | 160 | 206)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bytecode::ErrorKind, metal::translate};

    /// An operand token: `dimensions` immediate indices of `kind`, swizzled.
    fn operand(kind: u32, dimensions: u32, components: u32) -> u32 {
        components | kind << 12 | dimensions << 20
    }

    fn instruction(opcode: u32, rest: &[u32]) -> Vec<u32> {
        let mut words = vec![opcode | (rest.len() as u32 + 1) << 24];
        words.extend_from_slice(rest);
        words
    }

    /// A device-scope barrier in a root-bound compute shader is a fence of
    /// Metal 3.2's, whose library compiles for that version.
    #[test]
    fn device_barriers_ask_for_coherent_memory() {
        let mut code = vec![0x00050051, 0];
        code.extend(instruction(155, &[1, 1, 1]));
        code.push(190 | 1 << 24 | 0x4800);
        code.extend(instruction(62, &[]));
        code[1] = code.len() as u32;
        code.extend([ROOT_MAGIC, 1, 0, 0, 0, u32::MAX, source::TABLE, 4, 5]);
        let (msl, info) = translate(&bytes(&code), 5).unwrap();
        assert_eq!((info.root_bound, info.coherent_memory), (1, 1), "{msl}");
        assert!(msl.contains("thread_scope_device"), "{msl}");
    }

    /// `mov o0, CB0[1][0]`, then `ld` of `T0[register]` over it, in SM5.1;
    /// `T0[r0.x]` when `register` is `u32::MAX`.
    fn program(register: Option<u32>) -> Vec<u32> {
        let relative = register == Some(u32::MAX);
        const XYZW: u32 = 2 | 1 << 2 | 0xe4 << 4;
        const MASK: u32 = 2 | 15 << 4;
        let mut code = vec![0x51];
        code.push(0);
        // dcl_constantbuffer CB0[1:1][1], space=0
        code.extend(instruction(89, &[operand(8, 3, XYZW), 0, 1, 1, 1, 0]));
        // dcl_resource_texture2d T0[3:8], space=2; [3:3] for a single register
        let upper = if register.is_some() { 8 } else { 3 };
        let mut resource = instruction(88, &[operand(7, 3, XYZW), 0, 3, upper, 0x5555, 2]);
        resource[0] |= 3 << 11;
        code.extend(resource);
        // dcl_output o0.xyzw
        code.extend(instruction(101, &[operand(2, 1, MASK), 0]));
        // dcl_temps 1
        code.extend(instruction(104, &[1]));
        // mov o0.xyzw, CB0[1][0].xyzw
        code.extend(instruction(
            54,
            &[operand(2, 1, MASK), 0, operand(8, 3, XYZW), 0, 1, 0],
        ));
        // ld o0.xyzw, l(0, 0, 0, 0), T0[register].xyzw
        let immediate = 2 | 4 << 12;
        let mut load = vec![
            // The resource's shape and returns, which FXC always gives.
            2 | 3 << 6 | 1 << 31,
            3 | 0x5555 << 6,
            operand(2, 1, MASK),
            0,
            immediate,
            0,
            0,
            0,
            0,
        ];
        if relative {
            // T0[r0.x + 0]: the register holds the absolute register number.
            load.extend([operand(7, 2, XYZW) | 3 << 25, 0, 0, 2 | 2 << 2 | 1 << 20, 0]);
        } else {
            load.extend([operand(7, 2, XYZW), 0, register.unwrap_or(3)]);
        }
        code.extend(instruction(45 | 1 << 31, &load));
        code.extend(instruction(62, &[]));
        code[1] = code.len() as u32;
        code
    }

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A root signature: a CBV in root words 2 and 3, and a table in word 4
    /// holding space 2's t3 onwards at offset 5.
    fn layout() -> Vec<u32> {
        vec![
            ROOT_MAGIC,
            2,
            0,
            0,
            1,
            1,
            source::DESCRIPTOR,
            2,
            0,
            1,
            2,
            3,
            u32::MAX,
            source::TABLE,
            4,
            5,
        ]
    }

    /// SM5.1's register ranges lower to SM5.0 forms, which translate only
    /// with a root layout and then read through it, a constant element of
    /// an array as an indexed register.
    #[test]
    fn sm51_registers_lower_and_resolve_through_the_root_layout() {
        let (lowered, ranges) = lower_sm51(&program(None)).unwrap();
        assert_eq!(lowered[0] & 255, 0x50);
        assert_eq!(lowered[1] as usize, lowered.len());
        assert_eq!(
            ranges[&(RangeKind::Srv, 0)],
            Range {
                space: 2,
                lower: 3,
                upper: 3
            }
        );
        assert_eq!(
            ranges[&(RangeKind::Cbv, 0)],
            Range {
                space: 0,
                lower: 1,
                upper: 1
            }
        );
        let error = translate(&bytes(&program(None)), 1).err().unwrap();
        assert_eq!(error.kind, ErrorKind::Version);
        // CB0's declaration without its size, then without its space.
        for length in [6, 5] {
            let mut words = program(None);
            words[2] = words[2] & !(0x7f << 24) | length << 24;
            assert!(lower_sm51(&words).is_err(), "{length}");
        }
        let mut words = program(None);
        words.extend(layout());
        let (source, _) = translate(&bytes(&words), 1).unwrap();
        // The table's offset plus the register's distance into its range.
        assert!(source.contains("words[4] + 5u + 0u"), "{source}");
        assert!(source.contains("root_va(2u)"), "{source}");
        assert!(source.contains("thufur_dx.t0()"), "{source}");
        let mut words = program(Some(5));
        words.extend(layout());
        let (source, _) = translate(&bytes(&words), 1).unwrap();
        assert!(source.contains("indexed"), "{source}");
        // A register selecting the element holds its register, from 3: the
        // element wraps in its 24 bits instead of carrying into range 0's ID.
        let mut words = program(Some(u32::MAX));
        words.extend(layout());
        let (source, _) = translate(&bytes(&words), 1).unwrap();
        let add = source.find("uint4(16777213u,").expect(&source);
        let mask = source[add..].find("uint4(16777215u,").expect(&source);
        assert!(
            source[add + mask..].contains("uint4(16777216u,"),
            "{source}"
        );
    }

    #[test]
    fn root_sources_stay_inside_the_root_block_and_sampler_table() {
        for (kind, last) in [
            (source::TABLE, 67),
            (source::DESCRIPTOR, 66),
            (source::CONSTANTS, 67),
            (source::STATIC, 4095),
        ] {
            let decode = |word| Root::decode(&[ROOT_MAGIC, 1, 0, 0, 0, 0, kind, word, 0]);
            assert!(decode(last).is_some(), "{kind}");
            assert!(decode(last + 1).is_none(), "{kind}");
        }
    }
}
