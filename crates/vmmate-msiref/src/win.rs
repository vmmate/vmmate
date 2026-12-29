//! The Windows side: [`Facts`] from the registry and the file, and the export msi's glue calls.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStringExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::pe::{ReadAt, file_version};
use crate::{ABI_VERSION, Facts, Keep, PERMANENT, Registrations, Squashed, decide, fold_path};

type Hkey = *mut c_void;

const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
const KEY_READ: u32 = 0x0002_0019;
const KEY_WOW64_64KEY: u32 = 0x0100;
const KEY_WOW64_32KEY: u32 = 0x0200;
const REG_SZ: u32 = 1;
const REG_EXPAND_SZ: u32 = 2;
const REG_DWORD: u32 = 4;
const ERROR_SUCCESS: i32 = 0;
const ERROR_MORE_DATA: i32 = 234;

pub const SHARED_DLLS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\SharedDLLs";
pub const USER_DATA: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Installer\\UserData";

/// How long a snapshot serves one product's RemoveFiles before it is read again.
const INDEX_TTL: Duration = Duration::from_secs(60);
/// The longest string read from the registry or passed by the glue (UNICODE_STRING's limit).
const MAX_CHARS: usize = 32767;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, out: *mut Hkey) -> i32;
    fn RegCloseKey(key: Hkey) -> i32;
    fn RegEnumKeyExW(
        key: Hkey,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_len: *mut u32,
        time: *mut c_void,
    ) -> i32;
    fn RegQueryInfoKeyW(
        key: Hkey,
        class: *mut u16,
        class_len: *mut u32,
        reserved: *mut u32,
        subkeys: *mut u32,
        max_subkey_len: *mut u32,
        max_class_len: *mut u32,
        values: *mut u32,
        max_value_name_len: *mut u32,
        max_value_len: *mut u32,
        security_len: *mut u32,
        time: *mut c_void,
    ) -> i32;
    fn RegEnumValueW(
        key: Hkey,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        kind: *mut u32,
        data: *mut u8,
        data_len: *mut u32,
    ) -> i32;
}

vmmate_modrt::exports! {
    module MSIREF = "vmmate_msiref", abi "C";
    fn vmmate_msiref_version() -> u32 => version;
    fn vmmate_msiref_keep(path: *const u16, file_version: *const u16, product: *const u16) -> u32 => keep;
}

fn version() -> Option<u32> {
    Some(ABI_VERSION)
}

/// A NUL-terminated wide string of at most [`MAX_CHARS`] characters, None for NULL or longer.
///
/// # Safety
/// `p` is NULL or points to a NUL-terminated string.
unsafe fn wstr<'a>(p: *const u16) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    // SAFETY: the string is NUL-terminated (contract); reading stops at the NUL
    while unsafe { *p.add(n) } != 0 {
        n += 1;
        if n > MAX_CHARS {
            return None;
        }
    }
    // SAFETY: n characters before the NUL were just read
    Some(unsafe { std::slice::from_raw_parts(p, n) })
}

/// [`Keep`] as a number for the file `path` that the package `product` (its ProductCode) installed
/// with File table version `file_version` (NULL when unversioned): 0 deletes, anything else keeps.
/// The glue calls it with the package's file system redirection already applied (msi's
/// `msi_disable_fs_redirection`), so `path` names the file the package installed.
///
/// # Safety
/// Each pointer is NULL or a NUL-terminated wide string.
unsafe fn keep(path: *const u16, file_version: *const u16, product: *const u16) -> Option<u32> {
    // SAFETY: the glue's strings (contract)
    let (Some(path), version, Some(product)) = (
        unsafe { wstr(path) },
        unsafe { wstr(file_version) },
        unsafe { wstr(product) },
    ) else {
        return Some(Keep::Delete as u32);
    };
    Some(decide(&mut Live, path, version, product) as u32)
}

