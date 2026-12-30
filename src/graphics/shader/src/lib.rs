#![forbid(unsafe_code)]
pub mod bindings;
pub mod bytecode;
mod calls;
pub mod combiner;
pub mod dx;
mod gradient;
pub mod legacy;
pub mod linkage;
pub mod metal;
mod ports;
pub mod program;
pub mod reflection;
#[cfg(any(feature = "spirv", test))]
pub mod spirv;
pub mod structure;
pub mod traditional;
pub mod validate;
