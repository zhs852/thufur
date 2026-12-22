//! A host's USB device given to a machine through Linux's usbfs: the app
//! names the device's node, `/dev/bus/usb/BBB/DDD`, which this process
//! opens, through `thufur-helper` where the user may not. The device leaves
//! the host's drivers while the machine has it: its interfaces are claimed
//! from them at the open and after each configuration, and given back at
//! the close. Transfers are usbfs URBs; one thread starts them and runs the
//! calls that wait, and another reaps their completions, so the guest waits
//! on neither.
use crate::device::usb::{
    Packet, RUN, Run, Setup, Speed,
    passthrough::{Answer, Done, Failure, Gone, Host, Moved},
};
use std::{
    collections::HashMap,
    ffi::c_void,
    fs, io, mem,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// `struct usbdevfs_urb` with room for the packets of an isochronous one.
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut c_void,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    packets: i32,
    error_count: i32,
    signal: u32,
    context: *mut c_void,
    frames: [Frame; RUN],
}

const _: () = assert!(mem::offset_of!(Urb, frames) == 56);

/// `struct usbdevfs_iso_packet_desc`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Frame {
    length: u32,
    actual_length: u32,
    status: u32,
}

/// `struct usbdevfs_ioctl`, which passes an ioctl to an interface's driver.
#[repr(C)]
struct InterfaceIoctl {
    interface: i32,
    code: i32,
    data: *mut c_void,
}

/// `struct usbdevfs_disconnect_claim`.
#[repr(C)]
struct DisconnectClaim {
    interface: u32,
    flags: u32,
    driver: [u8; 256],
}

const SET_INTERFACE: libc::c_ulong = 0x8008_5504;
const SET_CONFIGURATION: libc::c_ulong = 0x8004_5505;
const SUBMIT: libc::c_ulong = 0x8038_550a;
const DISCARD: libc::c_ulong = 0x0000_550b;
const REAP: libc::c_ulong = 0x4008_550d;
const RELEASE: libc::c_ulong = 0x8004_5510;
const INTERFACE_IOCTL: libc::c_ulong = 0xc010_5512;
const CLEAR_HALT: libc::c_ulong = 0x8004_5515;
const CONNECT: i32 = 0x5517;
const DISCONNECT_CLAIM: libc::c_ulong = 0x8108_551b;
const GET_SPEED: libc::c_ulong = 0x0000_551f;
/// An isochronous URB right after the endpoint's last.
const ISO_ASAP: u32 = 2;
const ISOCHRONOUS: u8 = 0;
const CONTROL: u8 = 2;
const BULK: u8 = 3;
/// How often the reaping thread looks for its stop.
const STOP_POLL: Duration = Duration::from_millis(200);

/// Takes a URB back with the bytes its transfer moved.
type Finished = Box<dyn FnOnce(&Urb, Answer) + Send>;

/// A URB the kernel has, with its buffer and whom to tell.
struct Moving {
    urb: Urb,
    buffer: Vec<u8>,
    done: Finished,
}

// SAFETY: the URB's pointers name its own buffer, which moves with it.
unsafe impl Send for Moving {}

type Job = Box<dyn FnOnce(&Shared) + Send>;

struct Shared {
    file: OwnedFd,
    /// The URBs the kernel has, by the number in their context.
    moving: Mutex<HashMap<u64, Box<Moving>>>,
    next: AtomicU64,
    /// The interfaces claimed from the host's drivers.
    claimed: Mutex<Vec<u8>>,
    leaving: Mutex<Leaving>,
    stop: AtomicBool,
}

#[derive(Default)]
struct Leaving {
    gone: Option<Gone>,
    left: bool,
}

pub struct Accessory {
    shared: Arc<Shared>,
    speed: Speed,
    jobs: Option<mpsc::Sender<Job>>,
    threads: Vec<JoinHandle<()>>,
}

