use crate::{Error, Result};
use std::{collections::HashMap, rc::Rc};

const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
const BLOCKINFO: u32 = 0;
const SETBID: u64 = 1;

#[derive(Clone, Debug)]
enum Op {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    Array,
    Char6,
    Blob,
}

type Abbrev = Rc<Vec<Op>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub code: u32,
    pub ops: Vec<u64>,
}

#[derive(Clone, Debug)]
pub enum Item {
    Record(Record),
    Block(Block),
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub id: u32,
    pub items: Vec<Item>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    bit: usize,
    info: HashMap<u32, Vec<Abbrev>>,
}

const MAX_DEPTH: u32 = 16;

impl Reader<'_> {
    fn fixed(&mut self, width: u32) -> Result<u64> {
        if width > 64 {
            return Err(Error::Malformed("field width"));
        }
        let mut value = 0u64;
        for n in 0..width {
            let byte = *self
                .bytes
                .get(self.bit / 8)
                .ok_or(Error::Malformed("bitstream ends early"))?;
            value |= u64::from(byte >> (self.bit % 8) & 1) << n;
            self.bit += 1;
        }
        Ok(value)
    }

    fn vbr(&mut self, width: u32) -> Result<u64> {
        if !(2..=32).contains(&width) {
            return Err(Error::Malformed("vbr width"));
        }
        let high = 1u64 << (width - 1);
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let piece = self.fixed(width)?;
            if shift >= 64 {
                return Err(Error::Malformed("vbr too long"));
            }
            value |= (piece & (high - 1)) << shift;
            if piece & high == 0 {
                return Ok(value);
            }
            shift += width - 1;
        }
    }

    fn align32(&mut self) {
        self.bit = self.bit.next_multiple_of(32);
    }

    fn define(&mut self) -> Result<Abbrev> {
        let count = self.vbr(5)?;
        let mut ops = Vec::new();
        let mut seen = 0;
        while seen < count {
            seen += 1;
            if self.fixed(1)? == 1 {
                ops.push(Op::Literal(self.vbr(8)?));
                continue;
            }
            ops.push(match self.fixed(3)? {
                1 => Op::Fixed(self.vbr(5)? as u32),
                2 => Op::Vbr(self.vbr(5)? as u32),
                3 => Op::Array,
                4 => Op::Char6,
                5 => Op::Blob,
                _ => return Err(Error::Malformed("abbreviation encoding")),
            });
        }
        Ok(Rc::new(ops))
    }

    fn scalar(&mut self, op: &Op) -> Result<u64> {
        match op {
            Op::Literal(value) => Ok(*value),
            Op::Fixed(0) | Op::Vbr(0) => Ok(0),
            Op::Fixed(width) => self.fixed(*width),
            Op::Vbr(width) => self.vbr(*width),
            Op::Char6 => {
                const TABLE: &[u8; 64] =
                    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._";
                Ok(u64::from(TABLE[self.fixed(6)? as usize]))
            }
            Op::Array | Op::Blob => Err(Error::Malformed("abbreviation shape")),
        }
    }

    fn abbreviated(&mut self, abbrev: &[Op]) -> Result<Record> {
        let mut values = Vec::new();
        let mut at = 0;
        while at < abbrev.len() {
            match &abbrev[at] {
                Op::Array => {
                    let element = abbrev.get(at + 1).ok_or(Error::Malformed("array shape"))?;
                    let count = self.vbr(6)?;
                    // An element may take no bits, so the stream's end alone
                    // does not bound a count.
                    if count > (self.bytes.len() * 8).saturating_sub(self.bit) as u64 {
                        return Err(Error::Malformed("array length"));
                    }
                    for _ in 0..count {
                        values.push(self.scalar(element)?);
                    }
                    at += 2;
                }
                Op::Blob => {
                    let length = self.vbr(6)? as usize;
                    self.align32();
                    let start = self.bit / 8;
                    let end = start.checked_add(length).ok_or(Error::Malformed("blob"))?;
                    let blob = self.bytes.get(start..end).ok_or(Error::Malformed("blob"))?;
                    values.extend(blob.iter().map(|&b| u64::from(b)));
                    self.bit = end * 8;
                    self.align32();
                    at += 1;
                }
                op => {
                    values.push(self.scalar(op)?);
                    at += 1;
                }
            }
        }
        let mut values = values.into_iter();
        let code = values.next().ok_or(Error::Malformed("empty record"))? as u32;
        Ok(Record {
            code,
            ops: values.collect(),
        })
    }

    fn block(&mut self, id: u32, width: u32, depth: u32) -> Result<Block> {
        if depth > MAX_DEPTH {
            return Err(Error::Malformed("blocks nest too deeply"));
        }
        let mut abbrevs = self.info.get(&id).cloned().unwrap_or_default();
        let mut block = Block {
            id,
            items: Vec::new(),
        };
        // What SETBID last named, in a BLOCKINFO block.
        let mut target = None;
        loop {
            match self.fixed(width)? {
                END_BLOCK => {
                    self.align32();
                    return Ok(block);
                }
                ENTER_SUBBLOCK => {
                    let inner = self.vbr(8)? as u32;
                    let inner_width = self.vbr(4)? as u32;
                    self.align32();
                    let _words = self.fixed(32)?;
                    block
                        .items
                        .push(Item::Block(self.block(inner, inner_width, depth + 1)?));
                }
                DEFINE_ABBREV => {
                    let abbrev = self.define()?;
                    if id == BLOCKINFO {
                        let target = target.ok_or(Error::Malformed("abbreviation for no block"))?;
                        self.info.entry(target).or_default().push(abbrev);
                    } else {
                        abbrevs.push(abbrev);
                    }
                }
                UNABBREV_RECORD => {
                    let code = self.vbr(6)? as u32;
                    let count = self.vbr(6)?;
                    let mut ops = Vec::new();
                    for _ in 0..count {
                        ops.push(self.vbr(6)?);
                    }
                    if id == BLOCKINFO && u64::from(code) == SETBID {
                        target = ops.first().map(|&block| block as u32);
                    }
                    block.items.push(Item::Record(Record { code, ops }));
                }
                abbrev => {
                    let shape = abbrevs
                        .get(abbrev as usize - 4)
                        .cloned()
                        .ok_or(Error::Malformed("unknown abbreviation"))?;
                    let record = self.abbreviated(&shape)?;
                    block.items.push(Item::Record(record));
                }
            }
        }
    }
}

