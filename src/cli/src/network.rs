#[cfg_attr(unix, path = "network/unix.rs")]
#[cfg_attr(windows, path = "network/windows.rs")]
mod platform;

use std::{
    collections::HashMap,
    env,
    io::{self, Read, Write},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_platform::{Closing, LocalStream, SocketFile, disconnect, listen, lock_file, packet};
use thufur_vmm::host::net::{packet::ETHERNET, user::SHARED_HOSTS};

const DUPLICATE: u8 = 0;
const FULL: u8 = 1;
const TIMEOUT: Duration = Duration::from_secs(3);
type Mac = [u8; 6];

pub fn join(mac: Mac, previous: Option<u8>) -> io::Result<(LocalStream, u8)> {
    let path = platform::socket()?;
    let start = Instant::now();
    let mut reaper = None;
    let mut spawns = 0;
    loop {
        use io::ErrorKind::*;
        match LocalStream::connect(&path).and_then(|stream| register(stream, mac, previous)) {
            Err(e)
                if start.elapsed() < TIMEOUT
                    && matches!(
                        e.kind(),
                        NotFound
                            | ConnectionRefused
                            | ConnectionAborted
                            | UnexpectedEof
                            | ConnectionReset
                            | BrokenPipe
                    ) => {}
            result => return result,
        }
        if spawns < 3 && reaper.as_ref().is_none_or(thread::JoinHandle::is_finished) {
            let mut command = Command::new(env::current_exe()?);
            platform::detach(&mut command);
            let mut child = command
                .arg("switch")
                .current_dir(path.parent().unwrap())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            reaper = Some(thread::spawn(move || child.wait()));
            spawns += 1;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn register(
    mut stream: LocalStream,
    mac: Mac,
    previous: Option<u8>,
) -> io::Result<(LocalStream, u8)> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.write_all(&mac)?;
    stream.write_all(&[previous.unwrap_or(0)])?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    match reply[0] {
        DUPLICATE => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "This MAC address is already connected",
        )),
        FULL => Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "The shared network is full",
        )),
        host if SHARED_HOSTS.contains(&host) => {
            stream.set_read_timeout(None)?;
            Ok((stream, host))
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

struct Port {
    host: u8,
    tx: SyncSender<Arc<[u8]>>,
}

#[derive(Default)]
struct Switch {
    ports: HashMap<Mac, Port>,
}

impl Switch {
    fn connect(&mut self, mac: Mac, previous: u8, tx: SyncSender<Arc<[u8]>>) -> u8 {
        if self.ports.contains_key(&mac) {
            return DUPLICATE;
        }
        let start = u32::from_be_bytes([0, mac[3], mac[4], mac[5]]) as usize % SHARED_HOSTS.len();
        let Some(host) = std::iter::once(previous)
            .filter(|host| SHARED_HOSTS.contains(host))
            .chain(SHARED_HOSTS.cycle().skip(start).take(SHARED_HOSTS.len()))
            .find(|&host| self.ports.values().all(|port| port.host != host))
        else {
            return FULL;
        };
        self.ports.insert(mac, Port { host, tx });
        host
    }

    fn forward(&self, mac: Mac, frame: &[u8]) {
        if frame.len() < ETHERNET || frame[6..12] != mac || frame[..6] == mac {
            return;
        }
        let dest: Mac = frame[..6].try_into().unwrap();
        if dest[0] & 1 != 0 {
            let frame = Arc::<[u8]>::from(frame);
            for (peer, port) in &self.ports {
                if *peer != mac {
                    let _ = port.tx.try_send(frame.clone());
                }
            }
        } else if let Some(port) = self.ports.get(&dest) {
            let _ = port.tx.try_send(frame.into());
        }
    }
}

fn client(mut stream: LocalStream, switch: &Mutex<Switch>) -> io::Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    let mut mac = [0; 6];
    stream.read_exact(&mut mac)?;
    let mut previous = [0];
    stream.read_exact(&mut previous)?;
    stream.set_read_timeout(None)?;
    if mac[0] & 1 != 0 || mac == [0; 6] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let (tx, rx) = mpsc::sync_channel(64);
    let host = switch.lock().unwrap().connect(mac, previous[0], tx);
    let reply = stream.write_all(&[host]);
    if !SHARED_HOSTS.contains(&host) {
        return reply;
    }
    if reply.is_err() {
        switch.lock().unwrap().ports.remove(&mac);
        return reply;
    }
    thread::scope(|scope| {
        scope.spawn(|| {
            for frame in rx {
                if packet::send(&stream, &frame).is_err() {
                    disconnect(&stream);
                    break;
                }
            }
        });
        let mut buffer = [0; packet::MAX_FRAME];
        while let Ok(frame) = packet::receive(&stream, &mut buffer) {
            switch.lock().unwrap().forward(mac, frame);
        }
        switch.lock().unwrap().ports.remove(&mac);
        disconnect(&stream);
    });
    Ok(())
}

enum Event {
    Joined,
    Left,
}

pub fn serve() -> io::Result<()> {
    let path = platform::socket()?;
    // Concurrent restarts could otherwise unlink each other's sockets.
    let _lock = lock_file(&path.with_extension("lock"))?;
    // An open listener can prevent removal of the socket file.
    let _bound;
    let listener = listen(&path)?;
    _bound = SocketFile::bound(&path);
    listener.set_nonblocking(true)?;
    let switch = Arc::new(Mutex::new(Switch::default()));
    let closing = Arc::new(Closing::new()?);
    let idle = closing.clone();
    // A join must beat the idle timeout before the client gets a lease.
    let (tx, rx) = mpsc::sync_channel(0);
    thread::spawn(move || {
        let mut active = 0;
        loop {
            let event = if active == 0 {
                rx.recv_timeout(TIMEOUT).ok()
            } else {
                rx.recv().ok()
            };
            match event {
                Some(Event::Joined) => active += 1,
                Some(Event::Left) => active -= 1,
                None => break,
            }
        }
        idle.close();
    });
    while closing.wait(&listener)? {
        use io::ErrorKind::{ConnectionAborted, Interrupted, WouldBlock};
        let stream = match listener.accept() {
            Ok((stream, _)) if stream.set_nonblocking(false).is_ok() => stream,
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), WouldBlock | Interrupted | ConnectionAborted) => continue,
            Err(e) => return Err(e),
        };
        if tx.send(Event::Joined).is_err() {
            break;
        }
        let switch = switch.clone();
        let tx = tx.clone();
        thread::spawn(move || {
            let _ = client(stream, &switch);
            let _ = tx.send(Event::Left);
        });
    }
    Ok(())
}

