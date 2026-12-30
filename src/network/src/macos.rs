//! vmnet bridging requires Apple's networking entitlement (app) or root (CLI).
//! With the entitlement, vmnet refuses a guest-chosen MAC and assigns one keyed
//! by the machine's UUID, keeping it stable across starts.
use super::Bridged;
use block2::{Block, RcBlock};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use rustix::net::sockopt;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

type Object = *mut c_void;

const SUCCESS: u32 = 1000;
const BRIDGED_MODE: u64 = 1002;
const PACKETS_AVAILABLE: u32 = 1;
/// Room for a burst of frames from the guest.
const RECEIVE_BUFFER: usize = 2 * 1024 * 1024;
const SEND_BUFFER: usize = 64 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// `shutdown` does not wake a datagram `recv`, and the socket directory may
/// already be gone.
const STOP_POLL: Duration = Duration::from_millis(200);
const ORDER: &str = "Setup:/Network/Global/IPv4";
const SERVICES: [&str; 3] = [
    "Setup:/Network/Service/[^/]+",
    "Setup:/Network/Service/[^/]+/Interface",
    "State:/Network/Interface/[^/]+/Link",
];
/// How long a guest's cable stays out when its bridge moves, so that it
/// sees the network change rather than a blip it may ignore.
const UNPLUGGED: Duration = Duration::from_secs(5);

#[repr(C)]
struct Vector {
    base: *mut c_void,
    length: usize,
}

#[repr(C)]
struct Packet {
    size: usize,
    vectors: *mut Vector,
    count: u32,
    flags: u32,
}

#[link(name = "vmnet", kind = "framework")]
unsafe extern "C" {
    static vmnet_operation_mode_key: *const c_char;
    static vmnet_shared_interface_name_key: *const c_char;
    static vmnet_interface_id_key: *const c_char;
    static vmnet_mac_address_key: *const c_char;
    static vmnet_max_packet_size_key: *const c_char;

    fn vmnet_copy_shared_interface_list() -> Object;
    fn vmnet_start_interface(
        description: Object,
        queue: Object,
        handler: &Block<dyn Fn(u32, Object)>,
    ) -> Object;
    fn vmnet_interface_set_event_callback(
        interface: Object,
        events: u32,
        queue: Object,
        callback: Option<&Block<dyn Fn(u32, Object)>>,
    ) -> u32;
    fn vmnet_read(interface: Object, packets: *mut Packet, count: *mut c_int) -> u32;
    fn vmnet_write(interface: Object, packets: *mut Packet, count: *mut c_int) -> u32;
    fn vmnet_stop_interface(interface: Object, queue: Object, handler: &Block<dyn Fn(u32)>) -> u32;
}

