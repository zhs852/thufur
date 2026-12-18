//! VMware's backdoor port beyond the display's own calls: its version, the
//! host's time for a guest's time sync, a PC's clock rates, and the message
//! channels of its guest RPC. The port parses only the channels' framing; each complete
//! message goes to the session that serves the RPC, which answers an RPCI
//! request at once and queues commands for a TCLO channel, as
//! [`Relay`] describes. Without a session every request fails.
//!
//! Nothing of the channels is saved: after a restore the guest's next call
//! names a channel the port does not know, fails, and the guest opens it
//! again. A guest that restarts leaves its channels open, so a full table
//! gives up the channel used longest ago.
use std::{
    collections::{HashMap, VecDeque},
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thufur_platform::LocalStream;
use thufur_vmm_protocol::{self as protocol, Relay};

pub(crate) const MAGIC: u32 = 0x564d_5868;
pub(crate) const PORT: u64 = 0x5658;
/// The eighth register's low word on a call: a 32-bit IN with the port in DX.
pub(crate) const MARKER: u32 = 0x0e;

const GET_VERSION: u32 = 10;
const GET_HZ: u32 = 45;
const GET_TIME: u32 = 23;
const STOP_CATCH_UP: u32 = 24;
const MESSAGE: u32 = 30;
const GET_TIME_FULL: u32 = 46;
const GET_TIME_FULL_WITH_LAG: u32 = 55;

/// The steps of a message channel, in the call's high ECX word.
const OPEN: u16 = 0;
const SEND_SIZE: u16 = 1;
const SEND_PAYLOAD: u16 = 2;
const RECEIVE_SIZE: u16 = 3;
const RECEIVE_PAYLOAD: u16 = 4;
const RECEIVE_STATUS: u16 = 5;
const CLOSE: u16 = 6;

const SUCCESS: u32 = 0x0001;
const DO_RECEIVE: u32 = 0x0002;
/// The protocols a channel opens for, and the flag asking for cookies.
const RPCI: u32 = 0x4943_5052;
const TCLO: u32 = 0x4f4c_4354;
const COOKIE: u32 = 0x8000_0000;

/// Channels open at once: each guest program keeps a TCLO and an RPCI
/// channel, and the guest allows 128.
const CHANNELS: usize = 32;
/// The largest message either way; a copy-paste packet is under 64 KiB.
const MAX_MESSAGE: usize = 256 * 1024;
/// Commands a TCLO channel holds until the guest polls.
const MAX_COMMANDS: usize = 256;
/// How long a request waits for the session's reply.
const REPLY_WAIT: Duration = Duration::from_millis(500);
/// How often the connection's thread looks for the session, and checks that
/// the port still exists.
const ABSENT: Duration = Duration::from_millis(300);
/// A reply when no session answers.
const NO_REPLY: &[u8] = b"0 Unknown command";

pub struct Vmport(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    replied: Condvar,
    stream: Mutex<Option<LocalStream>>,
}

#[derive(Default)]
struct State {
    channels: Vec<Option<Channel>>,
    next_cookie: u32,
    /// A count of calls, which says when each channel was last used.
    clock: u64,
    /// The session's replies, by channel, until their requests take them.
    replies: HashMap<u16, Vec<u8>>,
}

struct Channel {
    used: u64,
    commands: bool,
    cookies: Option<(u32, u32)>,
    /// The message the guest sends, and its announced size.
    incoming: Vec<u8>,
    expected: usize,
    /// The message the guest takes, and how much of it it took.
    outgoing: Option<(Vec<u8>, usize)>,
    /// The session's commands for a TCLO channel.
    queue: VecDeque<Vec<u8>>,
}

/// A channel's message that the session hears of.
enum Complete {
    Request(Vec<u8>),
    Result(Vec<u8>),
}

impl Vmport {
    /// The port, relaying its guest RPC to the session at `session`.
    pub fn new(config: &protocol::Vmport) -> Arc<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                channels: (0..CHANNELS).map(|_| None).collect(),
                next_cookie: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(1, |time| time.subsec_nanos() | 1),
                clock: 0,
                replies: HashMap::new(),
            }),
            replied: Condvar::new(),
            stream: Mutex::new(None),
        });
        if let Some(path) = config.session.clone() {
            let weak = Arc::downgrade(&shared);
            let _ = thread::Builder::new()
                .name("vmport".into())
                .spawn(move || connections(&weak, &path));
        }
        Arc::new(Self(shared))
    }

    /// Answers a backdoor call in x0–x7, laid out as EAX, EBX, ECX, EDX, ESI,
    /// EDI, EBP and the marker; false when it is not one of the port's. A PC
    /// gives its TSC's and APIC bus's rates in `hz`, which Linux reads as it
    /// sets up VMware's platform instead of measuring them.
    pub fn call(&self, r: &mut [u64; 8], hz: Option<(u64, u64)>) -> bool {
        if r[0] as u32 != MAGIC || r[3] & 0xffff != PORT || r[7] as u32 != MARKER {
            return false;
        }
        match r[2] as u32 & 0xffff {
            GET_HZ if let Some((tsc, bus)) = hz => {
                (r[0], r[1]) = (tsc & 0xffff_ffff, tsc >> 32);
                r[2] = bus.min(u32::MAX.into());
            }
            GET_VERSION => {
                // The backdoor's version and type.
                r[0] = 6;
                r[1] = MAGIC.into();
                r[2] = 2;
            }
            GET_TIME => {
                let (seconds, micros) = now();
                r[0] = seconds & 0xffff_ffff;
                r[1] = micros;
                r[2] = 0;
            }
            // The guest's time catches up with nothing the port holds back.
            STOP_CATCH_UP => {}
            // EAX keeps the magic number, which says the call succeeded.
            command @ (GET_TIME_FULL | GET_TIME_FULL_WITH_LAG) => {
                let (seconds, micros) = now();
                r[4] = seconds >> 32;
                r[3] = seconds & 0xffff_ffff;
                r[1] = micros;
                r[2] = 0;
                if command == GET_TIME_FULL_WITH_LAG {
                    r[5] = 0;
                }
            }
            MESSAGE => self.message(r),
            _ => return false,
        }
        true
    }

    fn message(&self, r: &mut [u64; 8]) {
        let step = (r[2] >> 16) as u16;
        let id = (r[3] >> 16) as u16;
        let value = r[1] as u32;
        let cookies = (r[4] as u32, r[5] as u32);
        let mut state = self.0.lock();
        let status = if step == OPEN {
            match state.open(value) {
                Some((id, (high, low), evicted)) => {
                    r[3] = u64::from(id) << 16 | PORT;
                    r[4] = high.into();
                    r[5] = low.into();
                    let commands = value & !COOKIE == TCLO;
                    drop(state);
                    if evicted {
                        self.0.relay(&Relay::Closed { channel: id });
                    }
                    self.0.relay(&Relay::Opened {
                        channel: id,
                        commands,
                    });
                    SUCCESS
                }
                None => 0,
            }
        } else if let Some(channel) = state.channel(id, cookies) {
            match step {
                SEND_SIZE | SEND_PAYLOAD => {
                    let complete = match step {
                        SEND_SIZE => channel.begin(value as usize),
                        _ => channel.take(value),
                    };
                    match complete {
                        Err(()) => 0,
                        Ok(None) => SUCCESS,
                        Ok(Some(Complete::Result(text))) => {
                            drop(state);
                            self.0.relay(&Relay::Result { channel: id, text });
                            SUCCESS
                        }
                        Ok(Some(Complete::Request(text))) => {
                            drop(state);
                            let reply = self.0.request(id, text);
                            match self.0.lock().channel(id, cookies) {
                                Some(channel) => {
                                    channel.outgoing = Some((reply, 0));
                                    SUCCESS
                                }
                                None => 0,
                            }
                        }
                    }
                }
                RECEIVE_SIZE => {
                    if channel.outgoing.is_none() {
                        channel.outgoing = channel.queue.pop_front().map(|command| (command, 0));
                    }
                    match &channel.outgoing {
                        Some((message, _)) if !message.is_empty() => {
                            r[1] = message.len() as u64;
                            r[3] = u64::from(SEND_SIZE) << 16 | PORT;
                            SUCCESS | DO_RECEIVE
                        }
                        _ => {
                            channel.outgoing = None;
                            r[1] = 0;
                            SUCCESS
                        }
                    }
                }
                RECEIVE_PAYLOAD => match &mut channel.outgoing {
                    Some((message, taken)) if *taken < message.len() => {
                        let end = (*taken + 4).min(message.len());
                        let mut word = [0; 4];
                        word[..end - *taken].copy_from_slice(&message[*taken..end]);
                        *taken = end;
                        r[1] = u32::from_le_bytes(word).into();
                        r[3] = u64::from(SEND_PAYLOAD) << 16 | PORT;
                        SUCCESS
                    }
                    _ => 0,
                },
                RECEIVE_STATUS => {
                    channel.outgoing = None;
                    SUCCESS
                }
                CLOSE => {
                    state.channels[usize::from(id)] = None;
                    drop(state);
                    self.0.relay(&Relay::Closed { channel: id });
                    SUCCESS
                }
                _ => 0,
            }
        } else {
            0
        };
        r[2] = u64::from(status) << 16;
    }
}