fn ioctl<T>(shared: &Shared, request: libc::c_ulong, argument: *mut T) -> io::Result<i32> {
    // SAFETY: every caller passes the argument its request reads or fills,
    // live for the call.
    let result = unsafe { libc::ioctl(shared.file.as_raw_fd(), request as _, argument) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

fn failure(error: &io::Error) -> Failure {
    match error.raw_os_error() {
        Some(libc::EPIPE) => Failure::Stall,
        Some(libc::ENODEV | libc::ESHUTDOWN) => Failure::Gone,
        _ => Failure::Error,
    }
}

impl Accessory {
    /// Opens the device whose usbfs node `representation` names.
    pub fn open(representation: &[u8]) -> Result<Arc<Self>, String> {
        let path = std::str::from_utf8(representation).map_err(|e| e.to_string())?;
        let shared = Arc::new(Shared {
            file: thufur_helper::usb(path)?,
            moving: Mutex::default(),
            next: AtomicU64::new(1),
            claimed: Mutex::default(),
            leaving: Mutex::default(),
            stop: AtomicBool::new(false),
        });
        let speed = match ioctl(&shared, GET_SPEED, ptr::null_mut::<c_void>()) {
            Ok(1) => Speed::Low,
            Ok(2) => Speed::Full,
            Ok(5 | 6) => Speed::Super,
            _ => Speed::High,
        };
        if let Some(value) = shared.configuration() {
            shared.claim(value);
        }
        let (jobs, received) = mpsc::channel::<Job>();
        let working = Arc::clone(&shared);
        let reaping = Arc::clone(&shared);
        let threads = vec![
            thread::Builder::new()
                .name("usb".into())
                .spawn(move || {
                    for job in received {
                        job(&working);
                    }
                })
                .map_err(|e| e.to_string())?,
            thread::Builder::new()
                .name("usb-reap".into())
                .spawn(move || reaping.reap())
                .map_err(|e| e.to_string())?,
        ];
        Ok(Arc::new(Self {
            shared,
            speed,
            jobs: Some(jobs),
            threads,
        }))
    }

    fn run(&self, job: impl FnOnce(&Shared) + Send + 'static) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Box::new(job));
        }
    }
}

impl Shared {
    /// The device's descriptors as usbfs gives them: the device's, then each
    /// configuration's whole set.
    fn descriptors(&self) -> Vec<u8> {
        let mut bytes = vec![0; 64 * 1024];
        // SAFETY: the buffer is live and its length is passed.
        let read = unsafe {
            libc::pread(
                self.file.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                0,
            )
        };
        bytes.truncate(read.max(0) as usize);
        bytes
    }

    /// The numbers of configuration `value`'s interfaces.
    fn interfaces(&self, value: u8) -> Vec<u8> {
        let bytes = self.descriptors();
        let mut at = 18;
        while at + 9 <= bytes.len() {
            let total = usize::from(u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]));
            let end = (at + total.max(9)).min(bytes.len());
            if bytes[at + 1] == 2 && bytes[at + 5] == value {
                let mut numbers = Vec::new();
                let mut inner = at;
                while inner + 2 <= end && bytes[inner] >= 2 {
                    if bytes[inner + 1] == 4
                        && inner + 2 < end
                        && !numbers.contains(&bytes[inner + 2])
                    {
                        numbers.push(bytes[inner + 2]);
                    }
                    inner += usize::from(bytes[inner]);
                }
                return numbers;
            }
            at = end;
        }
        Vec::new()
    }

    /// The configuration the device has now, from sysfs.
    fn configuration(&self) -> Option<u8> {
        let device = fs::metadata(format!("/proc/self/fd/{}", self.file.as_raw_fd())).ok()?;
        let (major, minor) = (libc::major(device.rdev()), libc::minor(device.rdev()));
        let value =
            fs::read_to_string(format!("/sys/dev/char/{major}:{minor}/bConfigurationValue"));
        value.ok()?.trim().parse().ok()
    }

    /// Takes configuration `value`'s interfaces from the host's drivers.
    fn claim(&self, value: u8) {
        let mut claimed = self.claimed.lock().unwrap();
        for interface in self.interfaces(value) {
            let mut claim = DisconnectClaim {
                interface: u32::from(interface),
                flags: 0,
                driver: [0; 256],
            };
            match ioctl(self, DISCONNECT_CLAIM, &mut claim) {
                Ok(_) => claimed.push(interface),
                Err(error) => crate::report::warning(
                    crate::report::Source::Vmm,
                    format!("A USB device's interface {interface}: {error}"),
                ),
            }
        }
    }

    /// Gives the claimed interfaces up; with `connect`, back to the host's
    /// drivers.
    fn release(&self, connect: bool) {
        for interface in mem::take(&mut *self.claimed.lock().unwrap()) {
            let mut number = u32::from(interface);
            let _ = ioctl(self, RELEASE, &mut number);
            if connect {
                let mut request = InterfaceIoctl {
                    interface: i32::from(interface),
                    code: CONNECT,
                    data: ptr::null_mut(),
                };
                let _ = ioctl(self, INTERFACE_IOCTL, &mut request);
            }
        }
    }

    fn configure(&self, value: u8) -> Answer {
        // usbfs refuses a configuration while any interface is claimed, its
        // own claims included.
        self.release(false);
        let mut chosen = i32::from(value);
        if let Err(error) = ioctl(self, SET_CONFIGURATION, &mut chosen) {
            return Err(failure(&error));
        }
        if value != 0 {
            self.claim(value);
        }
        Ok(Vec::new())
    }

    /// Gives the kernel a transfer of `buffer` on `endpoint`, in `packets` if
    /// it is isochronous, telling `done` from the reaping thread.
    fn submit(&self, kind: u8, endpoint: u8, buffer: Vec<u8>, packets: &[Packet], done: Finished) {
        let mut frames = [Frame::default(); RUN];
        for (frame, packet) in frames.iter_mut().zip(packets) {
            frame.length = packet.length as u32;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut moving = Box::new(Moving {
            urb: Urb {
                kind,
                endpoint,
                status: 0,
                flags: if kind == ISOCHRONOUS { ISO_ASAP } else { 0 },
                buffer: ptr::null_mut(),
                buffer_length: buffer.len() as i32,
                actual_length: 0,
                start_frame: 0,
                packets: packets.len() as i32,
                error_count: 0,
                signal: 0,
                context: ptr::without_provenance_mut(id as usize),
                frames,
            },
            buffer,
            done,
        });
        moving.urb.buffer = moving.buffer.as_mut_ptr().cast();
        let urb: *mut Urb = &mut moving.urb;
        // The URB stays in the map, at its place on the heap, until reaped.
        self.moving.lock().unwrap().insert(id, moving);
        if let Err(error) = ioctl(self, SUBMIT, urb) {
            if kind == ISOCHRONOUS {
                crate::report::warning(
                    crate::report::Source::Vmm,
                    format!("A USB device's isochronous transfer: {error}"),
                );
            }
            let refused = self.moving.lock().unwrap().remove(&id);
            if let Some(Moving { urb, done, .. }) = refused.map(|moving| *moving) {
                done(&urb, Err(failure(&error)));
            }
        }
    }

    /// Takes completed URBs and tells their owners, until the device stops
    /// or leaves; a departure fails what the kernel still had.
    fn reap(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            let mut ready = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: poll reads and fills one live pollfd.
            if unsafe { libc::poll(&mut ready, 1, STOP_POLL.as_millis() as i32) } <= 0 {
                continue;
            }
            loop {
                let mut urb: *mut Urb = ptr::null_mut();
                match ioctl(self, REAP, &mut urb) {
                    Ok(_) => self.finish(urb),
                    Err(error) if error.raw_os_error() == Some(libc::EAGAIN) => break,
                    Err(_) => {
                        self.left();
                        return;
                    }
                }
            }
            if ready.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
                self.left();
                return;
            }
        }
    }

    fn finish(&self, urb: *mut Urb) {
        // SAFETY: the kernel returns a URB this process submitted, which the
        // map still holds.
        let id = unsafe { (*urb).context }.addr() as u64;
        let Some(moving) = self.moving.lock().unwrap().remove(&id) else {
            return;
        };
        let Moving { urb, buffer, done } = *moving;
        let length = urb.actual_length.max(0) as usize;
        let answer = match -urb.status {
            // The packets keep their places in the buffer.
            0 if urb.kind == ISOCHRONOUS => Ok(buffer),
            0 => {
                // A control transfer's buffer starts with its setup packet.
                let start = if urb.kind == CONTROL { 8 } else { 0 };
                let end = (start + length).min(buffer.len());
                Ok(buffer[start.min(end)..end].to_vec())
            }
            errno => Err(failure(&io::Error::from_raw_os_error(errno))),
        };
        done(&urb, answer);
    }

    /// Tells the watcher the device left and fails the transfers left.
    fn left(&self) {
        let gone = {
            let mut leaving = self.leaving.lock().unwrap();
            leaving.left = true;
            leaving.gone.take()
        };
        if let Some(gone) = gone {
            gone();
        }
        let moving = mem::take(&mut *self.moving.lock().unwrap());
        for (_, moving) in moving {
            let Moving { urb, done, .. } = *moving;
            done(&urb, Err(Failure::Gone));
        }
    }
}

