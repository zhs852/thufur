pub mod memory;
pub mod usb;
use std::{
    io,
    net::UdpSocket,
    sync::mpsc::{self, Receiver, SyncSender},
};

pub(super) struct Completion<T> {
    signal: UdpSocket,
    sender: SyncSender<T>,
}

pub(super) struct Replies<T> {
    pub socket: mio::net::UdpSocket,
    receiver: Receiver<T>,
}

// Only wakeups go over the socket polled by the network.
pub(super) fn replies<T>(capacity: usize) -> io::Result<(Completion<T>, Replies<T>)> {
    let signal = thufur_platform::signal()?;
    let socket = mio::net::UdpSocket::from_std(signal.try_clone()?);
    let (sender, receiver) = mpsc::sync_channel(capacity);
    Ok((Completion { signal, sender }, Replies { socket, receiver }))
}

impl<T> Completion<T> {
    pub fn send(&self, answer: T) {
        if self.sender.try_send(answer).is_ok() {
            let _ = self.signal.send(&[0]);
        }
    }
}

impl<T> Replies<T> {
    pub fn read(&self) -> io::Result<T> {
        self.socket.recv(&mut [0])?;
        self.receiver
            .try_recv()
            .map_err(|_| io::ErrorKind::WouldBlock.into())
    }
}