impl Drop for Vmport {
    fn drop(&mut self) {
        if let Some(stream) = self.0.stream.lock().unwrap().take() {
            thufur_platform::disconnect(&stream);
        }
    }
}

/// The host's time as seconds and microseconds since 1970 in UTC.
fn now() -> (u64, u64) {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (since.as_secs(), u64::from(since.subsec_micros()))
}

impl State {
    /// Opens a channel, giving up the one used longest ago when all are
    /// open; its number, cookies and whether it took that one's place.
    fn open(&mut self, protocol: u32) -> Option<(u16, (u32, u32), bool)> {
        if !matches!(protocol & !COOKIE, RPCI | TCLO) {
            return None;
        }
        let free = self.channels.iter().position(Option::is_none);
        let id = free.or_else(|| {
            let used = |channel: &Option<Channel>| channel.as_ref().map_or(0, |c| c.used);
            (0..self.channels.len()).min_by_key(|&id| used(&self.channels[id]))
        })?;
        self.clock += 1;
        let cookies = (protocol & COOKIE != 0).then(|| {
            // Cookies only tell one program's channel from another's.
            self.next_cookie = self.next_cookie.wrapping_mul(0x9e37_79b9).wrapping_add(1);
            (
                self.next_cookie,
                self.next_cookie.rotate_left(13) ^ 0x5bd1_e995,
            )
        });
        self.channels[id] = Some(Channel {
            used: self.clock,
            commands: protocol & !COOKIE == TCLO,
            cookies,
            incoming: Vec::new(),
            expected: 0,
            outgoing: None,
            queue: VecDeque::new(),
        });
        Some((id as u16, cookies.unwrap_or_default(), free.is_none()))
    }

