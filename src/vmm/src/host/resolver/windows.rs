use super::{EDNS, OPT_RECORD, Record, Results, answer, encode, wire};
use crate::host::windows::{Replies, replies};
use std::{
    ffi::{CStr, CString},
    io, iter,
    net::{IpAddr, UdpSocket},
    ptr, slice, thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{DNS_ERROR_RCODE_NAME_ERROR, DNS_INFO_NO_RECORDS},
    NetworkManagement::Dns::*,
};

const CAA: u16 = 257;
const NO_RECORDS: u32 = DNS_INFO_NO_RECORDS as u32;

pub struct Lookup {
    pub(super) answer: Replies<Results>,
    results: Results,
}

impl Lookup {
    pub fn start(name: &str, kind: u16, class: u16) -> io::Result<Self> {
        if class != 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let name = CString::new(name)?;
        let (completion, answer) = replies(1)?;
        thread::Builder::new()
            .name("resolver".into())
            .spawn(move || completion.send(query(&name, kind)))?;
        Ok(Self {
            answer,
            results: Results::default(),
        })
    }

    pub fn read(&mut self) -> &Results {
        if let Ok(results) = self.answer.read() {
            self.results = results;
        }
        &self.results
    }
}

/// `DnsQueryRaw` would give the records in wire form, but Windows 10 lacks it.
fn query(name: &CStr, kind: u16) -> Results {
    let mut list = ptr::null_mut();
    // SAFETY: The name is terminated and `list` receives the records.
    let status = unsafe {
        DnsQuery_UTF8(
            name.as_ptr().cast(),
            kind,
            DNS_QUERY_STANDARD,
            ptr::null_mut(),
            &mut list,
            ptr::null_mut(),
        )
    };
    // SAFETY: Each record links to the next until freed below.
    let records = iter::successors(unsafe { list.as_ref() }, |r| unsafe { r.pNext.as_ref() })
        // Records from the hosts file name no section.
        // SAFETY: The section is in the flags' low bits.
        .filter(|r| unsafe { r.Flags.DW } & DNSREC_SECTION <= DNSREC_ANSWER)
        // SAFETY: The records are DnsQuery's.
        .map(|r| unsafe { record(r) });
    let records = match status {
        // Windows leaves out records it cannot decode. An address query can
        // also find nothing but aliases.
        0 => records
            .collect::<Option<Vec<_>>>()
            .filter(|records| {
                matches!(kind, DNS_TYPE_A | DNS_TYPE_AAAA) || records.iter().any(|r| r.kind == kind)
            })
            .or_else(|| ask(name, kind)),
        DNS_ERROR_RCODE_NAME_ERROR | NO_RECORDS => Some(Vec::new()),
        _ => None,
    };
    // SAFETY: The list is DnsQuery's or null, and `records` owns its data.
    unsafe { DnsFree(list.cast(), DnsFreeRecordList) };
    answer(records)
}

/// Asks the host's name server itself.
fn ask(name: &CStr, kind: u16) -> Option<Vec<Record>> {
    const RECURSE: u8 = 1;
    const TRUNCATED: u8 = 2;
    const NO_NAME: u8 = 3;
    let id = getrandom::u32().ok()?.to_ne_bytes();
    let mut message = vec![id[0], id[1], RECURSE, 0, 0, 1, 0, 0, 0, 0, 0, 1];
    message.extend(encode(name.to_bytes())?);
    message.extend([kind.to_be_bytes(), [0, 1]].concat());
    message.extend(OPT_RECORD);
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    socket.connect((nameserver()?, 53)).ok()?;
    socket.send(&message).ok()?;
    let mut reply = [0; EDNS];
    let length = socket.recv(&mut reply).ok()?;
    let reply = &reply[..length];
    let valid = length >= 12 && reply[..2] == id[..2] && reply[2] & TRUNCATED == 0;
    (valid && matches!(reply[3] & 15, 0 | NO_NAME)).then(|| wire::records(reply))?
}

/// The record in wire form, unless its type is one this cannot encode.
///
/// # Safety
/// The record came from `DnsQuery_UTF8`.
unsafe fn record(record: *const DNS_RECORDA) -> Option<Record> {
    // SAFETY: The type names the live member of the union, and its strings are terminated.
    unsafe {
        let text = |text: *mut u8| CStr::from_ptr(text.cast()).to_bytes();
        let name = |name| encode(text(name));
        let DNS_RECORDA {
            pName,
            wType,
            wDataLength,
            dwTtl,
            Data,
            ..
        } = *record;
        let data = match wType {
            DNS_TYPE_A => Data.A.IpAddress.to_ne_bytes().to_vec(),
            DNS_TYPE_AAAA => Data.AAAA.Ip6Address.IP6Byte.to_vec(),
            DNS_TYPE_NS | DNS_TYPE_CNAME | DNS_TYPE_PTR => name(Data.PTR.pNameHost)?,
            DNS_TYPE_SOA => {
                let soa = Data.SOA;
                let numbers = [
                    soa.dwSerialNo,
                    soa.dwRefresh,
                    soa.dwRetry,
                    soa.dwExpire,
                    soa.dwDefaultTtl,
                ];
                [
                    name(soa.pNamePrimaryServer)?,
                    name(soa.pNameAdministrator)?,
                    numbers.map(u32::to_be_bytes).concat(),
                ]
                .concat()
            }
            DNS_TYPE_MX => {
                let mx = Data.MX;
                [&mx.wPreference.to_be_bytes()[..], &name(mx.pNameExchange)?].concat()
            }
            DNS_TYPE_SRV => {
                let srv = Data.SRV;
                let numbers = [srv.wPriority, srv.wWeight, srv.wPort];
                [
                    numbers.map(u16::to_be_bytes).concat(),
                    name(srv.pNameTarget)?,
                ]
                .concat()
            }
            DNS_TYPE_TEXT => {
                let strings = (&raw const (*record).Data.TXT.pStringArray).cast();
                slice::from_raw_parts(strings, Data.TXT.dwStringCount as usize)
                    .iter()
                    .flat_map(|&string| {
                        let string = text(string);
                        iter::once(string.len() as u8).chain(string.iter().copied())
                    })
                    .collect()
            }
            // Windows leaves these as they came.
            DNS_TYPE_SVCB | DNS_TYPE_HTTPS | CAA => {
                let data = (&raw const (*record).Data).cast();
                slice::from_raw_parts(data, wDataLength.into()).to_vec()
            }
            _ => return None,
        };
        Some(Record {
            name: name(pName)?,
            kind: wType,
            class: 1,
            ttl: dwTtl,
            data,
        })
    }
}

pub fn nameserver() -> Option<IpAddr> {
    let query = |buffer, size: &mut u32| {
        // SAFETY: A null buffer asks for the size. The second call has that many bytes.
        unsafe {
            DnsQueryConfig(
                DnsConfigDnsServerList,
                0,
                ptr::null(),
                ptr::null(),
                buffer,
                size,
            )
        }
    };
    let mut size = 0;
    query(ptr::null_mut(), &mut size);
    if (size as usize) < size_of::<IP4_ARRAY>() {
        return None;
    }
    let mut servers = vec![0u32; (size as usize).div_ceil(4)];
    if query(servers.as_mut_ptr().cast(), &mut size) != 0 || servers[0] == 0 {
        return None;
    }
    Some(IpAddr::from(servers[1].to_ne_bytes()))
}
