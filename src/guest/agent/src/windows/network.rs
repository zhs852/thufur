use super::desktop::AGENT;
use std::{
    mem::size_of,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr::{null, null_mut},
    sync::Mutex,
};
use thufur_guest_protocol::message::Network;
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, HANDLE},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
            MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW, NotifyUnicastIpAddressChange,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6},
    System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW},
};

pub fn start() {
    report();
    let mut handle: HANDLE = null_mut();
    // SAFETY: A callback that lives for the process, no context, and a
    // handle the agent never cancels.
    unsafe { NotifyUnicastIpAddressChange(AF_UNSPEC, Some(changed), null(), false, &mut handle) };
}

unsafe extern "system" fn changed(
    _context: *const core::ffi::c_void,
    _row: *const MIB_UNICASTIPADDRESS_ROW,
    _kind: MIB_NOTIFICATION_TYPE,
) {
    report();
}

/// Held through a report, so that of two callbacks at once the later
/// reading is sent last.
static REPORTING: Mutex<()> = Mutex::new(());

fn report() {
    let _reporting = REPORTING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let network = Network {
        host_name: host_name().unwrap_or_default(),
        addresses: addresses(),
    };
    if let Some((shared, _)) = AGENT.get() {
        shared.with(|agent| agent.network(network));
    }
}

fn host_name() -> Option<String> {
    let mut size = 0u32;
    // SAFETY: A size query with no buffer.
    unsafe { GetComputerNameExW(ComputerNameDnsHostname, null_mut(), &mut size) };
    let mut units = vec![0u16; size as usize];
    // SAFETY: A buffer of the size given.
    let done =
        unsafe { GetComputerNameExW(ComputerNameDnsHostname, units.as_mut_ptr(), &mut size) };
    (done != 0).then(|| String::from_utf16_lossy(&units[..size as usize]))
}

fn addresses() -> Vec<String> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buffer: Vec<u64> = Vec::new();
    let mut size = 16 * 1024u32;
    let status = loop {
        buffer.resize((size as usize).div_ceil(size_of::<u64>()), 0);
        let list = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: An aligned buffer of the size given.
        let status =
            unsafe { GetAdaptersAddresses(AF_UNSPEC.into(), flags, null(), list, &mut size) };
        if status != ERROR_BUFFER_OVERFLOW {
            break status;
        }
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: The list GetAdaptersAddresses built in the buffer, which lives
    // through the walk.
    while let Some(entry) = unsafe { adapter.as_ref() } {
        if entry.OperStatus == IfOperStatusUp && entry.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
            let mut unicast = entry.FirstUnicastAddress;
            // SAFETY: The adapter's list of unicast addresses, in the buffer.
            while let Some(address) = unsafe { unicast.as_ref() } {
                // SAFETY: A socket address of the length given, in the buffer.
                found.extend(unsafe { ip(address.Address.lpSockaddr) });
                unicast = address.Next;
            }
        }
        adapter = entry.Next;
    }
    crate::reachable(found)
}

/// # Safety
/// `address` is null or a socket address of its family's size.
unsafe fn ip(address: *const SOCKADDR) -> Option<IpAddr> {
    // SAFETY: As the caller promises.
    let family = unsafe { address.as_ref() }?.sa_family;
    match family {
        AF_INET => {
            // SAFETY: An IPv4 socket address.
            let address = unsafe { &*address.cast::<SOCKADDR_IN>() };
            // SAFETY: Every view of the address is its four bytes.
            let bytes = unsafe { address.sin_addr.S_un.S_addr }.to_ne_bytes();
            Some(Ipv4Addr::from(bytes).into())
        }
        AF_INET6 => {
            // SAFETY: An IPv6 socket address.
            let address = unsafe { &*address.cast::<SOCKADDR_IN6>() };
            // SAFETY: Every view of the address is its sixteen bytes.
            Some(Ipv6Addr::from(unsafe { address.sin6_addr.u.Byte }).into())
        }
        _ => None,
    }
}
