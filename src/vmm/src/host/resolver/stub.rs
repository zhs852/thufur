//! Linux: the C library's stub resolver, `res_query`, on a thread of its
//! own per lookup, which signals a socket the caller polls once it has the
//! whole answer. With systemd-resolved behind `/etc/resolv.conf`, that
//! carries split DNS, VPN resolvers and `/etc/hosts`.
use super::Results;
use std::{
    ffi::{CString, c_char, c_int},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{self, Receiver},
    thread,
};

const HOST_NOT_FOUND: c_int = 1;
const NO_DATA: c_int = 4;

unsafe extern "C" {
    fn res_query(
        name: *const c_char,
        class: c_int,
        kind: c_int,
        answer: *mut u8,
        length: c_int,
    ) -> c_int;
    fn __h_errno_location() -> *mut c_int;
}

pub struct Lookup {
    signal: UnixStream,
    answer: Receiver<Results>,
    results: Results,
}

impl Lookup {
    /// Asks for the `kind` records of class `class` at `name`, escaped as
    /// the resolver writes names.
    pub fn start(name: &str, kind: u16, class: u16) -> io::Result<Self> {
        let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
        let (signal, done) = UnixStream::pair()?;
        signal.set_nonblocking(true)?;
        let (send, answer) = mpsc::channel();
        thread::Builder::new()
            .name("resolver".into())
            .spawn(move || {
                let _ = send.send(query(&name, kind, class));
                let _ = (&done).write_all(&[0]);
            })?;
        Ok(Self {
            signal,
            answer,
            results: Results::default(),
        })
    }

    /// The socket that becomes readable as the resolver answers.
    pub fn fd(&self) -> RawFd {
        self.signal.as_raw_fd()
    }

    /// Takes the answer if it came, without blocking.
    pub fn read(&mut self) -> &Results {
        if let Ok(results) = self.answer.try_recv() {
            self.results = results;
            let _ = (&self.signal).read(&mut [0]);
        }
        &self.results
    }
}

fn query(name: &CString, kind: u16, class: u16) -> Results {
    let mut answer = vec![0u8; usize::from(u16::MAX)];
    // SAFETY: The name is NUL-terminated and the buffer holds `length`
    // bytes; glibc and musl keep the resolver's state per thread.
    let length = unsafe {
        res_query(
            name.as_ptr(),
            class.into(),
            kind.into(),
            answer.as_mut_ptr(),
            answer.len() as c_int,
        )
    };
    let Ok(length) = usize::try_from(length) else {
        // SAFETY: The location is this thread's.
        let error = unsafe { *__h_errno_location() };
        return match error {
            HOST_NOT_FOUND | NO_DATA => Results {
                negative: Some(false),
                ..Results::default()
            },
            _ => Results {
                failed: true,
                ..Results::default()
            },
        };
    };
    super::wire::response(&answer[..length.min(answer.len())])
}
