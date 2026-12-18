use super::UdpSocket;
use crate::host::windows::{Replies, replies};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    ptr,
    sync::mpsc,
    thread,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    NetworkManagement::IpHelper::*,
    Networking::WinSock::{AF_INET6, SOCKADDR_IN6},
};

type Datagram = (Vec<u8>, SocketAddr);
pub struct Socket {
    requests: mpsc::SyncSender<Datagram>,
    replies: Replies<Datagram>,
}

pub fn open(v6: bool) -> io::Result<Socket> {
    let (requests, receive) = mpsc::sync_channel::<Datagram>(4);
    let (send, replies) = replies(16)?;
    // The synchronous echo API must not stall other guest traffic.
    thread::Builder::new().name("echo".into()).spawn(move || {
        // SAFETY: The worker owns the handle until it leaves the loop.
        let handle = unsafe {
            if v6 {
                Icmp6CreateFile()
            } else {
                IcmpCreateFile()
            }
        };
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        while let Ok((mut message, address)) = receive.recv() {
            if echo(handle, address.ip(), &mut message[8..]) {
                message[0] = super::reply_type(v6);
                send.send((message, address));
            }
        }
        // SAFETY: All requests on this handle have returned.
        unsafe { IcmpCloseHandle(handle) };
    })?;
    Ok(Socket { requests, replies })
}

pub fn source(socket: &mut Socket) -> &mut UdpSocket {
    &mut socket.replies.socket
}

impl Socket {
    pub fn send_to(&self, message: &[u8], address: SocketAddr) -> io::Result<usize> {
        self.requests
            .try_send((message.to_vec(), address))
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        Ok(message.len())
    }

    pub fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let (message, address) = self.replies.read()?;
        buffer[..message.len()].copy_from_slice(&message);
        Ok((message.len(), address))
    }
}

fn echo(handle: HANDLE, address: IpAddr, data: &mut [u8]) -> bool {
    let mut storage = vec![0u64; data.len().div_ceil(8) + 16];
    let reply = storage.as_mut_ptr().cast();
    let size = (storage.len() * 8) as u32;
    let request = data.as_ptr().cast();
    let length = data.len() as u16;
    // SAFETY: Both calls are synchronous. The aligned reply has space for
    // the header, request data and the extra eight bytes for ICMP errors.
    unsafe {
        match address {
            IpAddr::V4(ip) => {
                if IcmpSendEcho(
                    handle,
                    u32::from_ne_bytes(ip.octets()),
                    request,
                    length,
                    ptr::null(),
                    reply,
                    size,
                    1000,
                ) == 0
                {
                    return false;
                }
                let answer = &*reply.cast::<ICMP_ECHO_REPLY>();
                if answer.Status != IP_SUCCESS || answer.DataSize != length {
                    return false;
                }
                if length != 0 {
                    ptr::copy_nonoverlapping(answer.Data.cast(), data.as_mut_ptr(), data.len());
                }
            }
            IpAddr::V6(ip) => {
                let source = SOCKADDR_IN6 {
                    sin6_family: AF_INET6,
                    ..Default::default()
                };
                let mut target = source;
                target.sin6_addr.u.Byte = ip.octets();
                if Icmp6SendEcho2(
                    handle,
                    ptr::null_mut(),
                    None,
                    ptr::null(),
                    &source,
                    &target,
                    request,
                    length,
                    ptr::null(),
                    reply,
                    size,
                    1000,
                ) == 0
                {
                    return false;
                }
                let answer = reply.cast::<ICMPV6_ECHO_REPLY_LH>();
                if (*answer).Status != IP_SUCCESS {
                    return false;
                }
                ptr::copy_nonoverlapping(answer.add(1).cast(), data.as_mut_ptr(), data.len());
            }
        }
    }
    true
}