impl Host for Accessory {
    fn speed(&self) -> Speed {
        self.speed
    }

    fn control(&self, setup: Setup, data: Vec<u8>, done: Done) {
        self.run(move |shared| {
            let mut buffer = Vec::with_capacity(8 + usize::from(setup.length));
            buffer.extend_from_slice(&[setup.request_type, setup.request]);
            buffer.extend_from_slice(&setup.value.to_le_bytes());
            buffer.extend_from_slice(&setup.index.to_le_bytes());
            buffer.extend_from_slice(&setup.length.to_le_bytes());
            // The device may move as many bytes as the request names,
            // whatever room the guest's transfer gave.
            let mut data = data;
            data.resize(usize::from(setup.length), 0);
            buffer.extend_from_slice(&data);
            shared.submit(CONTROL, 0, buffer, &[], Box::new(|_, answer| done(answer)));
        });
    }

    /// usbfs turns a bulk URB on an interrupt endpoint into an interrupt one.
    fn transfer(&self, address: u8, data: Vec<u8>, done: Done) {
        self.run(move |shared| {
            shared.submit(BULK, address, data, &[], Box::new(|_, answer| done(answer)));
        });
    }

    fn queue(&self, address: u8, run: Run, moved: Moved) {
        self.run(move |shared| {
            let Run { data, mut packets } = run;
            let sent = packets.clone();
            let done = Box::new(move |urb: &Urb, answer: Answer| {
                let Ok(data) = answer else {
                    return;
                };
                for (packet, frame) in packets.iter_mut().zip(&urb.frames) {
                    let length = (frame.actual_length as usize).min(packet.length);
                    packet.moved = (frame.status == 0).then_some(length);
                }
                moved(Run { data, packets });
            });
            shared.submit(ISOCHRONOUS, address, data, &sent, done);
        });
    }