#[test]
fn shared_ports_have_distinct_leases_and_switch_by_destination() {
    use thufur_vmm::host::net::packet::{BROADCAST, IPV4, ethernet};
    let switch = Mutex::new(Switch::default());
    thread::scope(|scope| {
        let open = |mac, previous| {
            let (stream, peer) = LocalStream::pair().unwrap();
            scope.spawn(|| client(peer, &switch).unwrap());
            let (stream, host) = register(stream, mac, previous)?;
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            Ok::<_, io::Error>((stream, host))
        };
        let a = [0x52, 0x54, 0, 0, 0, 0];
        let b = [0x52, 0x54, 0, 0, 0, 239];
        let c = [0x52, 0x54, 0, 0, 0, 1];
        let (first, ip) = open(a, None).unwrap();
        let (second, other) = open(b, Some(ip)).unwrap();
        assert_ne!(ip, other);
        assert_eq!(open(a, None).unwrap_err().kind(), io::ErrorKind::AddrInUse);
        let (third, retained) = open(c, Some(254)).unwrap();
        assert_eq!(retained, 254);
        let direct = ethernet(b, a, IPV4, &[1; 46]);
        let group = ethernet(BROADCAST, a, IPV4, &[2; 46]);
        packet::send(&first, &ethernet(c, b, IPV4, &[0; 46])).unwrap();
        packet::send(&first, &direct).unwrap();
        packet::send(&first, &group).unwrap();
        let mut buffer = [0; packet::MAX_FRAME];
        assert_eq!(packet::receive(&second, &mut buffer).unwrap(), direct);
        assert_eq!(packet::receive(&second, &mut buffer).unwrap(), group);
        assert_eq!(packet::receive(&third, &mut buffer).unwrap(), group);
    });
    assert!(switch.lock().unwrap().ports.is_empty());
}
