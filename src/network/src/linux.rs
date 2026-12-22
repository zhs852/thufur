//! Bridging on Linux: a TAP device on one of the host's bridges carries the
//! guest's frames, made by `thufur-helper` where this process may not. A
//! Linux bridge joins the interfaces its administrator put on it, so the
//! interfaces offered are the host's bridges, and an automatic bridge is the
//! one the default route leaves through.
use super::Bridged;
use std::{
    fs, io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::net::UnixDatagram,
    },
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How often each relay thread looks for its stop.
const STOP_POLL: Duration = Duration::from_millis(200);
/// How often the bridge's link is read for the guest's cable.
const LINK_POLL: Duration = Duration::from_secs(2);
/// Above any frame an adapter makes.
const FRAME: usize = 64 * 1024;

/// Told whether the guest's cable is in, as the bridge's link goes and comes.
type Report = Box<dyn Fn(bool) + Send>;

pub fn interfaces() -> Vec<String> {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut bridges: Vec<String> = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| thufur_helper::is_bridge(name))
        .collect();
    bridges.sort();
    bridges
}

/// The bridge the default IPv4 route leaves through, or else the first.
fn automatic() -> Option<String> {
    let bridges = interfaces();
    let routes = fs::read_to_string("/proc/net/route").unwrap_or_default();
    let default = routes.lines().skip(1).find_map(|line| {
        let mut fields = line.split_whitespace();
        let interface = fields.next()?;
        (fields.next()? == "00000000").then(|| interface.to_owned())
    });
    default
        .filter(|name| bridges.contains(name))
        .or_else(|| bridges.into_iter().next())
}

fn carrier(bridge: &str) -> bool {
    fs::read_to_string(format!("/sys/class/net/{bridge}/carrier")).is_ok_and(|s| s.trim() == "1")
}

pub struct Bridge {
    mac: [u8; 6],
    bridge: String,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<Option<Report>>>,
    threads: Vec<JoinHandle<()>>,
}

impl Bridged for Bridge {
    fn start(
        interface: Option<&str>,
        id: &Uuid,
        local: &Path,
        peer: &Path,
    ) -> Result<Self, String> {
        let bridge = match interface {
            Some(name) => name.to_owned(),
            None => automatic().ok_or(
                "This computer has no network bridge. Make one, for example in NetworkManager, \
                 to bridge a virtual machine.",
            )?,
        };
        let (tap, _) = thufur_helper::tap(&bridge)?;
        let tap = Arc::new(tap);
        match fs::remove_file(local) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.to_string()),
            _ => {}
        }
        let socket = UnixDatagram::bind(local).map_err(|e| e.to_string())?;
        socket
            .set_read_timeout(Some(STOP_POLL))
            .map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let report: Arc<Mutex<Option<Report>>> = Arc::default();
        let outward = {
            let (socket, tap, stop) = (socket.try_clone(), Arc::clone(&tap), Arc::clone(&stop));
            let socket = socket.map_err(|e| e.to_string())?;
            thread::Builder::new()
                .name("bridge-out".into())
                .spawn(move || to_bridge(&socket, &tap, &stop))
                .map_err(|e| e.to_string())?
        };
        let inward = {
            let (tap, stop, report) = (tap, Arc::clone(&stop), Arc::clone(&report));
            let (peer, bridge) = (peer.to_path_buf(), bridge.clone());
            thread::Builder::new()
                .name("bridge-in".into())
                .spawn(move || to_guest(&socket, &peer, &tap, &bridge, &stop, &report))
                .map_err(|e| e.to_string())?
        };
        Ok(Self {
            mac: thufur_platform::guest_mac(id.as_bytes()),
            bridge,
            stop,
            report,
            threads: vec![outward, inward],
        })
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn on_link(&self, report: impl Fn(bool) + Send + 'static) {
        report(carrier(&self.bridge));
        *self.report.lock().unwrap() = Some(Box::new(report));
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Writes the VMM's frames to the TAP device.
fn to_bridge(socket: &UnixDatagram, tap: &OwnedFd, stop: &AtomicBool) {
    let mut frame = vec![0; FRAME];
    while !stop.load(Ordering::Relaxed) {
        let Ok(size) = socket.recv(&mut frame) else {
            continue;
        };
        // SAFETY: the frame's first `size` bytes are initialized and live.
        // A frame the device refuses is lost, as on a wire.
        unsafe { libc::write(tap.as_raw_fd(), frame.as_ptr().cast(), size) };
    }
}

/// Sends the bridge's frames to the VMM's socket at `peer`, and tells the
/// guest when the bridge's link goes and comes back.
fn to_guest(
    socket: &UnixDatagram,
    peer: &Path,
    tap: &OwnedFd,
    bridge: &str,
    stop: &AtomicBool,
    report: &Mutex<Option<Report>>,
) {
    let mut frame = vec![0u8; FRAME];
    let mut link = carrier(bridge);
    let mut checked = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if checked.elapsed() >= LINK_POLL {
            checked = Instant::now();
            let now = carrier(bridge);
            if now != link {
                link = now;
                if let Some(report) = &*report.lock().unwrap() {
                    report(now);
                }
            }
        }
        let mut ready = libc::pollfd {
            fd: tap.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll reads and fills one live pollfd.
        if unsafe { libc::poll(&mut ready, 1, STOP_POLL.as_millis() as i32) } <= 0 {
            continue;
        }
        // SAFETY: the frame buffer is live and FRAME bytes long.
        let size = unsafe { libc::read(tap.as_raw_fd(), frame.as_mut_ptr().cast(), FRAME) };
        if size > 0 {
            // The VMM may not have bound yet or may be full; the frame is
            // lost then, as on a wire.
            let _ = socket.send_to(&frame[..size as usize], peer);
        }
    }
}