    fn configure(&self, value: u8, done: Done) {
        self.run(move |shared| done(shared.configure(value)));
    }

    fn select(&self, interface: u8, alternate: u8, done: Done) {
        self.run(move |shared| {
            let mut setting = [u32::from(interface), u32::from(alternate)];
            done(match ioctl(shared, SET_INTERFACE, &mut setting) {
                Ok(_) => Ok(Vec::new()),
                Err(error) => Err(failure(&error)),
            });
        });
    }

    fn clear_halt(&self, address: u8, done: Done) {
        self.run(move |shared| {
            let mut endpoint = u32::from(address);
            done(match ioctl(shared, CLEAR_HALT, &mut endpoint) {
                Ok(_) => Ok(Vec::new()),
                Err(error) => Err(failure(&error)),
            });
        });
    }

    /// The kernel completes the discarded URBs, which the reaping thread
    /// then answers.
    fn abort(&self, address: u8) {
        let mut moving = self.shared.moving.lock().unwrap();
        for urb in moving.values_mut().filter(|m| m.urb.endpoint == address) {
            let _ = ioctl(&self.shared, DISCARD, &mut urb.urb);
        }
    }

    fn watch(&self, gone: Gone) {
        let mut leaving = self.shared.leaving.lock().unwrap();
        if leaving.left {
            drop(leaving);
            self.run(move |_| gone());
        } else {
            leaving.gone = Some(gone);
        }
    }
}

/// Stops both threads, then gives the interfaces back to the host's drivers;
/// closing the node ends the transfers the kernel still has.
impl Drop for Accessory {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.jobs = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.shared.release(true);
    }
}
