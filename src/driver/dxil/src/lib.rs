//! Lowers DXIL (LLVM 3.7 bitcode) to SM5.1 tokens in the guest driver so the
//! host never parses LLVM bitcode.
mod bitstream;
pub mod container;
mod declare;
mod entry;
mod lower;
pub mod module;
mod ops;
mod registers;
mod resources;
pub mod structure;
mod tokens;
mod wave;
mod wide;

pub use declare::lower;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Malformed(&'static str),
    Unsupported(&'static str),
}

pub type Result<T> = core::result::Result<T, Error>;
