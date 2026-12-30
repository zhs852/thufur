use super::*;

const BUFFER: usize = 64 * 1024;

impl Stack {
    pub(super) fn tcp_out(&mut self, ip: &Ip) {
        let (Some((flags, sequence)), Some(tuple)) = (ip.tcp(), ip.ports()) else {
            return;
        };
        let known = self.tuples.contains_key(&tuple);
        if known || flags & (SYN | ACK) != SYN {
            // smoltcp carries known connections and resets unknown ones.
            if !known
                || matches!(
                    self.tuples.get(&tuple).and_then(|t| self.entries.get(t)),
                    Some(Entry::Flow(_))
                )
            {
                self.queue.incoming.push_back(ip.frame.to_vec());
            }
            return;
        }
        let (guest, remote) = tuple;
        let connected = self
            .room()
            .then_some(remote)
            .and_then(|remote| self.target(remote))
            .ok_or(io::Error::from(io::ErrorKind::ConnectionRefused))
            .and_then(TcpStream::connect);
        let mut stream = match connected {
            Ok(stream) => stream,
            Err(_) => {
                let reset = packet::reset(remote, guest, sequence.wrapping_add(1));
                self.reply(self.guest_mac, &reset);
                return;
            }
        };
        let token = self.token();
        if self
            .poll
            .registry()
            .register(&mut stream, token, Interest::READABLE | Interest::WRITABLE)
            .is_err()
        {
            return;
        }
        self.tuples.insert(tuple, token);
        let syn = ip.frame.to_vec();
        self.entries.insert(
            token,
            Entry::Pending(Pending {
                stream,
                syn,
                guest,
                remote,
                sequence,
            }),
        );
    }

    pub(super) fn connected(&mut self, token: Token) {
        let Some(Entry::Pending(pending)) = self.entries.remove(&token) else {
            return;
        };
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; BUFFER]),
            tcp::SocketBuffer::new(vec![0; BUFFER]),
        );
        socket.set_nagle_enabled(false);
        let endpoint = IpListenEndpoint {
            addr: Some(pending.remote.ip().into()),
            port: pending.remote.port(),
        };
        if socket.listen(endpoint).is_err() {
            self.tuples.remove(&(pending.guest, pending.remote));
            return;
        }
        let _ = pending.stream.set_nodelay(true);
        let handle = self.sockets.add(socket);
        self.queue.incoming.push_back(pending.syn);
        self.entries.insert(
            token,
            Entry::Flow(Flow {
                stream: pending.stream,
                socket: handle,
                outgoing: Vec::new(),
                readable: true,
                shut: false,
                tuple: (pending.guest, pending.remote),
            }),
        );
    }

    pub(super) fn accept(&mut self, listener: Token) {
        loop {
            let Some(Entry::TcpListener(socket, guest_port)) = self.entries.get(&listener) else {
                return;
            };
            let guest_port = *guest_port;
            let Ok((mut stream, _)) = socket.accept() else {
                return;
            };
            if !self.room() {
                continue;
            }
            let local = SocketAddr::from((self.config.host(), self.port()));
            let guest = SocketAddr::from((self.config.guest, guest_port));
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; BUFFER]),
                tcp::SocketBuffer::new(vec![0; BUFFER]),
            );
            socket.set_nagle_enabled(false);
            if socket
                .connect(self.interface.context(), guest, local)
                .is_err()
            {
                continue;
            }
            let token = self.token();
            if self
                .poll
                .registry()
                .register(&mut stream, token, Interest::READABLE | Interest::WRITABLE)
                .is_err()
            {
                continue;
            }
            let _ = stream.set_nodelay(true);
            let tuple = (guest, local);
            self.tuples.insert(tuple, token);
            let handle = self.sockets.add(socket);
            let flow = Flow {
                stream,
                socket: handle,
                outgoing: Vec::new(),
                readable: true,
                shut: false,
                tuple,
            };
            self.entries.insert(token, Entry::Flow(flow));
        }
    }
}

pub(super) fn relay(flow: &mut Flow, socket: &mut tcp::Socket) {
    loop {
        if flow.outgoing.is_empty() {
            if !socket.can_recv() {
                break;
            }
            let _ = socket.recv(|data| {
                flow.outgoing.extend_from_slice(data);
                (data.len(), ())
            });
        }
        match flow.stream.write(&flow.outgoing) {
            Ok(written) => {
                flow.outgoing.drain(..written);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => {
                socket.abort();
                return;
            }
        }
    }
    if !flow.shut
        && flow.outgoing.is_empty()
        && !socket.may_recv()
        && socket.state() != tcp::State::Listen
        && socket.state() != tcp::State::SynReceived
        && socket.state() != tcp::State::SynSent
    {
        let _ = flow.stream.shutdown(Shutdown::Write);
        flow.shut = true;
    }
    let mut buffer = [0u8; 16 * 1024];
    while flow.readable && socket.may_send() {
        let space = socket.send_capacity() - socket.send_queue();
        if space == 0 {
            break;
        }
        let len = space.min(buffer.len());
        match flow.stream.read(&mut buffer[..len]) {
            Ok(0) => {
                flow.readable = false;
                socket.close();
            }
            Ok(read) => {
                let _ = socket.send_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => flow.readable = false,
            Err(_) => {
                flow.readable = false;
                socket.abort();
            }
        }
    }
}
