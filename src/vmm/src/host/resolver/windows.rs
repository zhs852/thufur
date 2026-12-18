use super::{Results, wire};
use crate::host::windows::{Completion, Replies, replies};
use std::{ffi::c_void, io, net::IpAddr, ptr};
use windows_sys::Win32::{
    Foundation::{DNS_ERROR_RCODE_NAME_ERROR, DNS_INFO_NO_RECORDS, DNS_REQUEST_PENDING},
    NetworkManagement::Dns::*,
};

pub struct Lookup {
    pub(super) answer: Replies<Results>,
    results: Results,
}

impl Lookup {
    pub fn start(name: &str, kind: u16, class: u16) -> io::Result<Self> {
        if class != 1 || name.contains('\0') {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let (completion, answer) = replies(1)?;
        let context = Box::into_raw(Box::new(completion));
        let request = DNS_QUERY_RAW_REQUEST {
            version: DNS_QUERY_RAW_REQUEST_VERSION1,
            resultsVersion: DNS_QUERY_RAW_RESULTS_VERSION1,
            dnsQueryName: name.as_mut_ptr(),
            dnsQueryType: kind,
            protocol: DNS_PROTOCOL_UDP,
            queryContext: context.cast(),
            queryCompletionCallback: Some(complete),
            ..Default::default()
        };
        // SAFETY: The resolver copies the request and takes the context only for pending queries.
        let status = unsafe { DnsQueryRaw(&request, &mut DNS_QUERY_RAW_CANCEL::default()) };
        if status != DNS_REQUEST_PENDING {
            // SAFETY: No callback will run for this request.
            drop(unsafe { Box::from_raw(context) });
            return Err(io::Error::from_raw_os_error(status));
        }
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

unsafe extern "system" fn complete(context: *const c_void, result: *const DNS_QUERY_RAW_RESULT) {
    // SAFETY: The resolver calls back once with the box handed to DnsQueryRaw.
    let completion = unsafe { Box::from_raw(context.cast_mut().cast::<Completion<Results>>()) };
    // SAFETY: A non-null result belongs to this callback until freed below.
    let answer = match unsafe { result.as_ref() } {
        Some(r) if r.queryStatus == 0 && !r.queryRawResponse.is_null() => {
            // SAFETY: The response contains the reported number of wire bytes.
            wire::response(unsafe {
                std::slice::from_raw_parts(r.queryRawResponse, r.queryRawResponseSize as usize)
            })
        }
        Some(r)
            if r.queryStatus == DNS_INFO_NO_RECORDS
                || r.queryStatus as u32 == DNS_ERROR_RCODE_NAME_ERROR =>
        {
            Results {
                negative: Some(false),
                ..Results::default()
            }
        }
        _ => Results {
            failed: true,
            ..Results::default()
        },
    };
    if !result.is_null() {
        // SAFETY: The answer now owns its data.
        unsafe { DnsQueryRawResultFree(result) };
    }
    completion.send(answer);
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
