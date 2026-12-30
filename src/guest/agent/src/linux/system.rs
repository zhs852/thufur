use super::desktop::AGENT;
use rustix::{
    io::Errno,
    net::{AddressFamily, RecvFlags, SocketFlags, SocketType, bind, netlink, recv, socket_with},
    system::uname,
};
use std::{
    fs,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    thread,
};
use thufur_guest_protocol::message::Network;

pub fn product() -> String {
    let release = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let field = |key: &str| {
        release.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            let value = value.trim().trim_matches('"').trim_matches('\'');
            (!value.is_empty()).then(|| value.to_string())
        })
    };
    field("PRETTY_NAME")
        .or_else(|| field("NAME"))
        .unwrap_or_else(|| "Linux".into())
}

pub fn start() {
    report();
    let _ = thread::Builder::new().name("network".into()).spawn(|| {
        let Ok(socket) = socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            // NETLINK_ROUTE.
            None,
        ) else {
            return;
        };
        let groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR;
        if bind(&socket, &netlink::SocketAddrNetlink::new(0, groups)).is_err() {
            return;
        }
        let mut buffer = vec![0; 16 * 1024];
        loop {
            match recv(&socket, &mut buffer, RecvFlags::empty()) {
                Ok(_) | Err(Errno::NOBUFS) => report(),
                Err(Errno::INTR) => {}
                Err(_) => return,
            }
        }
    });
}

const RTMGRP_LINK: u32 = 1;
const RTMGRP_IPV4_IFADDR: u32 = 0x10;
const RTMGRP_IPV6_IFADDR: u32 = 0x100;

/// Held through a report, so that the later reading is sent last.
static REPORTING: Mutex<()> = Mutex::new(());

fn report() {
    let _reporting = REPORTING.lock().unwrap_or_else(|p| p.into_inner());
    let network = Network {
        host_name: uname().nodename().to_string_lossy().into_owned(),
        addresses: crate::reachable(addresses()),
    };
    if let Some((shared, _)) = AGENT.get() {
        shared.with(|agent| agent.network(network));
    }
}

fn addresses() -> Vec<IpAddr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list it allocated, freed below.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return found;
    }
    let mut entry = list;
    // SAFETY: The list getifaddrs built, which lives until it is freed.
    while let Some(interface) = unsafe { entry.as_ref() } {
        let flags = interface.ifa_flags;
        let up = flags & libc::IFF_UP as u32 != 0 && flags & libc::IFF_RUNNING as u32 != 0;
        // SAFETY: A socket address of its family's size, or null.
        if up && let Some(ip) = unsafe { ip(interface.ifa_addr) } {
            found.push(ip);
        }
        entry = interface.ifa_next;
    }
    // SAFETY: The list getifaddrs allocated, freed once.
    unsafe { libc::freeifaddrs(list) };
    found
}

/// # Safety
/// `address` is null or a socket address of its family's size.
unsafe fn ip(address: *const libc::sockaddr) -> Option<IpAddr> {
    // SAFETY: As the caller promises.
    let family = i32::from(unsafe { address.as_ref() }?.sa_family);
    match family {
        libc::AF_INET => {
            // SAFETY: An IPv4 socket address.
            let address = unsafe { &*address.cast::<libc::sockaddr_in>() };
            Some(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()).into())
        }
        libc::AF_INET6 => {
            // SAFETY: An IPv6 socket address.
            let address = unsafe { &*address.cast::<libc::sockaddr_in6>() };
            Some(Ipv6Addr::from(address.sin6_addr.s6_addr).into())
        }
        _ => None,
    }
}