unsafe extern "C" {
    fn xpc_dictionary_create(
        keys: *const *const c_char,
        values: *const Object,
        count: usize,
    ) -> Object;
    fn xpc_dictionary_set_uint64(dictionary: Object, key: *const c_char, value: u64);
    fn xpc_dictionary_set_uuid(dictionary: Object, key: *const c_char, value: *const u8);
    fn xpc_dictionary_set_string(dictionary: Object, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_get_uint64(dictionary: Object, key: *const c_char) -> u64;
    fn xpc_dictionary_get_string(dictionary: Object, key: *const c_char) -> *const c_char;
    fn xpc_array_get_count(array: Object) -> usize;
    fn xpc_array_get_string(array: Object, index: usize) -> *const c_char;
    fn xpc_release(object: Object);
    fn dispatch_queue_create(label: *const c_char, attributes: Object) -> Object;
    fn dispatch_release(object: Object);
}

pub fn interfaces() -> Vec<String> {
    // SAFETY: the list is released once its strings, which it owns, are copied.
    unsafe {
        let list = vmnet_copy_shared_interface_list();
        if list.is_null() {
            return Vec::new();
        }
        let names = (0..xpc_array_get_count(list))
            .map(|index| xpc_array_get_string(list, index))
            .filter(|name| !name.is_null())
            .map(|name| CStr::from_ptr(name).to_string_lossy().into_owned())
            .collect();
        xpc_release(list);
        names
    }
}

#[derive(Debug)]
struct Service {
    device: String,
    active: bool,
}

fn services() -> Vec<Service> {
    let keys = CFArray::from_retained_objects(&[CFString::from_static_str(ORDER)]);
    let patterns = CFArray::from_retained_objects(&SERVICES.map(CFString::from_static_str));
    // SAFETY: a null store reads through the process's own session, and Copy
    // returns a +1 reference or null.
    let Some(all) = (unsafe {
        SCDynamicStoreCopyMultiple(std::ptr::null(), Some(&keys), Some(&patterns))
            .map(|all| CFRetained::from_raw(all))
    }) else {
        return Vec::new();
    };
    let entry = |key: &str| dictionary(all.get(&CFString::from_str(key))?);
    let Some(order) = entry(ORDER)
        .and_then(|order| order.get(&CFString::from_static_str("ServiceOrder")))
        .and_then(|order| order.downcast::<CFArray>().ok())
    else {
        return Vec::new();
    };
    // SAFETY: a property list's array holds CF objects, whose types the loop
    // checks.
    let order = unsafe { order.cast_unchecked::<CFType>() };
    order
        .iter()
        .filter_map(|id| {
            let id = id.downcast::<CFString>().ok()?.to_string();
            let service = entry(&format!("Setup:/Network/Service/{id}"))?;
            if service
                .get(&CFString::from_static_str("__INACTIVE__"))
                .is_some()
            {
                return None;
            }
            let device = entry(&format!("Setup:/Network/Service/{id}/Interface"))?
                .get(&CFString::from_static_str("DeviceName"))?
                .downcast::<CFString>()
                .ok()?
                .to_string();
            let active = entry(&format!("State:/Network/Interface/{device}/Link"))
                .and_then(|link| link.get(&CFString::from_static_str("Active")))
                .and_then(|active| active.downcast::<CFBoolean>().ok())
                .is_some_and(|active| active.as_bool());
            Some(Service { device, active })
        })
        .collect()
}

fn dictionary(value: CFRetained<CFType>) -> Option<CFRetained<CFDictionary<CFString, CFType>>> {
    let value = value.downcast::<CFDictionary>().ok()?;
    // SAFETY: System Configuration's dictionaries are keyed by strings.
    Some(unsafe { value.cast_unchecked::<CFString, CFType>() }.into())
}

fn choose(services: &[Service], offered: &[String]) -> Option<String> {
    services
        .iter()
        .find(|service| service.active && offered.contains(&service.device))
        .map(|service| service.device.clone())
}

pub fn automatic() -> Option<String> {
    choose(&services(), &interfaces())
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

struct Parameters {
    packet_size: usize,
    mac: Option<[u8; 6]>,
}

struct Interface {
    handle: Object,
    queue: Object,
}

// SAFETY: vmnet's calls take the interface from any thread, and the queue is
// only passed back to it.
unsafe impl Send for Interface {}

impl Interface {
    fn start(name: &str, id: &Uuid) -> Result<(Self, [u8; 6], usize), String> {
        let name_c = CString::new(name).map_err(|e| e.to_string())?;
        let (reply, replied) = mpsc::channel();
        let handler = RcBlock::new(move |status: u32, parameters: Object| {
            let reported = (status == SUCCESS).then(|| {
                // SAFETY: vmnet passes its parameters to a successful start,
                // and the address they hold is read before this returns.
                unsafe {
                    let mac = xpc_dictionary_get_string(parameters, vmnet_mac_address_key);
                    Parameters {
                        packet_size: xpc_dictionary_get_uint64(
                            parameters,
                            vmnet_max_packet_size_key,
                        ) as usize,
                        mac: (!mac.is_null())
                            .then(|| CStr::from_ptr(mac).to_str().ok().and_then(parse_mac))
                            .flatten(),
                    }
                }
            });
            let _ = reply.send((status, reported));
        });
        // SAFETY: the keys and values outlive the calls, the queue and the
        // description are released here or kept by the interface, and vmnet
        // copies the handler.
        unsafe {
            let description = xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0);
            xpc_dictionary_set_uint64(description, vmnet_operation_mode_key, BRIDGED_MODE);
            xpc_dictionary_set_string(
                description,
                vmnet_shared_interface_name_key,
                name_c.as_ptr(),
            );
            xpc_dictionary_set_uuid(description, vmnet_interface_id_key, id.as_bytes().as_ptr());
            let queue =
                dispatch_queue_create(c"moe.zhs.thufur.bridge".as_ptr(), std::ptr::null_mut());
            let handle = vmnet_start_interface(description, queue, &handler);
            xpc_release(description);
            if handle.is_null() {
                dispatch_release(queue);
                return Err(format!("Cannot bridge to {name}."));
            }
            let interface = Self { handle, queue };
            match replied.recv_timeout(REPLY_TIMEOUT) {
                Ok((
                    SUCCESS,
                    Some(Parameters {
                        packet_size,
                        mac: Some(mac),
                    }),
                )) => Ok((interface, mac, packet_size)),
                Ok((SUCCESS, _)) => {
                    drop(interface);
                    Err(format!("Cannot bridge to {name}: vmnet gave no address."))
                }
                Ok((status, _)) => {
                    drop(interface);
                    Err(format!("Cannot bridge to {name}: vmnet error {status}."))
                }
                Err(_) => {
                    drop(interface);
                    Err(format!("Cannot bridge to {name}: vmnet did not answer."))
                }
            }
        }
    }

    fn read(handle: Object, frame: &mut [u8]) -> Option<usize> {
        Self::packet(vmnet_read, handle, frame)
    }

    /// A frame vmnet refuses is lost, as on a wire.
    fn write(&self, frame: &mut [u8]) {
        Self::packet(vmnet_write, self.handle, frame);
    }

    fn packet(
        call: unsafe extern "C" fn(Object, *mut Packet, *mut c_int) -> u32,
        handle: Object,
        frame: &mut [u8],
    ) -> Option<usize> {
        let mut vector = Vector {
            base: frame.as_mut_ptr().cast(),
            length: frame.len(),
        };
        let mut packet = Packet {
            size: frame.len(),
            vectors: &raw mut vector,
            count: 1,
            flags: 0,
        };
        let mut count: c_int = 1;
        // SAFETY: the description and its vector name `frame`, live for the call.
        let status = unsafe { call(handle, &raw mut packet, &raw mut count) };
        (status == SUCCESS && count == 1).then_some(packet.size)
    }
}

impl Drop for Interface {
    fn drop(&mut self) {
        let (reply, replied) = mpsc::channel();
        let handler = RcBlock::new(move |_status: u32| {
            let _ = reply.send(());
        });
        // SAFETY: the interface is stopped once, and the queue released after
        // its last event.
        unsafe {
            vmnet_interface_set_event_callback(
                self.handle,
                PACKETS_AVAILABLE,
                std::ptr::null_mut(),
                None,
            );
            if vmnet_stop_interface(self.handle, self.queue, &handler) == SUCCESS {
                let _ = replied.recv_timeout(REPLY_TIMEOUT);
            }
            dispatch_release(self.queue);
        }
    }
}

struct Link {
    name: String,
    interface: Interface,
    mac: [u8; 6],
}

impl Link {
    fn open(name: &str, id: &Uuid, socket: &UnixDatagram, peer: &Path) -> Result<Self, String> {
        let (interface, mac, packet_size) = Interface::start(name, id)?;
        let sender = socket.try_clone().map_err(|e| e.to_string())?;
        let peer = peer.to_path_buf();
        let handle = interface.handle;
        let buffer = Mutex::new(vec![0; packet_size.max(1)]);
        let packets = RcBlock::new(move |_event: u32, _details: Object| {
            let mut frame = buffer.lock().unwrap();
            while let Some(size) = Interface::read(handle, &mut frame) {
                // The VMM may not have bound yet or may be full; a frame is
                // lost then, as on a wire.
                let _ = sender.send_to(&frame[..size], &peer);
            }
        });
        // SAFETY: vmnet copies the callback, which ends with the interface.
        let status = unsafe {
            vmnet_interface_set_event_callback(
                interface.handle,
                PACKETS_AVAILABLE,
                interface.queue,
                Some(&packets),
            )
        };
        if status != SUCCESS {
            return Err(format!("Cannot bridge to {name}: vmnet error {status}."));
        }
        Ok(Self {
            name: name.to_owned(),
            interface,
            mac,
        })
    }
}

struct Relay {
    state: Mutex<RelayState>,
    /// Keeps one move at a time, since vmnet starts one interface for a
    /// machine's ID at a time.
    moving: Mutex<()>,
    id: Uuid,
    socket: UnixDatagram,
    peer: PathBuf,
    mac: [u8; 6],
    report: Mutex<Option<Report>>,
}

type Report = Box<dyn Fn(bool) + Send>;

struct RelayState {
    link: Option<Link>,
    unplugged: Option<Instant>,
    /// The bridge stopped; a move under way ends its link at once.
    ended: bool,
}

impl Relay {
    fn send(&self, frame: &mut [u8]) {
        if let Some(link) = &self.state.lock().unwrap().link {
            link.interface.write(frame);
        }
    }

    fn report(&self, plugged: bool) {
        if let Some(report) = &*self.report.lock().unwrap() {
            report(plugged);
        }
    }

    fn follow(&self) {
        let _moving = self.moving.lock().unwrap();
        let target = automatic();
        let current = {
            let state = self.state.lock().unwrap();
            if state.ended {
                return;
            }
            state.link.as_ref().map(|link| link.name.clone())
        };
        if current == target {
            return;
        }
        // The old link stops outside the lock, which the VMM's frames take.
        let old = {
            let mut state = self.state.lock().unwrap();
            let old = state.link.take();
            if old.is_some() {
                state.unplugged = Some(Instant::now());
            }
            old
        };
        if let Some(old) = old {
            drop(old);
            self.report(false);
        }
        let Some(target) = target else { return };
        // The address follows the ID, so the guest's adapter keeps it; were
        // it another, the guest stays unplugged until the next change.
        let Some(link) = Link::open(&target, &self.id, &self.socket, &self.peer)
            .ok()
            .filter(|link| link.mac == self.mac)
        else {
            return;
        };
        let unplugged = {
            let mut state = self.state.lock().unwrap();
            if state.ended {
                return;
            }
            state.link = Some(link);
            state.unplugged
        };
        // However briefly the network went, the guest's cable stays out
        // long enough for it to notice.
        if let Some(unplugged) = unplugged {
            thread::sleep(UNPLUGGED.saturating_sub(unplugged.elapsed()));
        }
        self.report(true);
    }

    fn end(&self) {
        let link = {
            let mut state = self.state.lock().unwrap();
            state.ended = true;
            state.link.take()
        };
        drop(link);
    }
}

#[repr(C)]
struct StoreContext {
    version: isize,
    info: *const c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
}

type StoreCallout = unsafe extern "C" fn(store: &CFType, changed: &CFType, info: *const c_void);

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCreate(
        allocator: *const c_void,
        name: &CFString,
        callout: Option<StoreCallout>,
        context: *mut StoreContext,
    ) -> Option<NonNull<CFType>>;
    fn SCDynamicStoreSetNotificationKeys(
        store: &CFType,
        keys: Option<&CFArray<CFString>>,
        patterns: Option<&CFArray<CFString>>,
    ) -> u8;
    fn SCDynamicStoreSetDispatchQueue(store: &CFType, queue: Object) -> u8;
    fn SCDynamicStoreCopyMultiple(
        store: *const CFType,
        keys: Option<&CFArray<CFString>>,
        patterns: Option<&CFArray<CFString>>,
    ) -> Option<NonNull<CFDictionary<CFString, CFType>>>;
}