pub fn read(bytes: &[u8]) -> Result<Vec<Block>> {
    if bytes.get(..4) != Some(b"BC\xc0\xde") {
        return Err(Error::Malformed("no bitcode magic"));
    }
    let mut reader = Reader {
        bytes,
        bit: 32,
        info: HashMap::new(),
    };
    let mut blocks = Vec::new();
    // Top-level abbreviations are two bits wide, and a stream may be padded.
    while reader.bit + 32 <= bytes.len() * 8 {
        if reader.fixed(2)? != ENTER_SUBBLOCK {
            return Err(Error::Malformed("record at top level"));
        }
        let id = reader.vbr(8)? as u32;
        let width = reader.vbr(4)? as u32;
        reader.align32();
        let _words = reader.fixed(32)?;
        blocks.push(reader.block(id, width, 0)?);
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Bits {
        bytes: Vec<u8>,
        bit: usize,
    }

    impl Bits {
        fn put(&mut self, value: u64, width: u32) {
            for n in 0..width {
                if self.bit.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                *self.bytes.last_mut().unwrap() |= ((value >> n & 1) as u8) << (self.bit % 8);
                self.bit += 1;
            }
        }

        fn align32(&mut self) {
            self.put(0, (self.bit.next_multiple_of(32) - self.bit) as u32);
        }
    }

    #[test]
    fn an_array_of_bitless_elements_is_bounded_by_the_stream() {
        let mut bits = Bits::default();
        for byte in *b"BC\xc0\xde" {
            bits.put(byte.into(), 8);
        }
        bits.put(ENTER_SUBBLOCK, 2);
        bits.put(8, 8);
        bits.put(3, 4);
        bits.align32();
        bits.put(0, 32);
        bits.put(DEFINE_ABBREV, 3);
        bits.put(3, 5);
        // A literal code, then an array of a literal.
        bits.put(1, 1);
        bits.put(1, 8);
        bits.put(0, 1);
        bits.put(3, 3);
        bits.put(1, 1);
        bits.put(0, 8);
        bits.put(4, 3);
        for _ in 0..6 {
            bits.put(0b100000, 6);
        }
        bits.put(1, 6);
        bits.put(END_BLOCK, 3);
        bits.align32();
        assert_eq!(
            read(&bits.bytes).err(),
            Some(Error::Malformed("array length"))
        );
    }
}