fn wz(s: &[u16]) -> Vec<u16> {
    s.iter().copied().chain(Some(0)).collect()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// An open registry key, closed on drop.
struct Key(Hkey);

impl Key {
    fn open(sub: &[u16], sam: u32) -> Option<Key> {
        Key::open_in(HKEY_LOCAL_MACHINE, sub, sam)
    }

    fn open_in(root: isize, sub: &[u16], sam: u32) -> Option<Key> {
        let mut h: Hkey = std::ptr::null_mut();
        let sub = wz(sub);
        // SAFETY: sub is NUL-terminated; h is a writable local
        let r = unsafe { RegOpenKeyExW(root, sub.as_ptr(), 0, sam, &raw mut h) };
        (r == ERROR_SUCCESS).then_some(Key(h))
    }

    fn sub(&self, name: &[u16], sam: u32) -> Option<Key> {
        Key::open_in(self.0 as isize, name, sam)
    }

    /// The names of its subkeys.
    fn keys(&self) -> Vec<Vec<u16>> {
        let mut out = vec![];
        let mut buf = vec![0u16; 256];
        for i in 0.. {
            let mut len = buf.len() as u32;
            // SAFETY: buf holds len characters; the other outputs are optional and NULL
            let r = unsafe {
                RegEnumKeyExW(
                    self.0,
                    i,
                    buf.as_mut_ptr(),
                    &raw mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if r == ERROR_MORE_DATA {
                // longer than any key name msi writes: skipped, the enumeration goes on
                continue;
            }
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(buf[..(len as usize).min(buf.len())].to_vec());
        }
        out
    }

    /// What changes when a direct subkey or value is added, removed or rewritten: (last write
    /// time, subkeys, values).
    fn stamp(&self) -> Option<(u64, u32, u32)> {
        let (mut subkeys, mut values, mut time) = (0u32, 0u32, 0u64);
        // SAFETY: the counts and the FILETIME are writable locals; the rest are optional and NULL
        let r = unsafe {
            RegQueryInfoKeyW(
                self.0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut subkeys,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut values,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                (&raw mut time).cast(),
            )
        };
        (r == ERROR_SUCCESS).then_some((time, subkeys, values))
    }

    /// Its string values (REG_SZ, REG_EXPAND_SZ unexpanded) as (name, data without its NUL).
    fn strings(&self) -> Vec<(Vec<u16>, Vec<u16>)> {
        let mut out = vec![];
        let mut name = vec![0u16; 256];
        let mut data = vec![0u16; 512];
        let mut i = 0u32;
        loop {
            let mut name_len = name.len() as u32;
            let mut data_len = (data.len() * 2) as u32;
            let mut kind = 0u32;
            // SAFETY: name holds name_len characters, data data_len bytes
            let r = unsafe {
                RegEnumValueW(
                    self.0,
                    i,
                    name.as_mut_ptr(),
                    &raw mut name_len,
                    std::ptr::null_mut(),
                    &raw mut kind,
                    data.as_mut_ptr().cast(),
                    &raw mut data_len,
                )
            };
            if r == ERROR_MORE_DATA {
                if data.len() <= MAX_CHARS {
                    // the same value again with room for its name and data
                    name.resize(MAX_CHARS + 1, 0);
                    data.resize(MAX_CHARS + 1, 0);
                } else {
                    // longer than any path: not a key path, skipped
                    i += 1;
                }
                continue;
            }
            if r != ERROR_SUCCESS {
                break;
            }
            i += 1;
            if kind == REG_SZ || kind == REG_EXPAND_SZ {
                let d = &data[..(data_len as usize / 2).min(data.len())];
                let end = d.iter().position(|&c| c == 0).unwrap_or(d.len());
                out.push((
                    name[..(name_len as usize).min(name.len())].to_vec(),
                    d[..end].to_vec(),
                ));
            }
        }
        out
    }

    /// Its REG_DWORD values as (name, value).
    fn dwords(&self) -> Vec<(Vec<u16>, u32)> {
        let mut out = vec![];
        let mut name = vec![0u16; MAX_CHARS + 1];
        for i in 0.. {
            let mut name_len = name.len() as u32;
            let mut v = 0u32;
            let mut len = 4u32;
            let mut kind = 0u32;
            // SAFETY: name holds name_len characters, v 4 bytes
            let r = unsafe {
                RegEnumValueW(
                    self.0,
                    i,
                    name.as_mut_ptr(),
                    &raw mut name_len,
                    std::ptr::null_mut(),
                    &raw mut kind,
                    (&raw mut v).cast(),
                    &raw mut len,
                )
            };
            if r == ERROR_MORE_DATA {
                // a value that is not a DWORD
                continue;
            }
            if r != ERROR_SUCCESS {
                break;
            }
            if kind == REG_DWORD && len == 4 {
                out.push((name[..(name_len as usize).min(name.len())].to_vec(), v));
            }
        }
        out
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by RegOpenKeyExW, closed once
        unsafe { RegCloseKey(self.0) };
    }
}

/// The SharedDLLs counts by folded path (the highest of the two registry views: Windows shares the
/// key between them, Wine's msi writes it in the component's view). The highest also means a stale
/// count in the 32-bit view (a 32-bit installer's, for a path its process saw redirected) can stand
/// for a 64-bit file: it fails safe, and a count alone keeps a file only when the file on disk is not
/// the one being removed (`decide`).
pub fn read_shared_dlls() -> HashMap<Vec<u16>, u32> {
    let mut out: HashMap<Vec<u16>, u32> = HashMap::new();
    for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
        let Some(k) = Key::open(&wide(SHARED_DLLS), KEY_READ | view) else {
            continue;
        };
        for (name, n) in k.dwords() {
            if let Some(p) = fold_path(&name) {
                let e = out.entry(p).or_default();
                *e = (*e).max(n);
            }
        }
    }
    out
}

/// Every component registration under `UserData` (every SID; the 64-bit view, where msi writes it).
pub fn read_registrations() -> Registrations {
    let mut regs = Registrations::default();
    let Some(user_data) = Key::open(&wide(USER_DATA), KEY_READ | KEY_WOW64_64KEY) else {
        return regs;
    };
    for sid in user_data.keys() {
        let mut comps_path = sid.clone();
        comps_path.extend(wide("\\Components"));
        let Some(comps) = user_data.sub(&comps_path, KEY_READ | KEY_WOW64_64KEY) else {
            continue;
        };
        for comp in comps.keys() {
            let Some(k) = comps.sub(&comp, KEY_READ | KEY_WOW64_64KEY) else {
                continue;
            };
            for (product, key_path) in k.strings() {
                regs.add(&sid, &product, &key_path);
            }
        }
    }
    regs
}

fn product_installed(sid: &[u16], product: &Squashed) -> bool {
    let mut p = wide(USER_DATA);
    p.push(u16::from(b'\\'));
    p.extend_from_slice(sid);
    p.extend(wide("\\Products\\"));
    p.extend_from_slice(product);
    Key::open(&p, KEY_READ | KEY_WOW64_64KEY).is_some()
}

/// What one product's RemoveFiles reads of the registry, once: ProcessComponents has written this
/// package's SharedDLLs counts and dropped its registrations before RemoveFiles runs, and RemoveFiles
/// writes neither.
struct Index {
    product: Squashed,
    built: Instant,
    checked: Instant,
    stamp: Vec<Option<(u64, u32, u32)>>,
    regs: Registrations,
    shared: HashMap<Vec<u16>, u32>,
}

/// The stamps of the keys the snapshot reads: both SharedDLLs views, UserData and every SID's
/// Components key (a component key created or deleted, a count written; a client value added to a
/// component key that stays is not seen, which only matters for a second uninstall of the same
/// product within [`INDEX_TTL`]).
fn stamp() -> Vec<Option<(u64, u32, u32)>> {
    let mut out: Vec<_> = [KEY_WOW64_64KEY, KEY_WOW64_32KEY]
        .into_iter()
        .map(|view| Key::open(&wide(SHARED_DLLS), KEY_READ | view)?.stamp())
        .collect();
    let Some(user_data) = Key::open(&wide(USER_DATA), KEY_READ | KEY_WOW64_64KEY) else {
        return out;
    };
    out.push(user_data.stamp());
    for sid in user_data.keys() {
        let mut p = sid;
        p.extend(wide("\\Components"));
        out.push(
            user_data
                .sub(&p, KEY_READ | KEY_WOW64_64KEY)
                .and_then(|k| k.stamp()),
        );
    }
    out
}

/// How often a reused snapshot checks its keys' stamps (a few registry requests).
const STAMP_EVERY: Duration = Duration::from_secs(1);

/// Runs `f` on the snapshot for `me`, read again for another product, after [`INDEX_TTL`], or
/// when a stamp of its keys changed (checked at most every [`STAMP_EVERY`]).
fn with_index<T>(me: &Squashed, f: impl FnOnce(&Index) -> T) -> T {
    let mut guard = INDEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reuse = guard
        .take()
        .filter(|i| &i.product == me && i.built.elapsed() <= INDEX_TTL);
    let index = match reuse {
        Some(i) if i.checked.elapsed() < STAMP_EVERY => i,
        Some(mut i) if i.stamp == stamp() => {
            i.checked = Instant::now();
            i
        }
        _ => {
            let now = Instant::now();
            Index {
                product: *me,
                built: now,
                checked: now,
                stamp: stamp(),
                regs: read_registrations(),
                shared: read_shared_dlls(),
            }
        }
    };
    f(guard.insert(index))
}

static INDEX: Mutex<Option<Index>> = Mutex::new(None);

struct File(std::fs::File);

impl ReadAt for File {
    fn read_at(&mut self, off: u64, len: usize) -> Option<Vec<u8>> {
        self.0.seek(SeekFrom::Start(off)).ok()?;
        let mut v = Vec::with_capacity(len.min(crate::pe::MAX_READ));
        (&mut self.0).take(len as u64).read_to_end(&mut v).ok()?;
        Some(v)
    }
}

/// The machine as msi sees it.
pub struct Live;

impl Facts for Live {
    fn shared_count(&mut self, folded: &[u16], me: &Squashed) -> u32 {
        with_index(me, |i| i.shared.get(folded).copied().unwrap_or(0))
    }

    fn disk_version(&mut self, path: &[u16]) -> Option<u64> {
        let f = std::fs::File::open(std::ffi::OsString::from_wide(path)).ok()?;
        file_version(&mut File(f))
    }

    fn other_owner(&mut self, folded: &[u16], me: &Squashed) -> bool {
        let others: Vec<_> = with_index(me, |i| i.regs.others(folded, me).cloned().collect());
        others
            .iter()
            .any(|o| o.product == PERMANENT || product_installed(&o.sid, &o.product))
    }
}

/// Drops the cached snapshot (the tests change the registry between calls).
pub fn forget_index() {
    *INDEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[cfg(test)]
mod tests;
