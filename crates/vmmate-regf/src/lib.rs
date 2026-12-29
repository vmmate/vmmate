// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! vmmate's regf format: the Windows registry hive file, read strictly and written fresh.
//!
//! Layers: `regf` (format constants, checksums, name hashing), `sd` (security descriptors:
//! validation, canonical form, select/merge, inheritance), `hive` (the in-memory model: an arena of
//! keys with sorted children and deduplicated, reference-counted descriptors), `read` (the strict
//! parser: every offset, length and count bounded, no recursion on file data) and `write` (a fresh
//! serialiser, 1.3 lf / 1.4 db / 1.5 lh).
//!
//! Users: vmmate-offreg (offreg.dll, our own GPL code) and vmmate-server (the native registry
//! server's NtLoadKey/NtSaveKey/NtRestoreKey of hive files, LGPL). Both face app-supplied
//! files, so the reader must never panic (fuzz target in crates/vmmate-offreg/fuzz).

pub mod hive;
pub mod read;
pub mod regf;
pub mod sd;
mod sdparts;
pub mod write;

/// Win32 error codes the hive operations return (offreg's OR* exports return them as they are).
pub mod err {
    pub const SUCCESS: u32 = 0;
    pub const FILE_NOT_FOUND: u32 = 2;
    pub const PATH_NOT_FOUND: u32 = 3;
    pub const ACCESS_DENIED: u32 = 5;
    pub const INVALID_HANDLE: u32 = 6;
    pub const NOT_ENOUGH_MEMORY: u32 = 8;
    pub const WRITE_FAULT: u32 = 29;
    pub const READ_FAULT: u32 = 30;
    pub const FILE_EXISTS: u32 = 80;
    pub const INVALID_PARAMETER: u32 = 87;
    pub const INSUFFICIENT_BUFFER: u32 = 122;
    pub const BAD_PATHNAME: u32 = 161;
    pub const ALREADY_EXISTS: u32 = 183;
    pub const MORE_DATA: u32 = 234;
    pub const NO_MORE_ITEMS: u32 = 259;
    pub const BADDB: u32 = 1009;
    pub const KEY_DELETED: u32 = 1018;
    pub const INVALID_ACL: u32 = 1336;
    pub const INVALID_SECURITY_DESCR: u32 = 1338;
}
