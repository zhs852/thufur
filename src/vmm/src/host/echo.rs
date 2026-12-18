use mio::net::UdpSocket;
#[cfg(unix)]
use std::io;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Socket, open, source};

/// Whether an IPv4 [`Socket`] delivers each reply behind its IP header, as
/// macOS's does.
pub const IPV4_HEADER: bool = cfg!(target_os = "macos");
/// Whether a [`Socket`] sends requests under an identifier of its own in place
/// of the caller's, as Linux's does, so replies carry that one.
pub const OWN_IDENTIFIER: bool = !cfg!(target_os = "macos");

pub fn reply_type(v6: bool) -> u8 {
    if v6 { 129 } else { 0 }
}

#[cfg(unix)]
pub type Socket = UdpSocket;

#[cfg(unix)]
pub fn open(v6: bool) -> io::Result<Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let (family, protocol) = match v6 {
        false => (Domain::IPV4, Protocol::ICMPV4),
        true => (Domain::IPV6, Protocol::ICMPV6),
    };
    let socket = Socket::new(family, Type::DGRAM, Some(protocol))?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into()))
}

#[cfg(unix)]
pub fn source(socket: &mut Socket) -> &mut UdpSocket {
    socket
}
