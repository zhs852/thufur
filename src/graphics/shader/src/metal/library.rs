use std::ffi::CStr;

macro_rules! library {
    ($($file:literal),+) => {
        nul_terminated(concat!($(include_str!(concat!("../../msl/", $file, ".metal")),)+ "\0"))
    };
}

const fn nul_terminated(source: &'static str) -> &'static CStr {
    match CStr::from_bytes_with_nul(source.as_bytes()) {
        Ok(source) => source,
        Err(_) => panic!("a Metal library holds a NUL byte"),
    }
}

pub const STREAM: &CStr = library!("stream", "pull-value", "pull", "fetch", "assemble");
pub const INDIRECT_HEADER: &CStr = library!("indirect-header");
pub const INDIRECT: &CStr = library!("indirect-header", "indirect");