    fn channel(&mut self, id: u16, cookies: (u32, u32)) -> Option<&mut Channel> {
        self.clock += 1;
        let clock = self.clock;
        let channel = self.channels.get_mut(usize::from(id))?.as_mut()?;
        let own = channel.cookies.is_none_or(|own| own == cookies);
        own.then(|| {
            channel.used = clock;
            channel
        })
    }
}

impl Channel {
    fn begin(&mut self, size: usize) -> Result<Option<Complete>, ()> {
        if size > MAX_MESSAGE {
            return Err(());
        }
        self.incoming = Vec::with_capacity(size);
        self.expected = size;
        self.outgoing = None;
        Ok(self.complete())
    }

    /// Takes up to four more bytes of the guest's message.
    fn take(&mut self, word: u32) -> Result<Option<Complete>, ()> {
        let left = self.expected - self.incoming.len();
        if left == 0 {
            return Err(());
        }
        self.incoming
            .extend_from_slice(&word.to_le_bytes()[..left.min(4)]);
        Ok(self.complete())
    }

    fn complete(&mut self) -> Option<Complete> {
        if self.incoming.len() < self.expected {
            return None;
        }
        let text = std::mem::take(&mut self.incoming);
        self.expected = 0;
        Some(match self.commands {
            true => Complete::Result(text),
            false => Complete::Request(text),
        })
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Sends `message` to the session. A session that takes none for
    /// [`REPLY_WAIT`] is cut off, as the vCPU sending waits meanwhile and a
    /// message sent in part leaves the stream unusable; the connection's
    /// thread then connects again.
    fn relay(&self, message: &Relay) -> bool {
        let mut stream = self.stream.lock().unwrap_or_else(|p| p.into_inner());
        let Some(connected) = stream.as_ref() else {
            return false;
        };
        if protocol::send(connected, message).is_ok() {
            return true;
        }
        thufur_platform::disconnect(connected);
        *stream = None;
        false
    }

    fn request(&self, channel: u16, text: Vec<u8>) -> Vec<u8> {
        self.lock().replies.remove(&channel);
        if !self.relay(&Relay::Request { channel, text }) {
            return NO_REPLY.to_vec();
        }
        let (mut state, _) = self
            .replied
            .wait_timeout_while(self.lock(), REPLY_WAIT, |state| {
                !state.replies.contains_key(&channel)
            })
            .unwrap_or_else(|p| p.into_inner());
        state
            .replies
            .remove(&channel)
            .unwrap_or_else(|| NO_REPLY.to_vec())
    }

    fn receive(&self, message: Relay) {
        let mut state = self.lock();
        match message {
            Relay::Reply { channel, text } => {
                state.replies.insert(channel, text);
                self.replied.notify_all();
            }
            Relay::Command { channel, text } => {
                let open = state.channels.get_mut(usize::from(channel));
                if let Some(Some(channel)) = open
                    && channel.commands
                    && channel.queue.len() < MAX_COMMANDS
                    && text.len() <= MAX_MESSAGE
                {
                    channel.queue.push_back(text);
                }
            }
            // The rest go from the port to the session.
            _ => {}
        }
    }
}

/// Connects to the session while the port exists, telling each new
/// connection which channels are open.
fn connections(this: &Weak<Shared>, path: &PathBuf) {
    loop {
        let Some(shared) = this.upgrade() else {
            return;
        };
        let Ok(stream) = LocalStream::connect(path) else {
            drop(shared);
            thread::sleep(ABSENT);
            continue;
        };
        let (Ok(reader), Ok(()), Ok(())) = (
            stream.try_clone(),
            stream.set_read_timeout(Some(ABSENT)),
            stream.set_write_timeout(Some(REPLY_WAIT)),
        ) else {
            return;
        };
        let open: Vec<Relay> = {
            let mut state = shared.lock();
            state.replies.clear();
            state
                .channels
                .iter_mut()
                .enumerate()
                .filter_map(|(id, channel)| {
                    let channel = channel.as_mut()?;
                    channel.queue.clear();
                    Some(Relay::Opened {
                        channel: id as u16,
                        commands: channel.commands,
                    })
                })
                .collect()
        };
        *shared.stream.lock().unwrap_or_else(|p| p.into_inner()) = Some(stream);
        for message in &open {
            shared.relay(message);
        }
        drop(shared);
        let mut reader = reader;
        loop {
            match protocol::receive::<Relay>(&mut reader) {
                Ok(Some(message)) => match this.upgrade() {
                    Some(shared) => shared.receive(message),
                    None => return,
                },
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if this.strong_count() == 0 {
                        return;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        if let Some(shared) = this.upgrade() {
            *shared.stream.lock().unwrap_or_else(|p| p.into_inner()) = None;
            shared.replied.notify_all();
        }
        thread::sleep(ABSENT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(port: &Vmport, step: u16, id: u16, value: u32, cookies: (u32, u32)) -> [u64; 8] {
        let mut r = [
            MAGIC.into(),
            value.into(),
            u64::from(step) << 16 | u64::from(MESSAGE),
            u64::from(id) << 16 | PORT,
            cookies.0.into(),
            cookies.1.into(),
            0,
            MARKER.into(),
        ];
        assert!(port.call(&mut r, None));
        r
    }

    fn status(r: &[u64; 8]) -> u32 {
        (r[2] >> 16) as u32
    }

    /// A TCLO channel takes the session's commands as the guest polls, four
    /// bytes a call, and an RPCI request without a session fails with a reply
    /// the guest can read; a wrong cookie names no channel.
    #[test]
    fn channels_carry_messages_four_bytes_a_call() {
        let port = Vmport::new(&protocol::Vmport { session: None });
        let opened = call(&port, OPEN, 0, TCLO | COOKIE, (0, 0));
        assert_eq!(status(&opened), SUCCESS);
        let (id, cookies) = (
            (opened[3] >> 16) as u16,
            (opened[4] as u32, opened[5] as u32),
        );
        assert_eq!(status(&call(&port, SEND_SIZE, id, 0, cookies)), SUCCESS);
        assert_eq!(status(&call(&port, RECEIVE_SIZE, id, 0, cookies)), SUCCESS);
        port.0.receive(Relay::Command {
            channel: id,
            text: b"reset".to_vec(),
        });
        let size = call(&port, RECEIVE_SIZE, id, 0, cookies);
        assert_eq!(status(&size), SUCCESS | DO_RECEIVE);
        assert_eq!(size[1], 5);
        let mut text = Vec::new();
        for _ in 0..2 {
            let payload = call(&port, RECEIVE_PAYLOAD, id, SUCCESS, cookies);
            text.extend((payload[1] as u32).to_le_bytes());
        }
        assert_eq!(&text[..5], b"reset");
        assert_eq!(
            status(&call(&port, RECEIVE_STATUS, id, SUCCESS, cookies)),
            SUCCESS
        );
        assert_eq!(status(&call(&port, SEND_SIZE, id, 0, (1, 2))), 0);

        let opened = call(&port, OPEN, 0, RPCI, (0, 0));
        let id = (opened[3] >> 16) as u16;
        call(&port, SEND_SIZE, id, 3, (0, 0));
        assert_eq!(
            status(&call(&port, SEND_PAYLOAD, id, 0x0067_6f6c, (0, 0))),
            SUCCESS
        );
        let size = call(&port, RECEIVE_SIZE, id, 0, (0, 0));
        assert_eq!(size[1] as usize, NO_REPLY.len());
        assert_eq!(status(&call(&port, CLOSE, id, 0, (0, 0))), SUCCESS);
        assert_eq!(status(&call(&port, RECEIVE_SIZE, id, 0, (0, 0))), 0);

        // A guest that restarted opens more than the table holds.
        for _ in 0..CHANNELS {
            assert_eq!(
                status(&call(&port, OPEN, 0, RPCI | COOKIE, (0, 0))),
                SUCCESS
            );
        }
        assert_eq!(status(&call(&port, RECEIVE_SIZE, 0, 0, cookies)), 0);
    }

    /// A session that stops reading is cut off instead of holding the
    /// sending vCPU, and the port connects again.
    #[test]
    fn a_session_that_stops_reading_is_cut_off() {
        let path = std::env::temp_dir().join(format!("thufur-vmport-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = thufur_platform::LocalListener::bind(&path).unwrap();
        let port = Vmport::new(&protocol::Vmport {
            session: Some(path.clone()),
        });
        let (_first, _) = listener.accept().unwrap();
        while port.0.stream.lock().unwrap().is_none() {
            thread::sleep(Duration::from_millis(10));
        }
        let request = Relay::Request {
            channel: 0,
            text: vec![0; MAX_MESSAGE],
        };
        let mut sent = 0;
        while port.0.relay(&request) {
            sent += 1;
            assert!(sent < 1000);
        }
        let (_second, _) = listener.accept().unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}
