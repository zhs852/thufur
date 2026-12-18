//! The Mac's resolver, mDNSResponder, through libSystem's DNS Service
//! Discovery client: one record query at a time, whose answers arrive on a
//! socket the caller polls.
use super::{Record, Results, encode};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    os::fd::RawFd,
};

const MORE_COMING: u32 = 0x1;
const ADD: u32 = 0x2;
const RETURN_INTERMEDIATES: u32 = 0x1000;
const ANSWERED_FROM_CACHE: u32 = 0x4000_0000;
const NO_ERROR: i32 = 0;
const NO_SUCH_NAME: i32 = -65538;
const NO_SUCH_RECORD: i32 = -65554;

type Reference = *mut c_void;
type Reply = extern "C" fn(
    Reference,
    u32,
    u32,
    i32,
    *const c_char,
    u16,
    u16,
    u16,
    *const c_void,
    u32,
    *mut c_void,
);

unsafe extern "C" {
    fn DNSServiceQueryRecord(
        reference: *mut Reference,
        flags: u32,
        interface: u32,
        name: *const c_char,
        kind: u16,
        class: u16,
        reply: Reply,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(reference: Reference) -> c_int;
    fn DNSServiceProcessResult(reference: Reference) -> i32;
    fn DNSServiceRefDeallocate(reference: Reference);
}

impl Record {
    fn same(&self, other: &Self) -> bool {
        self.name.eq_ignore_ascii_case(&other.name)
            && (self.kind, self.class, &self.data) == (other.kind, other.class, &other.data)
    }
}

pub struct Lookup {
    reference: Reference,
    results: Box<Results>,
}

// SAFETY: the reference is used only through `&mut self` or for its socket,
// by whichever thread owns the lookup.
unsafe impl Send for Lookup {}

impl Lookup {
    /// Asks for the `kind` records of class `class` at `name`, escaped as
    /// the resolver writes names.
    pub fn start(name: &str, kind: u16, class: u16) -> io::Result<Self> {
        let name = CString::new(name).map_err(|_| io::ErrorKind::InvalidInput)?;
        let mut results = Box::<Results>::default();
        let mut reference = std::ptr::null_mut();
        // SAFETY: the name outlives the call, and the context is the boxed
        // results, which outlive the reference: drop deallocates it before
        // dropping them.
        let status = unsafe {
            DNSServiceQueryRecord(
                &mut reference,
                RETURN_INTERMEDIATES,
                0,
                name.as_ptr(),
                kind,
                class,
                reply,
                (&raw mut *results).cast(),
            )
        };
        if status != NO_ERROR {
            return Err(io::Error::other(format!("DNSServiceQueryRecord {status}")));
        }
        Ok(Self { reference, results })
    }

    /// The socket that becomes readable as the resolver answers.
    pub fn fd(&self) -> RawFd {
        // SAFETY: the reference is live until the lookup drops.
        unsafe { DNSServiceRefSockFD(self.reference) }
    }

    /// Takes the answers waiting on the socket, without blocking.
    pub fn read(&mut self) -> &Results {
        // Each call reads one answer and blocks without one, so it runs only
        // while the socket has one waiting.
        while !self.results.failed && readable(self.fd()) {
            // SAFETY: the reference is live, and the callback writes to the
            // boxed results only during this call.
            if unsafe { DNSServiceProcessResult(self.reference) } != NO_ERROR {
                self.results.failed = true;
            }
        }
        &self.results
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        // SAFETY: deallocated once; no callback runs afterwards.
        unsafe { DNSServiceRefDeallocate(self.reference) }
    }
}

fn readable(fd: RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one descriptor, which the call only reads and reports on.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 && poll.revents & libc::POLLIN != 0 }
}

extern "C" fn reply(
    _: Reference,
    flags: u32,
    _: u32,
    error: i32,
    name: *const c_char,
    kind: u16,
    class: u16,
    length: u16,
    data: *const c_void,
    ttl: u32,
    context: *mut c_void,
) {
    // SAFETY: the context is the lookup's boxed results, which nothing else
    // borrows while the resolver calls back.
    let results = unsafe { &mut *context.cast::<Results>() };
    results.more = flags & MORE_COMING != 0;
    match error {
        NO_ERROR if !name.is_null() => {
            let data = match length {
                0 => &[][..],
                // SAFETY: the resolver passes `length` bytes, valid for the
                // call.
                _ => unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length.into()) },
            };
            // SAFETY: a NUL-terminated name, valid for the call.
            let name = unsafe { CStr::from_ptr(name) };
            let Some(name) = encode(name.to_bytes()) else {
                results.failed = true;
                return;
            };
            let record = Record {
                name,
                kind,
                class,
                ttl,
                data: data.to_vec(),
            };
            // A removal withdraws a record, as when its time ran out meanwhile.
            if flags & ADD != 0 {
                results.records.push(record);
            } else {
                results.records.retain(|held| !held.same(&record));
            }
        }
        NO_SUCH_NAME | NO_SUCH_RECORD => {
            results.negative = Some(flags & ANSWERED_FROM_CACHE != 0);
        }
        _ => results.failed = true,
    }
}
