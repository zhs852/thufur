//! Windows has local streams but no local datagrams.
use super::LocalStream;
use std::io::{self, Read, Write};

pub const MAX_FRAME: usize = 1514;

pub fn receive<'a>(
    mut reader: &LocalStream,
    buffer: &'a mut [u8; MAX_FRAME],
) -> io::Result<&'a [u8]> {
    let mut header = [0; 2];
    reader.read_exact(&mut header)?;
    let len = usize::from(u16::from_le_bytes(header));
    let data = buffer.get_mut(..len).ok_or(io::ErrorKind::InvalidData)?;
    reader.read_exact(data)?;
    Ok(data)
}

pub fn send(mut writer: &LocalStream, data: &[u8]) -> io::Result<()> {
    let mut buffer = [0; 2 + MAX_FRAME];
    let body = buffer[2..]
        .get_mut(..data.len())
        .ok_or(io::ErrorKind::InvalidInput)?;
    body.copy_from_slice(data);
    buffer[..2].copy_from_slice(&(data.len() as u16).to_le_bytes());
    writer.write_all(&buffer[..2 + data.len()])
}
