//! One error type for every parser. PE input is untrusted: every failure is a value, never a panic.

use std::fmt;

/// Why a PE image (or one of its tables) was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// A read ran past the end of the buffer or of the section that holds the data.
    Truncated(&'static str),
    /// A magic number or signature is wrong (`MZ`, `PE\0\0`, optional-header magic).
    BadMagic(&'static str),
    /// A structurally invalid value (overlap, zero size where one is required, bad alignment).
    Malformed(&'static str),
    /// A table is larger than the configured limit (protects time and memory).
    Limit(&'static str),
    /// Valid PE, but a feature this crate does not implement (e.g. an exotic relocation type).
    Unsupported(&'static str),
    /// An RVA that no section (or the headers) maps.
    BadRva { what: &'static str, rva: u32 },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated(w) => write!(f, "truncated: {w}"),
            Error::BadMagic(w) => write!(f, "bad magic: {w}"),
            Error::Malformed(w) => write!(f, "malformed: {w}"),
            Error::Limit(w) => write!(f, "limit exceeded: {w}"),
            Error::Unsupported(w) => write!(f, "unsupported: {w}"),
            Error::BadRva { what, rva } => write!(f, "rva {rva:#x} not mapped: {what}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