struct Watch {
    store: CFRetained<CFType>,
    queue: Object,
}

// SAFETY: the store is only told to stop, and the queue released, on drop;
// nothing reaches either through a shared reference.
unsafe impl Send for Watch {}
// SAFETY: as above.
unsafe impl Sync for Watch {}

impl Watch {
    fn start(relay: &Arc<Relay>) -> Result<Self, String> {
        unsafe extern "C" fn retain(info: *const c_void) -> *const c_void {
            // SAFETY: `info` is a relay the store holds a reference to.
            unsafe { Arc::increment_strong_count(info.cast::<Relay>()) };
            info
        }
        unsafe extern "C" fn release(info: *const c_void) {
            // SAFETY: as above, giving that reference back.
            unsafe { Arc::decrement_strong_count(info.cast::<Relay>()) };
        }
        unsafe extern "C" fn changed(_store: &CFType, _keys: &CFType, info: *const c_void) {
            // SAFETY: as above, alive while the store calls out.
            unsafe { &*info.cast::<Relay>() }.follow();
        }

        let failed = || "Cannot watch the Mac's network interfaces.".to_string();
        let mut context = StoreContext {
            version: 0,
            info: Arc::as_ptr(relay).cast(),
            retain: Some(retain),
            release: Some(release),
            copy_description: None,
        };
        let keys = CFArray::from_retained_objects(&[CFString::from_static_str(ORDER)]);
        let patterns = CFArray::from_retained_objects(&SERVICES.map(CFString::from_static_str));
        // SAFETY: the store retains the relay through the context it copies;
        // Create returns a +1 reference or null.
        let store = unsafe {
            SCDynamicStoreCreate(
                std::ptr::null(),
                &CFString::from_static_str("moe.zhs.thufur.bridge"),
                Some(changed),
                &raw mut context,
            )
            .map(|store| CFRetained::from_raw(store))
        }
        .ok_or_else(failed)?;
        // SAFETY: the queue is released once the store lets it go.
        unsafe {
            let queue = dispatch_queue_create(
                c"moe.zhs.thufur.bridge.watch".as_ptr(),
                std::ptr::null_mut(),
            );
            let watch = Self { store, queue };
            if SCDynamicStoreSetNotificationKeys(&watch.store, Some(&keys), Some(&patterns)) == 0
                || SCDynamicStoreSetDispatchQueue(&watch.store, queue) == 0
            {
                return Err(failed());
            }
            Ok(watch)
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: the store calls out no more once off its queue.
        unsafe {
            SCDynamicStoreSetDispatchQueue(&self.store, std::ptr::null_mut());
            dispatch_release(self.queue);
        }
    }
}

pub struct Bridge {
    relay: Arc<Relay>,
    watch: Option<Watch>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Bridged for Bridge {
    fn start(
        interface: Option<&str>,
        id: &Uuid,
        local: &Path,
        peer: &Path,
    ) -> Result<Self, String> {
        let name = match interface {
            Some(name) => name.to_owned(),
            None => automatic().ok_or("This Mac has no network interface to bridge to.")?,
        };
        let socket = UnixDatagram::bind(local).map_err(|e| e.to_string())?;
        sockopt::set_socket_recv_buffer_size(&socket, RECEIVE_BUFFER)
            .and_then(|()| sockopt::set_socket_send_buffer_size(&socket, SEND_BUFFER))
            .map_err(|e| e.to_string())?;
        let link = Link::open(&name, id, &socket, peer)?;
        let reader = socket.try_clone().map_err(|e| e.to_string())?;
        reader
            .set_read_timeout(Some(STOP_POLL))
            .map_err(|e| e.to_string())?;
        let relay = Arc::new(Relay {
            mac: link.mac,
            state: Mutex::new(RelayState {
                link: Some(link),
                unplugged: None,
                ended: false,
            }),
            moving: Mutex::new(()),
            id: *id,
            socket,
            peer: peer.to_path_buf(),
            report: Mutex::new(None),
        });
        let mut bridge = Self {
            relay: Arc::clone(&relay),
            watch: None,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        if interface.is_none() {
            bridge.watch = Some(Watch::start(&relay)?);
            // A change while the link started went unwatched.
            relay.follow();
        }
        let stopping = Arc::clone(&bridge.stop);
        bridge.thread = Some(
            thread::Builder::new()
                .name("network-bridge".into())
                .spawn(move || {
                    let mut frame = vec![0; SEND_BUFFER];
                    while !stopping.load(Ordering::Acquire) {
                        match reader.recv(&mut frame) {
                            Ok(size) => relay.send(&mut frame[..size]),
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => return,
                        }
                    }
                })
                .map_err(|e| e.to_string())?,
        );
        Ok(bridge)
    }

    fn mac(&self) -> [u8; 6] {
        self.relay.mac
    }

    fn on_link(&self, report: impl Fn(bool) + Send + 'static) {
        let mut slot = self.relay.report.lock().unwrap();
        if self.relay.state.lock().unwrap().link.is_none() {
            report(false);
        }
        *slot = Some(Box::new(report));
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.watch = None;
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.relay.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_automatic_bridge_takes_the_first_service_with_a_link_it_can_bridge() {
        let service = |device: &str, active| Service {
            device: device.into(),
            active,
        };
        let offered = ["en0".to_string(), "en4".to_string()];
        let mut services = [
            service("en4", false),
            service("bridge0", true),
            service("en0", true),
        ];
        assert_eq!(choose(&services, &offered).as_deref(), Some("en0"));
        services[0].active = true;
        assert_eq!(choose(&services, &offered).as_deref(), Some("en4"));
        services[0].active = false;
        services[2].active = false;
        assert_eq!(choose(&services, &offered), None);
    }
}
