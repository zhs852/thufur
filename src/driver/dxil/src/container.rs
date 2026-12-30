use crate::{Error, Result};

const fn fourcc(name: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*name)
}

const DXBC: u32 = fourcc(b"DXBC");
const DXIL_MAGIC: u32 = fourcc(b"DXIL");

fn word(bytes: &[u8], at: usize) -> Result<u32> {
    let end = at.checked_add(4).ok_or(Error::Malformed("offset"))?;
    let slice = bytes.get(at..end).ok_or(Error::Malformed("truncated"))?;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Program<'a> {
    /// As in a SM5 version token: 0 pixel, 1 vertex, 2 geometry, 3 hull, 4
    /// domain, 5 compute.
    pub kind: u32,
    pub major: u32,
    pub minor: u32,
    pub bitcode: &'a [u8],
}

/// Both DXIL parts and the runtime's shader code begin with this header.
pub fn program(part: &[u8]) -> Result<Program<'_>> {
    let version = word(part, 0)?;
    if word(part, 8)? != DXIL_MAGIC {
        return Err(Error::Malformed("no DXIL magic"));
    }
    let offset = word(part, 16)? as usize;
    let size = word(part, 20)? as usize;
    let start = offset.checked_add(8).ok_or(Error::Malformed("offset"))?;
    let end = start.checked_add(size).ok_or(Error::Malformed("size"))?;
    Ok(Program {
        kind: version >> 16,
        major: (version >> 4) & 15,
        minor: version & 15,
        bitcode: part.get(start..end).ok_or(Error::Malformed("bitcode"))?,
    })
}

pub fn part<'a>(container: &'a [u8], name: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    if word(container, 0)? != DXBC {
        return Err(Error::Malformed("no DXBC magic"));
    }
    for at in 0..word(container, 28)? as usize {
        let offset = word(container, 32 + at * 4)? as usize;
        if word(container, offset)? == fourcc(name) {
            let size = word(container, offset + 4)? as usize;
            let start = offset + 8;
            let end = start.checked_add(size).ok_or(Error::Malformed("size"))?;
            let bytes = container.get(start..end);
            return bytes.map(Some).ok_or(Error::Malformed("part"));
        }
    }
    Ok(None)
}

pub fn program_of(container: &[u8]) -> Result<Program<'_>> {
    program(part(container, b"DXIL")?.ok_or(Error::Malformed("no DXIL part"))?)
}
