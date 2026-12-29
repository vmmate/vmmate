// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bcrypt/LICENSE)
//! The exports' implementations. Each returns `None` to decline (the call goes to Wine's copy
//! with the caller's arguments unchanged): for handles that are not ours, algorithms we do not
//! serve, and when a kill switch is set (see [`creators_off`]).
//!
//! Argument checks follow Wine's order (its tests are the oracle), with one rule of ours on top:
//! a null pointer Wine would dereference is `STATUS_INVALID_PARAMETER` here, never a crash.

#![allow(
    clippy::too_many_arguments,
    clippy::not_unsafe_ptr_arg_deref,
    reason = "bcrypt's signatures; every pointer is checked before use"
)]

use crate::asym::{self, pub_of, wine_key};
use crate::obj::{
    self, Alg, HMAC_FLAG, Handle, HashObj, HashState, KeyObj, KeyState, Kind, Mode, REUSABLE_FLAG,
};
use crate::sys;
use core::ffi::c_void;
use core::ptr;
use std::sync::MutexGuard;
use std::sync::atomic::Ordering;
use vmmate_crypto::hash::{self, Hasher, MAX_OUTPUT};
use vmmate_crypto::hmac::Hmac;

pub const STATUS_SUCCESS: i32 = 0;
pub const STATUS_UNSUCCESSFUL: i32 = 0xC000_0001_u32 as i32;
pub const STATUS_NOT_IMPLEMENTED: i32 = 0xC000_0002_u32 as i32;
pub const STATUS_INVALID_HANDLE: i32 = 0xC000_0008_u32 as i32;
pub const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
pub const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
pub const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
pub const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
pub const STATUS_INVALID_BUFFER_SIZE: i32 = 0xC000_0206_u32 as i32;
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
pub const STATUS_AUTH_TAG_MISMATCH: i32 = 0xC000_A002_u32 as i32;

const BLOCK_PADDING: u32 = 1;
const KEY_DATA_BLOB_MAGIC: u32 = 0x4d42_444b;
/// The faces Rust serves: aarch64 and ARM64EC (hardware SHA/AES). The i386 face declines every
/// algorithm: its code would run translated, slower than Wine's i386 bcrypt with its native
/// unix side (measured, docs/designs/crypto-bcrypt.md).
pub(crate) const AES_AVAILABLE: bool = cfg!(any(target_arch = "aarch64", target_arch = "arm64ec"));
/// The `serve-x86` feature (default off, never in a shipped set) serves on the x86 faces too, every
/// algorithm but AES (vmmate-crypto's AES is ARMv8-only), so Wine's bcrypt tests exercise this
/// crate on Linux Wine (scripts/face-wine-tests.py).
pub(crate) const SERVES: bool = AES_AVAILABLE || cfg!(feature = "serve-x86");

/// `VMMATE_BCRYPT_SERVE` (BC2): a comma list of the classes ours serves, `aes` (AES) and `hash` (the
/// hashes and their HMAC, so BCryptHash and PBKDF2 on them too); the controller's default-on scope is
/// `aes,hash`. Every provider and pseudo-handle outside it (RSA, ECDSA, ...) is Wine's, as with the module off.
pub(crate) fn in_scope(kind: Kind) -> bool {
    scope_serves(kind, crate::BCRYPT.config().serve.as_deref())
}

/// Whether `kind` is served under the serve narrowing `serve` (None: everything the module serves).
pub(crate) fn scope_serves(kind: Kind, serve: Option<&str>) -> bool {
    let class = match kind {
        Kind::Aes => "aes",
        Kind::Hash(_) => "hash",
        _ => "asym",
    };
    serve.is_none_or(|s| s.split(',').any(|c| c.trim() == class))
}

/// A kill switch names some export: then no handle of ours is created (an export that goes to
/// Wine must never receive one), only calls that create nothing are served.
fn creators_off() -> bool {
    crate::BCRYPT.config().wine.iter().any(|w| *w)
}

/// A NUL-terminated UTF-16 string, at most 1024 units (longer: no name we know).
///
/// # Safety
/// `p` is null or a NUL-terminated string.
pub(crate) unsafe fn wstr<'a>(p: *const u16) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    // SAFETY: reading up to and including the terminator, as wcscmp would.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
        if n > 1024 {
            return None;
        }
    }
    // SAFETY: n units were just read.
    Some(unsafe { core::slice::from_raw_parts(p, n) })
}

/// The caller's buffer, or None for a null pointer with a nonzero length.
///
/// # Safety
/// `p` points to `n` readable bytes when non-null.
unsafe fn bytes<'a>(p: *const u8, n: u32) -> Option<&'a [u8]> {
    if n == 0 {
        return Some(&[]);
    }
    if p.is_null() {
        return None;
    }
    // SAFETY: the caller's contract.
    Some(unsafe { core::slice::from_raw_parts(p, n as usize) })
}

/// Touches the caller's buffer (one byte per 4 KB page and the last byte; written back unchanged
/// when `write`) before we hold anything: a key lock or PSTATE.DIT. A bad pointer then faults
/// here, and the SEH exception that unwinds through our frames finds nothing of ours to restore
/// (with panic=abort no Rust drop runs on a foreign unwind: a lock held there would stay held, DIT
/// would stay set). The buffer can still be unmapped by another thread afterwards; that race is
/// the caller's, as on Windows.
///
/// # Safety
/// `p` holds `n` bytes (readable, and writable when `write`) when non-null; nothing else writes
/// them concurrently.
unsafe fn probe(p: *const u8, n: usize, write: bool) {
    if p.is_null() || n == 0 {
        return;
    }
    let mut off = 0usize;
    loop {
        // SAFETY: the caller's contract; `off` < n.
        unsafe {
            let q = p.add(off).cast_mut();
            let v = ptr::read_volatile(q);
            if write {
                ptr::write_volatile(q, v);
            }
        }
        if off == n - 1 {
            break;
        }
        off = (off + 4096).min(n - 1);
    }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// What an algorithm handle of ours says: kind, mode, flags, and the object (None for a
/// pseudo-handle, which Wine knows too).
#[derive(Clone, Copy)]
struct AlgView<'a> {
    kind: Kind,
    mode: Mode,
    flags: u32,
    obj: Option<&'a Alg>,
    handle: usize,
}

/// # Safety
/// As [`obj::classify`].
unsafe fn alg_view<'a>(h: usize) -> Option<AlgView<'a>> {
    // SAFETY: the caller's handle.
    match unsafe { obj::classify(h) } {
        Handle::Alg(p) => {
            // SAFETY: a live object of ours (its magic is set until destroyed).
            let a = unsafe { &*p };
            Some(AlgView {
                kind: a.kind,
                mode: a.mode(),
                flags: a.flags,
                obj: Some(a),
                handle: h,
            })
        }
        Handle::Pseudo(kind, mode, flags) => Some(AlgView {
            kind,
            mode,
            flags,
            obj: None,
            handle: h,
        }),
        _ => None,
    }
}

// ---- Wine's exports, for the calls that go to Wine with a stand-in handle ----

type OpenFn = unsafe extern "system" fn(*mut usize, *const u16, *const u16, u32) -> i32;
type CloseFn = unsafe extern "system" fn(usize, u32) -> i32;
type SetPropFn = unsafe extern "system" fn(usize, *const u16, *mut u8, u32, u32) -> i32;
type GenSymFn =
    unsafe extern "system" fn(usize, *mut usize, *mut u8, u32, *mut u8, u32, u32) -> i32;
type DestroyFn = unsafe extern "system" fn(usize) -> i32;
type GenPairFn = unsafe extern "system" fn(usize, *mut usize, u32, u32) -> i32;
type ImportPairFn =
    unsafe extern "system" fn(usize, usize, *const u16, *mut usize, *mut u8, u32, u32) -> i32;
type ImportFn = unsafe extern "system" fn(
    usize,
    usize,
    *const u16,
    *mut usize,
    *mut u8,
    u32,
    *mut u8,
    u32,
    u32,
) -> i32;
type ExportFn =
    unsafe extern "system" fn(usize, usize, *const u16, *mut u8, u32, *mut u32, u32) -> i32;
type GetPropFn = unsafe extern "system" fn(usize, *const u16, *mut u8, u32, *mut u32, u32) -> i32;
type CryptFn = unsafe extern "system" fn(
    usize,
    *mut u8,
    u32,
    *mut c_void,
    *mut u8,
    u32,
    *mut u8,
    u32,
    *mut u32,
    u32,
) -> i32;
type SignFn =
    unsafe extern "system" fn(usize, *mut c_void, *mut u8, u32, *mut u8, u32, *mut u32, u32) -> i32;
type FinalizeFn = unsafe extern "system" fn(usize, u32) -> i32;
type SecretFn = unsafe extern "system" fn(usize, usize, *mut usize, u32) -> i32;
type KeyDerivFn = unsafe extern "system" fn(usize, *mut c_void, *mut u8, u32, *mut u32, u32) -> i32;

/// The shadow of one of our public keys, or the status Wine's key creation would give without its
/// unix side (no shadow possible).
fn shadow_or(k: &crate::obj::PubKeyObj) -> Result<usize, i32> {
    asym::shadow(k).ok_or(STATUS_NOT_IMPLEMENTED)
}

fn wine_set_mode(h: usize, mode: Mode) {
    // SAFETY: Wine's export with this signature.
    if let Some(set) = unsafe { sys::wine::<SetPropFn>("BCryptSetProperty") } {
        let prop = wide_z("ChainingMode");
        let mut val = wide_z(mode.name());
        // SAFETY: Wine's handle and NUL-terminated strings.
        let _ = unsafe {
            set(
                h,
                prop.as_ptr(),
                val.as_mut_ptr().cast(),
                (val.len() * 2) as u32,
                0,
            )
        };
    }
}

/// Wine's handle standing in for one of our algorithm handles (a pseudo-handle stands for itself).
fn wine_alg(v: &AlgView<'_>) -> Option<usize> {
    let Some(a) = v.obj else {
        return Some(v.handle);
    };
    let mut s = a.shadow.load(Ordering::Acquire);
    if s == 0 {
        // SAFETY: Wine's export with this signature.
        let open = unsafe { sys::wine::<OpenFn>("BCryptOpenAlgorithmProvider") }?;
        let name = wide_z(a.kind.name());
        let mut h = 0usize;
        // SAFETY: an out pointer and a NUL-terminated name.
        if unsafe { open(&mut h, name.as_ptr(), ptr::null(), a.flags) } != STATUS_SUCCESS || h == 0
        {
            return None;
        }
        s = match a
            .shadow
            .compare_exchange(0, h, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => h,
            Err(other) => {
                // SAFETY: Wine's export with this signature, on the handle just opened.
                if let Some(close) = unsafe { sys::wine::<CloseFn>("BCryptCloseAlgorithmProvider") }
                {
                    // SAFETY: the handle just opened.
                    let _ = unsafe { close(h, 0) };
                }
                other
            }
        };
    }
    if v.kind == Kind::Aes {
        wine_set_mode(s, v.mode);
    }
    Some(s)
}

/// A Wine AES key with the same secret and mode as one of ours (for Wine-only calls that take a
/// key of ours next to a Wine object); destroyed with its algorithm handle on drop.
struct TempKey {
    alg: usize,
    key: usize,
}

impl TempKey {
    fn new(st: &KeyState) -> Option<Self> {
        // SAFETY: Wine's exports with these signatures.
        let open = unsafe { sys::wine::<OpenFn>("BCryptOpenAlgorithmProvider") }?;
        // SAFETY: as above.
        let gen_key = unsafe { sys::wine::<GenSymFn>("BCryptGenerateSymmetricKey") }?;
        let name = wide_z("AES");
        let mut alg = 0usize;
        // SAFETY: an out pointer and a NUL-terminated name.
        if unsafe { open(&mut alg, name.as_ptr(), ptr::null(), 0) } != STATUS_SUCCESS {
            return None;
        }
        wine_set_mode(alg, st.mode);
        let mut key = 0usize;
        // No copy of ours: Wine reads the secret (the pointer is `PUCHAR` but never written).
        // Wine's key keeps its own heap copy, freed without zeroing (`key_destroy` -> `free`);
        // that copy is outside our reach, which is why this stand-in is used only on the rare
        // mixed-handle paths.
        // SAFETY: Wine's alg handle, an out pointer, the secret's bytes (read only).
        let r = unsafe {
            gen_key(
                alg,
                &mut key,
                ptr::null_mut(),
                0,
                st.secret.as_ptr().cast_mut(),
                st.secret.len() as u32,
                0,
            )
        };
        let t = Self { alg, key };
        (r == STATUS_SUCCESS).then_some(t)
    }
}

impl Drop for TempKey {
    fn drop(&mut self) {
        // SAFETY: Wine's exports with these signatures, on the handles this guard owns.
        unsafe {
            if self.key != 0
                && let Some(d) = sys::wine::<DestroyFn>("BCryptDestroyKey")
            {
                let _ = d(self.key);
            }
            if let Some(c) = sys::wine::<CloseFn>("BCryptCloseAlgorithmProvider") {
                let _ = c(self.alg, 0);
            }
        }
    }
}

/// A key's lock (a poisoned lock is still the key's state: nothing of ours panics with it held,
/// panic=abort).
fn lock(k: &KeyObj) -> MutexGuard<'_, KeyState> {
    k.inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The locks of two different keys in one global order (by address), returned as (a, b).
fn lock_pair<'a>(
    a: &'a KeyObj,
    b: &'a KeyObj,
) -> (MutexGuard<'a, KeyState>, MutexGuard<'a, KeyState>) {
    debug_assert!(!ptr::eq(a, b));
    if (ptr::from_ref(a) as usize) < (ptr::from_ref(b) as usize) {
        let ga = lock(a);
        (ga, lock(b))
    } else {
        let gb = lock(b);
        (lock(a), gb)
    }
}

/// Our key object behind a handle, if it is one.
///
/// # Safety
/// As [`obj::classify`].
unsafe fn key_of<'a>(h: usize) -> Option<&'a KeyObj> {
    // SAFETY: the caller's handle; a live object of ours.
    match unsafe { obj::classify(h) } {
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        Handle::Key(p) => Some(unsafe { &*p }),
        _ => None,
    }
}

/// The handle Wine's copy understands for `alg` (verify mode runs Wine on the same call): our
/// algorithm's stand-in, a pseudo-handle itself, anything else unchanged.
///
/// # Safety
/// As [`obj::classify`].
unsafe fn wine_alg_for(alg: usize) -> usize {
    // SAFETY: the caller's handle.
    unsafe { alg_view(alg) }
        .and_then(|v| wine_alg(&v))
        .unwrap_or(alg)
}

// ---- algorithm providers ----

pub unsafe fn open_algorithm_provider(
    handle: *mut usize,
    id: *const u16,
    implementation: *const u16,
    flags: u32,
) -> Option<i32> {
    if !SERVES || handle.is_null() || id.is_null() || flags & !(HMAC_FLAG | REUSABLE_FLAG) != 0 {
        return None;
    }
    // SAFETY: the caller's NUL-terminated strings.
    let kind = Kind::from_name(unsafe { wstr(id) }?)?;
    if (kind == Kind::Aes && !AES_AVAILABLE) || !in_scope(kind) {
        return None;
    }
    if kind.is_asym() && flags != 0 {
        return None;
    }
    if !implementation.is_null() {
        // SAFETY: as above.
        let i = unsafe { wstr(implementation) }?;
        if !obj::eq_wide("Microsoft Primitive Provider", i) {
            return None;
        }
    }
    if creators_off() {
        return None;
    }
    // SAFETY: the caller's out pointer (checked non-null).
    unsafe { handle.write_unaligned(Box::into_raw(Alg::new(kind, flags)) as usize) };
    Some(STATUS_SUCCESS)
}

pub unsafe fn close_algorithm_provider(h: usize, _flags: u32) -> Option<i32> {
    // SAFETY: the caller's handle.
    match unsafe { obj::classify(h) } {
        Handle::Alg(p) => {
            // SAFETY: our live object.
            let s = unsafe { (*p).shadow.swap(0, Ordering::AcqRel) };
            if s != 0 {
                // SAFETY: Wine's export, on Wine's handle we opened.
                if let Some(c) = unsafe { sys::wine::<CloseFn>("BCryptCloseAlgorithmProvider") } {
                    // SAFETY: as above.
                    let _ = unsafe { c(s, 0) };
                }
            }
            // SAFETY: made by Box::into_raw in open; the caller gives it up.
            unsafe { obj::destroy(p.cast_mut()) };
            Some(STATUS_SUCCESS)
        }
        Handle::Pseudo(..) => Some(STATUS_INVALID_HANDLE),
        _ => None,
    }
}

/// Writes a ULONG property: Wine's size rules.
///
/// # Safety
/// `res` is writable; `buf` is null or holds `count` bytes.
unsafe fn put_u32(v: u32, buf: *mut u8, count: u32, res: *mut u32) -> i32 {
    // SAFETY: the caller's pointers.
    unsafe {
        res.write_unaligned(4);
        if count < 4 {
            return STATUS_BUFFER_TOO_SMALL;
        }
        if !buf.is_null() {
            buf.cast::<u32>().write_unaligned(v);
        }
    }
    STATUS_SUCCESS
}

/// Writes a three-ULONG lengths struct (KeyLengths, AuthTagLength).
///
/// # Safety
/// As [`put_u32`].
unsafe fn put_lengths(v: [u32; 3], buf: *mut u8, count: u32, res: *mut u32) -> i32 {
    // SAFETY: the caller's pointers.
    unsafe {
        res.write_unaligned(12);
        if !buf.is_null() {
            if count < 12 {
                return STATUS_BUFFER_TOO_SMALL;
            }
            for (i, x) in v.iter().enumerate() {
                buf.add(i * 4).cast::<u32>().write_unaligned(*x);
            }
        }
    }
    STATUS_SUCCESS
}

/// Writes a wide string property of `ret` bytes (Wine: AlgorithmName exact, ChainingMode 64).
///
/// # Safety
/// As [`put_u32`].
unsafe fn put_str(s: &str, ret: u32, buf: *mut u8, count: u32, res: *mut u32) -> i32 {
    let w = wide_z(s);
    // SAFETY: the caller's pointers; the copy is at most `ret` <= `count` bytes.
    unsafe {
        res.write_unaligned(ret);
        if count < ret {
            return STATUS_BUFFER_TOO_SMALL;
        }
        if !buf.is_null() {
            ptr::copy_nonoverlapping(w.as_ptr().cast::<u8>(), buf, w.len() * 2);
        }
    }
    STATUS_SUCCESS
}

/// Wine's generic_alg_property (+ HashBlockLength, which Windows has); None: not a generic one.
unsafe fn generic_property(
    kind: Kind,
    p: &[u16],
    buf: *mut u8,
    count: u32,
    res: *mut u32,
) -> Option<i32> {
    // SAFETY (all arms): the caller's pointers.
    if obj::eq_wide("ObjectLength", p) {
        let l = kind.object_length();
        return Some(if l == 0 {
            STATUS_NOT_SUPPORTED
        } else {
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            unsafe { put_u32(l, buf, count, res) }
        });
    }
    if obj::eq_wide("HashDigestLength", p) {
        return Some(match kind {
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            Kind::Hash(a) => unsafe { put_u32(a.output_len() as u32, buf, count, res) },
            _ => STATUS_NOT_SUPPORTED,
        });
    }
    if obj::eq_wide("AlgorithmName", p) {
        let n = kind.name();
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return Some(unsafe { put_str(n, ((n.len() + 1) * 2) as u32, buf, count, res) });
    }
    if obj::eq_wide("HashBlockLength", p)
        && let Kind::Hash(a) = kind
    {
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return Some(unsafe { put_u32(a.block_len() as u32, buf, count, res) });
    }
    None
}

/// Wine's get_aes_property.
unsafe fn aes_property(mode: Mode, p: &[u16], buf: *mut u8, count: u32, res: *mut u32) -> i32 {
    // SAFETY (all arms): the caller's pointers.
    if obj::eq_wide("BlockLength", p) {
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return unsafe { put_u32(16, buf, count, res) };
    }
    if obj::eq_wide("ChainingMode", p) {
        if mode == Mode::Ccm {
            return STATUS_NOT_IMPLEMENTED;
        }
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return unsafe { put_str(mode.name(), 64, buf, count, res) };
    }
    if obj::eq_wide("KeyLengths", p) {
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return unsafe { put_lengths([128, 256, 64], buf, count, res) };
    }
    if obj::eq_wide("AuthTagLength", p) {
        if mode != Mode::Gcm {
            return STATUS_NOT_SUPPORTED;
        }
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        return unsafe { put_lengths([12, 16, 1], buf, count, res) };
    }
    STATUS_NOT_IMPLEMENTED
}

pub unsafe fn get_property(
    h: usize,
    prop: *const u16,
    buf: *mut u8,
    count: u32,
    res: *mut u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let c = unsafe { obj::classify(h) };
    if !matches!(
        c,
        Handle::Alg(_) | Handle::Pseudo(..) | Handle::Hash(_) | Handle::Key(_) | Handle::PubKey(_)
    ) {
        return None;
    }
    let wine_get = |w: usize| {
        // SAFETY: Wine's export with this signature, the caller's arguments with Wine's handle.
        unsafe { sys::wine::<GetPropFn>("BCryptGetProperty") }
            .map(|f| unsafe { f(w, prop, buf, count, res, _flags) })
    };
    // asymmetric algorithms: every property is Wine's (PaddingSchemes, ECCCurveName ...)
    // SAFETY: the caller's handle.
    if let Some(v) = unsafe { alg_view(h) }
        && v.kind.is_asym()
    {
        return wine_get(wine_alg(&v)?);
    }
    if prop.is_null() || res.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: a NUL-terminated name.
    let Some(p) = (unsafe { wstr(prop) }) else {
        return Some(STATUS_NOT_IMPLEMENTED);
    };
    // SAFETY (all arms): the caller's pointers; our live objects.
    Some(match c {
        Handle::PubKey(k) => {
            // SAFETY: our live object.
            let k = unsafe { &*k };
            if obj::eq_wide("KeyStrength", p) {
                // SAFETY: the caller's pointers (checked above).
                unsafe { put_u32(k.strength, buf, count, res) }
            } else {
                match shadow_or(k) {
                    Ok(w) => wine_get(w)?,
                    Err(e) => e,
                }
            }
        }
        Handle::Hash(o) => {
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            let kind = Kind::Hash(unsafe { (*o).alg });
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            unsafe { generic_property(kind, p, buf, count, res) }.unwrap_or(STATUS_NOT_IMPLEMENTED)
        }
        Handle::Key(k) => {
            // no lock: the length and mode mirrors (the caller's buffer is written lock-free)
            // SAFETY: our live object.
            let k = unsafe { &*k };
            if obj::eq_wide("KeyStrength", p) {
                // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
                unsafe { put_u32((k.secret_len * 8) as u32, buf, count, res) }
            } else if obj::eq_wide("AuthTagLength", p) {
                STATUS_NOT_SUPPORTED
            } else {
                // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
                unsafe { aes_property(k.mode(), p, buf, count, res) }
            }
        }
        _ => {
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            let v = unsafe { alg_view(h) }?;
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            if let Some(r) = unsafe { generic_property(v.kind, p, buf, count, res) } {
                r
            } else if v.kind == Kind::Aes {
                // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
                unsafe { aes_property(v.mode, p, buf, count, res) }
            } else {
                STATUS_NOT_IMPLEMENTED
            }
        }
    })
}

pub unsafe fn set_property(
    h: usize,
    prop: *const u16,
    value: *mut u8,
    size: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let c = unsafe { obj::classify(h) };
    match c {
        Handle::Pseudo(..) => return Some(STATUS_ACCESS_DENIED),
        Handle::Alg(_) | Handle::Key(_) => {}
        // a hash object: Wine answers INVALID_HANDLE ("unknown magic"); the same for anything else
        Handle::Hash(_) => return Some(STATUS_INVALID_HANDLE),
        Handle::PubKey(k) => {
            // SAFETY: our live object.
            let w = match shadow_or(unsafe { &*k }) {
                Ok(w) => w,
                Err(e) => return Some(e),
            };
            // SAFETY: Wine's export, the caller's arguments with the stand-in key.
            let f = unsafe { sys::wine::<SetPropFn>("BCryptSetProperty") }?;
            // SAFETY: as above.
            return Some(unsafe { f(w, prop, value, size, _flags) });
        }
        _ => return None,
    }
    if let Handle::Alg(a) = c
        // SAFETY: our live object.
        && unsafe { (*a).kind.is_asym() }
    {
        // SAFETY: the caller's handle (ours).
        let w = wine_alg(&unsafe { alg_view(h) }?)?;
        // SAFETY: Wine's export, the caller's arguments with the stand-in algorithm.
        let f = unsafe { sys::wine::<SetPropFn>("BCryptSetProperty") }?;
        // SAFETY: as above.
        return Some(unsafe { f(w, prop, value, size, _flags) });
    }
    if prop.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: a NUL-terminated name.
    let Some(p) = (unsafe { wstr(prop) }) else {
        return Some(STATUS_NOT_IMPLEMENTED);
    };
    let is_mode = obj::eq_wide("ChainingMode", p);
    // the value of ChainingMode is a NUL-terminated wide string
    // SAFETY: as above, when non-null.
    let mode_val = || {
        if value.is_null() {
            None
        } else {
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            unsafe { wstr(value.cast::<u16>()) }
        }
    };
    Some(match c {
        Handle::Alg(a) => {
            // SAFETY: our live object.
            let a = unsafe { &*a };
            if a.kind != Kind::Aes || !is_mode {
                STATUS_NOT_IMPLEMENTED
            } else {
                match mode_val() {
                    None => STATUS_INVALID_PARAMETER,
                    Some(v) => match Mode::from_name(v) {
                        Some(m) => {
                            a.mode.store(m as u32, Ordering::Relaxed);
                            STATUS_SUCCESS
                        }
                        None => STATUS_NOT_IMPLEMENTED,
                    },
                }
            }
        }
        Handle::Key(k) => {
            // SAFETY: our live object.
            let k = unsafe { &*k };
            if is_mode {
                // the caller's value is read before the lock is taken
                match mode_val() {
                    None => STATUS_INVALID_PARAMETER,
                    Some(v) => match Mode::from_name(v) {
                        Some(m) => {
                            let mut st = k
                                .inner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            k.set_mode(&mut st, m);
                            STATUS_SUCCESS
                        }
                        None => STATUS_NOT_IMPLEMENTED,
                    },
                }
            } else if obj::eq_wide("KeyLength", p) {
                // Wine stores it for asymmetric keys only; a symmetric key keeps its length
                if size < 4 {
                    STATUS_INVALID_PARAMETER
                } else {
                    STATUS_SUCCESS
                }
            } else if obj::eq_wide("DHParameters", p) {
                STATUS_INVALID_PARAMETER
            } else {
                STATUS_NOT_IMPLEMENTED
            }
        }
        _ => unreachable!(),
    })
}

// ---- hashes ----

fn new_hash_state(alg: hash::Alg, hmac: bool, secret: &[u8]) -> HashState {
    if hmac {
        HashState::Mac(Hmac::new(alg, secret))
    } else {
        HashState::Plain(Hasher::new(alg))
    }
}

pub unsafe fn create_hash(
    alg: usize,
    ret: *mut usize,
    _object: *mut u8,
    _object_len: u32,
    secret: *mut u8,
    secret_len: u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    if creators_off() {
        return None;
    }
    if flags & !REUSABLE_FLAG != 0 {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    if ret.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // a secret needs an HMAC provider (Wine's create_hash, shared with BCryptHash: hash_once)
    if !secret.is_null() && v.flags & HMAC_FLAG == 0 {
        return Some(STATUS_INVALID_PARAMETER);
    }
    let Kind::Hash(a) = v.kind else {
        return Some(STATUS_NOT_IMPLEMENTED);
    };
    // SAFETY: the caller's secret.
    let Some(s) = (unsafe { bytes(secret, secret_len) }) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    let reusable = (v.flags | flags) & REUSABLE_FLAG != 0;
    // the HMAC key schedule hashes the secret: DIT for it, after the secret was touched
    // SAFETY: the caller's secret.
    unsafe { probe(s.as_ptr(), s.len(), false) };
    let _dit = vmmate_crypto::Dit::on();
    let o = HashObj::new(a, new_hash_state(a, v.flags & HMAC_FLAG != 0, s), reusable);
    // SAFETY: the caller's out pointer.
    unsafe { ret.write_unaligned(Box::into_raw(o) as usize) };
    Some(STATUS_SUCCESS)
}

/// # Safety
/// As [`obj::classify`].
unsafe fn hash_of<'a>(h: usize) -> Option<&'a mut HashObj> {
    // SAFETY: the caller's handle; our live object. Like Windows, a hash object is not safe for
    // concurrent use: the caller serialises calls on one handle.
    match unsafe { obj::classify(h) } {
        // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
        Handle::Hash(p) => Some(unsafe { &mut *p }),
        _ => None,
    }
}

pub unsafe fn hash_data(h: usize, input: *mut u8, size: u32, _flags: u32) -> Option<i32> {
    // SAFETY: the caller's handle.
    let o = unsafe { hash_of(h) }?;
    if o.spent {
        return Some(STATUS_INVALID_HANDLE);
    }
    if input.is_null() {
        return Some(STATUS_SUCCESS);
    }
    // SAFETY: `size` readable bytes, probed before DIT is set.
    unsafe { probe(input, size as usize, false) };
    let _dit = vmmate_crypto::Dit::on();
    // SAFETY: as above.
    o.state
        .update(unsafe { core::slice::from_raw_parts(input, size as usize) });
    Some(STATUS_SUCCESS)
}

pub unsafe fn finish_hash(h: usize, output: *mut u8, size: u32, _flags: u32) -> Option<i32> {
    // SAFETY: the caller's handle.
    let o = unsafe { hash_of(h) }?;
    if output.is_null() || size as usize != o.alg.output_len() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    if o.spent {
        return Some(STATUS_INVALID_HANDLE);
    }
    let mut d = [0u8; MAX_OUTPUT];
    // SAFETY: `size` writable bytes, probed before DIT is set.
    unsafe { probe(output, size as usize, true) };
    let _dit = vmmate_crypto::Dit::on();
    o.state.finish_into(&mut d);
    // SAFETY: `size` writable bytes.
    unsafe { ptr::copy_nonoverlapping(d.as_ptr(), output, size as usize) };
    vmmate_crypto::zeroize(&mut d);
    Some(STATUS_SUCCESS)
}

pub unsafe fn duplicate_hash(
    h: usize,
    copy: *mut usize,
    _object: *mut u8,
    _object_len: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let o = unsafe { hash_of(h) }?;
    if copy.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    let mut d = HashObj::new(o.alg, o.state.clone(), o.reusable);
    d.spent = o.spent;
    // SAFETY: the caller's out pointer.
    unsafe { copy.write_unaligned(Box::into_raw(d) as usize) };
    Some(STATUS_SUCCESS)
}

pub unsafe fn destroy_hash(h: usize) -> Option<i32> {
    // SAFETY: the caller's handle.
    match unsafe { obj::classify(h) } {
        Handle::Hash(p) => {
            // SAFETY: made by Box::into_raw; the caller gives it up.
            unsafe { obj::destroy(p) };
            Some(STATUS_SUCCESS)
        }
        _ => None,
    }
}

/// `BCryptHash` into `out` (exactly the digest length).
unsafe fn hash_once(
    v: &AlgView<'_>,
    secret: *mut u8,
    secret_len: u32,
    input: *mut u8,
    input_len: u32,
    out: &mut [u8],
) -> i32 {
    // a secret needs an HMAC provider (Windows; Wine's create_hash, bcrypt_main.c; its test
    // tests/bcrypt.c:464)
    if !secret.is_null() && v.flags & HMAC_FLAG == 0 {
        return STATUS_INVALID_PARAMETER;
    }
    let Kind::Hash(a) = v.kind else {
        return STATUS_NOT_IMPLEMENTED;
    };
    // SAFETY: the caller's buffers.
    let (Some(s), Some(m)) = (unsafe { bytes(secret, secret_len) }, unsafe {
        bytes(input, input_len)
    }) else {
        return STATUS_INVALID_PARAMETER;
    };
    // SAFETY: the caller's buffers, probed before DIT is set.
    unsafe {
        probe(s.as_ptr(), s.len(), false);
        probe(m.as_ptr(), m.len(), false);
    }
    let _dit = vmmate_crypto::Dit::on();
    let mut st = new_hash_state(a, v.flags & HMAC_FLAG != 0, s);
    st.update(m);
    st.finish_into(out);
    STATUS_SUCCESS
}

fn hash_len(k: Kind) -> usize {
    match k {
        Kind::Hash(a) => a.output_len(),
        _ => 0,
    }
}

pub unsafe fn hash(
    alg: usize,
    secret: *mut u8,
    secret_len: u32,
    input: *mut u8,
    input_len: u32,
    output: *mut u8,
    output_len: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    if output.is_null() || output_len as usize != hash_len(v.kind) {
        return Some(STATUS_INVALID_PARAMETER);
    }
    let mut d = [0u8; MAX_OUTPUT];
    let n = output_len as usize;
    // SAFETY: the caller's buffers.
    let r = unsafe { hash_once(&v, secret, secret_len, input, input_len, &mut d[..n]) };
    if r == STATUS_SUCCESS {
        // SAFETY: `n` writable bytes.
        unsafe { ptr::copy_nonoverlapping(d.as_ptr(), output, n) };
    }
    vmmate_crypto::zeroize(&mut d);
    Some(r)
}

type HashFn = unsafe extern "system" fn(usize, *mut u8, u32, *mut u8, u32, *mut u8, u32) -> i32;

/// Verify mode for `BCryptHash`: Wine writes the caller's buffer, ours a private one.
pub unsafe fn verify_hash(
    w: HashFn,
    alg: usize,
    secret: *mut u8,
    secret_len: u32,
    input: *mut u8,
    input_len: u32,
    output: *mut u8,
    output_len: u32,
) -> vmmate_modrt::Verified<i32> {
    use vmmate_modrt::Verified;
    // SAFETY: Wine's export with the caller's arguments.
    let wr = unsafe {
        w(
            wine_alg_for(alg),
            secret,
            secret_len,
            input,
            input_len,
            output,
            output_len,
        )
    };
    let mut mine = vec![0u8; output_len as usize];
    // SAFETY: the caller's arguments with a private output.
    match unsafe {
        hash(
            alg,
            secret,
            secret_len,
            input,
            input_len,
            mine.as_mut_ptr(),
            output_len,
        )
    } {
        None => Verified::Declined(wr),
        Some(r) => {
            // SAFETY: Wine wrote `output_len` bytes on success.
            let same = r == wr
                && (r != STATUS_SUCCESS
                    || unsafe { core::slice::from_raw_parts(output, output_len as usize) }
                        == mine.as_slice());
            if same {
                Verified::Same(wr)
            } else {
                Verified::Differed(wr)
            }
        }
    }
}

pub unsafe fn derive_key_capi(
    h: usize,
    halg: usize,
    key: *mut u8,
    key_len: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let o = unsafe { hash_of(h) }?;
    let hl = o.alg.output_len();
    if key.is_null() || key_len == 0 || key_len as usize > 2 * hl {
        return Some(STATUS_INVALID_PARAMETER);
    }
    if halg != 0 {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    if o.spent {
        return Some(STATUS_INVALID_HANDLE);
    }
    // SAFETY: `key_len` writable bytes, probed before DIT is set.
    unsafe { probe(key, key_len as usize, true) };
    let _dit = vmmate_crypto::Dit::on();
    let mut buf = [0u8; 2 * MAX_OUTPUT];
    o.state.finish_into(&mut buf[..hl]);
    if hl < key_len as usize {
        // CryptDeriveKey's expansion: H(0x36-pad ^ h) || H(0x5c-pad ^ h), 64-byte pads
        let mut p1 = [0x36u8; 64];
        let mut p2 = [0x5cu8; 64];
        for i in 0..hl.min(64) {
            p1[i] ^= buf[i];
            p2[i] ^= buf[i];
        }
        o.state.reset();
        o.state.update(&p1);
        o.state.finish_into(&mut buf[..hl]);
        o.state.reset();
        o.state.update(&p2);
        let (_, hi) = buf.split_at_mut(hl);
        o.state.finish_into(&mut hi[..hl]);
        vmmate_crypto::zeroize(&mut p1);
        vmmate_crypto::zeroize(&mut p2);
    }
    // SAFETY: `key_len` writable bytes.
    unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), key, key_len as usize) };
    vmmate_crypto::zeroize(&mut buf);
    o.spent = !o.reusable;
    Some(STATUS_SUCCESS)
}

// ---- RNG and PBKDF2 ----

pub unsafe fn derive_key_pbkdf2(
    alg: usize,
    pwd: *mut u8,
    pwd_len: u32,
    salt: *mut u8,
    salt_len: u32,
    iterations: u64,
    dk: *mut u8,
    dk_len: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    let Kind::Hash(a) = v.kind else {
        // hash length 0: Wine's dk_len check fails first
        return Some(STATUS_INVALID_PARAMETER);
    };
    if dk_len == 0 || dk.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller's buffers.
    let (Some(p), Some(s)) = (unsafe { bytes(pwd, pwd_len) }, unsafe {
        bytes(salt, salt_len)
    }) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    if iterations == 0 {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller's buffers, probed before DIT is set.
    unsafe {
        probe(p.as_ptr(), p.len(), false);
        probe(s.as_ptr(), s.len(), false);
        probe(dk, dk_len as usize, true);
    }
    // SAFETY: `dk_len` writable bytes.
    let out = unsafe { core::slice::from_raw_parts_mut(dk, dk_len as usize) };
    let _dit = vmmate_crypto::Dit::on();
    if v.flags & HMAC_FLAG != 0 {
        vmmate_crypto::hmac::pbkdf2(a, p, s, iterations, out);
    } else {
        plain_pbkdf2(a, s, iterations, out);
    }
    Some(STATUS_SUCCESS)
}

/// Wine's PBKDF2 on an algorithm handle without the HMAC flag: the plain hash takes HMAC's place
/// (U1 = H(salt || INT(i)), Uj = H(Uj-1)); the password is not used.
fn plain_pbkdf2(a: hash::Alg, salt: &[u8], iterations: u64, out: &mut [u8]) {
    let hl = a.output_len();
    let mut u = [0u8; MAX_OUTPUT];
    let mut t = [0u8; MAX_OUTPUT];
    for (bi, chunk) in out.chunks_mut(hl).enumerate() {
        let mut h = Hasher::new(a);
        h.update(salt);
        h.update(&(bi as u32).wrapping_add(1).to_be_bytes());
        h.finish_into(&mut u);
        t[..hl].copy_from_slice(&u[..hl]);
        for _ in 1..iterations {
            h.update(&u[..hl]);
            h.finish_into(&mut u);
            for (x, y) in t[..hl].iter_mut().zip(&u[..hl]) {
                *x ^= y;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
    vmmate_crypto::zeroize(&mut u);
    vmmate_crypto::zeroize(&mut t);
}

type Pbkdf2Fn =
    unsafe extern "system" fn(usize, *mut u8, u32, *mut u8, u32, u64, *mut u8, u32, u32) -> i32;

/// Verify mode for `BCryptDeriveKeyPBKDF2` (Wine into the caller's buffer, ours into a private one).
pub unsafe fn verify_pbkdf2(
    w: Pbkdf2Fn,
    alg: usize,
    pwd: *mut u8,
    pwd_len: u32,
    salt: *mut u8,
    salt_len: u32,
    iterations: u64,
    dk: *mut u8,
    dk_len: u32,
    flags: u32,
) -> vmmate_modrt::Verified<i32> {
    use vmmate_modrt::Verified;
    // SAFETY: Wine's export with the caller's arguments.
    let wr = unsafe {
        w(
            wine_alg_for(alg),
            pwd,
            pwd_len,
            salt,
            salt_len,
            iterations,
            dk,
            dk_len,
            flags,
        )
    };
    let mut mine = vec![0u8; dk_len as usize];
    let mp = if dk.is_null() {
        ptr::null_mut()
    } else {
        mine.as_mut_ptr()
    };
    // SAFETY: the caller's arguments with a private output.
    match unsafe {
        derive_key_pbkdf2(
            alg, pwd, pwd_len, salt, salt_len, iterations, mp, dk_len, flags,
        )
    } {
        None => Verified::Declined(wr),
        Some(r) => {
            // SAFETY: Wine wrote dk_len bytes on success.
            let same = r == wr
                && (r != STATUS_SUCCESS
                    || unsafe { core::slice::from_raw_parts(dk, dk_len as usize) }
                        == mine.as_slice());
            vmmate_crypto::zeroize(&mut mine);
            if same {
                Verified::Same(wr)
            } else {
                Verified::Differed(wr)
            }
        }
    }
}

// ---- symmetric keys ----

/// Wine's key_symmetric_generate for AES: clamp above 256 bits, reject below 128 or off the 64-bit
/// steps. Ok(secret length to use).
fn aes_key_len(len: usize) -> Result<usize, i32> {
    if len > 32 {
        return Ok(32);
    }
    if len < 16 || !(len * 8 - 128).is_multiple_of(64) {
        return Err(STATUS_INVALID_PARAMETER);
    }
    Ok(len)
}

/// A new key of ours for `secret` (after Wine's length rules) into `*ret`.
///
/// # Safety
/// `ret` is writable.
unsafe fn new_key(mode: Mode, secret: &[u8], ret: *mut usize) -> i32 {
    let n = match aes_key_len(secret.len()) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let Some(st) = KeyState::new(mode, &secret[..n]) else {
        return STATUS_INVALID_PARAMETER;
    };
    // SAFETY: the caller's out pointer.
    unsafe { ret.write_unaligned(Box::into_raw(KeyObj::new(st)) as usize) };
    STATUS_SUCCESS
}

pub unsafe fn generate_symmetric_key(
    alg: usize,
    ret: *mut usize,
    _object: *mut u8,
    _object_len: u32,
    secret: *mut u8,
    secret_len: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    if creators_off() {
        return None;
    }
    if v.kind != Kind::Aes {
        // Wine: no block length -> INVALID_PARAMETER
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller's buffer.
    let (false, Some(s)) = (ret.is_null(), unsafe { bytes(secret, secret_len) }) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    // SAFETY: checked non-null.
    Some(unsafe { new_key(v.mode, s, ret) })
}

/// Wine's key-blob types (KEY_DATA, OPAQUE, AES wrap), the asymmetric ones, anything else.
enum Blob {
    KeyData,
    Opaque,
    AesWrap,
    /// a public or private blob of an asymmetric key (RSA, ECC, DSA, DH, generic, legacy DSA v2)
    Asym,
    Other,
}

/// The asymmetric blob types Wine's key_export knows, plus the generic PUBLICBLOB/PRIVATEBLOB.
const ASYM_BLOBS: [&str; 13] = [
    "RSAPUBLICBLOB",
    "RSAPRIVATEBLOB",
    "RSAFULLPRIVATEBLOB",
    "ECCPUBLICBLOB",
    "ECCPRIVATEBLOB",
    "DSAPUBLICBLOB",
    "DSAPRIVATEBLOB",
    "DHPUBLICBLOB",
    "DHPRIVATEBLOB",
    "PUBLICBLOB",
    "PRIVATEBLOB",
    "V2CAPIDSAPUBLICBLOB",
    "V2CAPIDSAPRIVATEBLOB",
];

fn blob(t: &[u16]) -> Blob {
    if obj::eq_wide("KeyDataBlob", t) {
        Blob::KeyData
    } else if obj::eq_wide("OpaqueKeyBlob", t) {
        Blob::Opaque
    } else if obj::eq_wide("Rfc3565KeyWrapBlob", t) {
        Blob::AesWrap
    } else if ASYM_BLOBS.iter().any(|n| obj::eq_wide(n, t)) {
        Blob::Asym
    } else {
        Blob::Other
    }
}

pub unsafe fn import_key(
    alg: usize,
    decrypt_key: usize,
    ty: *const u16,
    ret: *mut usize,
    object: *mut u8,
    object_len: u32,
    input: *mut u8,
    input_len: u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(decrypt_key) } {
        // a public key of ours as the unwrapping key: Wine's import with its shadow
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's handle.
        let a = unsafe { wine_alg_for(alg) };
        // SAFETY: Wine's export, the caller's arguments with the stand-ins.
        let f = unsafe { sys::wine::<ImportFn>("BCryptImportKey") }?;
        // SAFETY: as above.
        return Some(unsafe { f(a, w, ty, ret, object, object_len, input, input_len, flags) });
    }
    // SAFETY: the caller's handles.
    let (v, dk) = unsafe { (alg_view(alg), key_of(decrypt_key)) };
    let Some(v) = v else {
        // Wine's algorithm with our decrypting key: a Wine copy of our key stands in
        let dk = dk?;
        // the lock only while Wine copies the secret: Wine's import then reads the caller's
        // buffers with nothing of ours held
        let t = TempKey::new(
            &dk.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )?;
        // SAFETY: Wine's export, the caller's arguments with the stand-in key.
        let f = unsafe { sys::wine::<ImportFn>("BCryptImportKey") }?;
        // SAFETY: as above.
        return Some(unsafe {
            f(
                alg, t.key, ty, ret, object, object_len, input, input_len, flags,
            )
        });
    };
    if creators_off() {
        return None;
    }
    if v.kind != Kind::Aes || (decrypt_key != 0 && dk.is_none()) {
        // not AES, or a Wine decrypting key: Wine's stand-in algorithm answers
        let w = wine_alg(&v)?;
        // SAFETY: Wine's export, the caller's arguments with the stand-in algorithm.
        let f = unsafe { sys::wine::<ImportFn>("BCryptImportKey") }?;
        // SAFETY: as above.
        return Some(unsafe {
            f(
                w,
                decrypt_key,
                ty,
                ret,
                object,
                object_len,
                input,
                input_len,
                flags,
            )
        });
    }
    // SAFETY: the caller's string and buffer.
    let (Some(t), Some(inp), false) = (
        unsafe { wstr(ty) },
        unsafe { bytes(input, input_len) },
        ret.is_null(),
    ) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    if input.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    let b = blob(t);
    if dk.is_some() && !matches!(b, Blob::AesWrap) {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    let rd = |o: usize| u32::from_le_bytes([inp[o], inp[o + 1], inp[o + 2], inp[o + 3]]);
    Some(match b {
        Blob::KeyData => {
            if inp.len() < 12 {
                return Some(STATUS_BUFFER_TOO_SMALL);
            }
            if rd(0) != KEY_DATA_BLOB_MAGIC || rd(4) != 1 {
                return Some(STATUS_INVALID_PARAMETER);
            }
            let n = rd(8) as usize;
            if n.checked_add(12).is_none_or(|e| e > inp.len()) {
                return Some(STATUS_INVALID_PARAMETER);
            }
            // SAFETY: checked non-null.
            unsafe { new_key(v.mode, &inp[12..12 + n], ret) }
        }
        Blob::Opaque => {
            if inp.len() < 4 {
                return Some(STATUS_BUFFER_TOO_SMALL);
            }
            let n = rd(0) as usize;
            if n.checked_add(4).is_none_or(|e| e > inp.len()) {
                return Some(STATUS_INVALID_PARAMETER);
            }
            // SAFETY: checked non-null.
            unsafe { new_key(v.mode, &inp[4..4 + n], ret) }
        }
        Blob::AesWrap => {
            let Some(dk) = dk else {
                return Some(STATUS_INVALID_PARAMETER);
            };
            if inp.len() < 8 {
                return Some(STATUS_INVALID_PARAMETER);
            }
            let n = inp.len() - 8;
            if !matches!(n, 16 | 24 | 32) {
                // an AES-128/192/256 key, as Windows (Wine also refuses 24, a bug of its own, and
                // unwraps any longer blob into a 32-byte stack buffer)
                return Some(STATUS_INVALID_PARAMETER);
            }
            let mut plain = [0u8; 32];
            // SAFETY: the caller's blob, read under the lock below.
            unsafe { probe(inp.as_ptr(), inp.len(), false) };
            let ok = {
                let st = dk
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                unwrap_with(&st, inp, &mut plain[..n])
            };
            let r = if ok {
                // SAFETY: checked non-null.
                unsafe { new_key(v.mode, &plain[..n], ret) }
            } else {
                STATUS_UNSUCCESSFUL
            };
            vmmate_crypto::zeroize(&mut plain);
            r
        }
        Blob::Asym | Blob::Other => STATUS_NOT_IMPLEMENTED,
    })
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn unwrap_with(kek: &KeyState, wrapped: &[u8], out: &mut [u8]) -> bool {
    let _dit = vmmate_crypto::Dit::on();
    vmmate_crypto::aes::key_unwrap(&kek.aes, wrapped, out)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
fn unwrap_with(_kek: &KeyState, _wrapped: &[u8], _out: &mut [u8]) -> bool {
    false
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
fn wrap_with(kek: &KeyState, plain: &[u8], out: &mut [u8]) {
    let _dit = vmmate_crypto::Dit::on();
    vmmate_crypto::aes::key_wrap(&kek.aes, plain, out);
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
fn wrap_with(_kek: &KeyState, _plain: &[u8], _out: &mut [u8]) {}

pub unsafe fn export_key(
    key: usize,
    encrypt_key: usize,
    ty: *const u16,
    output: *mut u8,
    output_len: u32,
    size: *mut u32,
    flags: u32,
) -> Option<i32> {
    let f = || {
        // SAFETY: Wine's export with this signature.
        unsafe { sys::wine::<ExportFn>("BCryptExportKey") }
    };
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        // one of our public keys: Wine exports its shadow (the wrapping key mapped too)
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: the caller's handle.
        if let Some(ek) = unsafe { key_of(encrypt_key) } {
            let t = TempKey::new(&lock(ek))?;
            // SAFETY: the caller's arguments with the stand-ins.
            return Some(unsafe { f()?(w, t.key, ty, output, output_len, size, flags) });
        }
        // SAFETY: the caller's handle. A public key of ours whose Wine copy cannot be made is
        // never handed to Wine as our raw object pointer.
        let Some(e) = (unsafe { wine_key(encrypt_key) }) else {
            return Some(STATUS_NOT_IMPLEMENTED);
        };
        // SAFETY: the caller's arguments with the stand-ins.
        return Some(unsafe { f()?(w, e, ty, output, output_len, size, flags) });
    }
    // a public key of ours as the wrapping key stands as its shadow (a Wine key) below
    // SAFETY: the caller's handle. No Wine copy of ours: not implemented (never our raw pointer).
    let Some(encrypt_key) = (unsafe { wine_key(encrypt_key) }) else {
        return Some(STATUS_NOT_IMPLEMENTED);
    };
    // SAFETY: the caller's handles.
    let (k, ek) = unsafe { (key_of(key), key_of(encrypt_key)) };
    let Some(k) = k else {
        // Wine's key with our encrypting key: a Wine copy of ours stands in
        let ek = ek?;
        let t = TempKey::new(
            &ek.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )?;
        // SAFETY: the caller's arguments with the stand-in key.
        return Some(unsafe { f()?(key, t.key, ty, output, output_len, size, flags) });
    };
    if encrypt_key != 0 && ek.is_none() {
        // our key wrapped by a Wine key
        let t = TempKey::new(
            &k.inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )?;
        // SAFETY: the caller's arguments with the stand-in key.
        return Some(unsafe { f()?(t.key, encrypt_key, ty, output, output_len, size, flags) });
    }
    // SAFETY: the caller's string.
    let (Some(t), false) = (unsafe { wstr(ty) }, size.is_null()) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    let b = blob(t);
    if ek.is_some() && !matches!(b, Blob::AesWrap) {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    // what the blob writes at most (a 12-byte header or the 8-byte wrap + a <= 32-byte secret),
    // probed before any lock
    // SAFETY: the caller's buffers.
    unsafe {
        probe(size.cast(), 4, true);
        probe(output, (output_len as usize).min(12 + k.secret_len), true);
    }
    // one lock, or both in one global order (by address) when another key of ours wraps this
    // one: A-wraps-B and B-wraps-A on two threads cannot deadlock
    let (st, kek) = match ek {
        Some(e) if matches!(b, Blob::AesWrap) && !ptr::eq(e, k) => {
            let (a, w) = lock_pair(k, e);
            (a, Some(w))
        }
        _ => (lock(k), None),
    };
    let n = st.secret.len();
    // SAFETY (all arms): the caller's out pointers; copies bounded by the checked sizes.
    Some(match b {
        Blob::KeyData | Blob::Opaque => {
            let hdr = if matches!(b, Blob::KeyData) { 12 } else { 4 };
            let req = (hdr + n) as u32;
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            unsafe { size.write_unaligned(req) };
            if output_len < req {
                return Some(STATUS_BUFFER_TOO_SMALL);
            }
            if !output.is_null() {
                let mut h = [0u8; 12];
                if hdr == 12 {
                    h[..4].copy_from_slice(&KEY_DATA_BLOB_MAGIC.to_le_bytes());
                    h[4..8].copy_from_slice(&1u32.to_le_bytes());
                    h[8..12].copy_from_slice(&(n as u32).to_le_bytes());
                } else {
                    h[..4].copy_from_slice(&(n as u32).to_le_bytes());
                }
                // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
                unsafe {
                    ptr::copy_nonoverlapping(h.as_ptr(), output, hdr);
                    ptr::copy_nonoverlapping(st.secret.as_ptr(), output.add(hdr), n);
                }
            }
            STATUS_SUCCESS
        }
        Blob::AesWrap => {
            if ek.is_none() {
                return Some(STATUS_INVALID_PARAMETER);
            }
            let req = (n + 8) as u32;
            // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
            unsafe { size.write_unaligned(req) };
            if !output.is_null() {
                if output_len < req {
                    return Some(STATUS_BUFFER_TOO_SMALL);
                }
                let mut w = [0u8; 40];
                match &kek {
                    Some(kek) => wrap_with(kek, &st.secret, &mut w[..n + 8]),
                    None => wrap_with(&st, &st.secret, &mut w[..n + 8]),
                }
                // SAFETY: the caller's pointers (checked above) and our live objects, per the export's contract.
                unsafe { ptr::copy_nonoverlapping(w.as_ptr(), output, n + 8) };
                vmmate_crypto::zeroize(&mut w);
            }
            STATUS_SUCCESS
        }
        // an asymmetric blob of a symmetric key: STATUS_NOT_SUPPORTED, "the specified BLOB type is
        // not supported by the provider" (MSDN BCryptExportKey). Wine hands the symmetric key to its
        // asymmetric export (union type confusion) and answers STATUS_INVALID_HANDLE by accident.
        Blob::Asym => STATUS_NOT_SUPPORTED,
        // unknown types: Wine's answer (its key_export FIXME), unverified on Windows
        Blob::Other => STATUS_NOT_IMPLEMENTED,
    })
}

pub unsafe fn duplicate_key(
    key: usize,
    copy: *mut usize,
    _object: *mut u8,
    _object_len: u32,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        if copy.is_null() {
            return Some(STATUS_INVALID_PARAMETER);
        }
        // SAFETY: the caller's out pointer.
        unsafe { copy.write_unaligned(Box::into_raw(pk.duplicate()) as usize) };
        return Some(STATUS_SUCCESS);
    }
    // SAFETY: the caller's handle.
    let k = unsafe { key_of(key) }?;
    if copy.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    let st = k
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Wine copies the secret and mode only (no IV, a fresh chaining state)
    let Some(d) = KeyState::new(st.mode, &st.secret) else {
        return Some(STATUS_INVALID_PARAMETER);
    };
    // SAFETY: the caller's out pointer.
    unsafe { copy.write_unaligned(Box::into_raw(KeyObj::new(d)) as usize) };
    Some(STATUS_SUCCESS)
}

pub unsafe fn destroy_key(key: usize) -> Option<i32> {
    // SAFETY: the caller's handle.
    match unsafe { obj::classify(key) } {
        Handle::Key(p) => {
            // SAFETY: made by Box::into_raw; the caller gives it up.
            unsafe { obj::destroy(p.cast_mut()) };
            Some(STATUS_SUCCESS)
        }
        Handle::PubKey(p) => {
            // SAFETY: our live object; the caller gives it up.
            unsafe { asym::destroy(p) };
            Some(STATUS_SUCCESS)
        }
        _ => None,
    }
}

/// BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[repr(C)]
#[allow(
    dead_code,
    reason = "the whole Windows layout; Wine reads only some fields too"
)]
struct AuthInfo {
    cb_size: u32,
    version: u32,
    nonce: *mut u8,
    cb_nonce: u32,
    auth_data: *mut u8,
    cb_auth_data: u32,
    tag: *mut u8,
    cb_tag: u32,
    mac_context: *mut u8,
    cb_mac_context: u32,
    cb_aad: u32,
    cb_data: u64,
    flags: u32,
}

/// memmove `n` bytes from `src` to `dst` (the caller's buffers may overlap or be the same).
///
/// # Safety
/// Both hold `n` bytes.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
unsafe fn move_bytes(src: *const u8, dst: *mut u8, n: usize) {
    if n != 0 && !ptr::eq(src, dst) {
        // SAFETY: the caller's contract; ptr::copy handles overlap.
        unsafe { ptr::copy(src, dst, n) };
    }
}

/// All ones when `c`, else zero, without a branch the optimiser can turn back into one.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline]
fn ct_mask(c: bool) -> u32 {
    core::hint::black_box(u32::from(c)).wrapping_neg()
}

pub unsafe fn encrypt(
    key: usize,
    input: *mut u8,
    input_len: u32,
    padding: *mut c_void,
    iv: *mut u8,
    iv_len: u32,
    output: *mut u8,
    output_len: u32,
    ret_len: *mut u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        // RSA encryption with a public key of ours (and its errors): Wine's, on the shadow
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: Wine's export, the caller's arguments with the stand-in key.
        let f = unsafe { sys::wine::<CryptFn>("BCryptEncrypt") }?;
        // SAFETY: as above.
        return Some(unsafe {
            f(
                w, input, input_len, padding, iv, iv_len, output, output_len, ret_len, flags,
            )
        });
    }
    // SAFETY: the caller's handle.
    let k = unsafe { key_of(key) }?;
    if flags & !BLOCK_PADDING != 0 {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    if ret_len.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller's arguments.
    unsafe {
        probe_crypt(
            k, true, input, input_len, padding, iv, iv_len, output, output_len, ret_len,
        )
    };
    let mut st = k
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: the caller's arguments.
    Some(unsafe {
        crypt(
            &mut st, true, input, input_len, padding, iv, iv_len, output, output_len, ret_len,
            flags,
        )
    })
}

pub unsafe fn decrypt(
    key: usize,
    input: *mut u8,
    input_len: u32,
    padding: *mut c_void,
    iv: *mut u8,
    iv_len: u32,
    output: *mut u8,
    output_len: u32,
    ret_len: *mut u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        // RSA encryption with a public key of ours (and its errors): Wine's, on the shadow
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: Wine's export, the caller's arguments with the stand-in key.
        let f = unsafe { sys::wine::<CryptFn>("BCryptDecrypt") }?;
        // SAFETY: as above.
        return Some(unsafe {
            f(
                w, input, input_len, padding, iv, iv_len, output, output_len, ret_len, flags,
            )
        });
    }
    // SAFETY: the caller's handle.
    let k = unsafe { key_of(key) }?;
    if flags & !BLOCK_PADDING != 0 {
        return Some(STATUS_NOT_IMPLEMENTED);
    }
    if ret_len.is_null() {
        return Some(STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller's arguments.
    unsafe {
        probe_crypt(
            k, false, input, input_len, padding, iv, iv_len, output, output_len, ret_len,
        )
    };
    let mut st = k
        .inner
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: the caller's arguments.
    Some(unsafe {
        crypt(
            &mut st, false, input, input_len, padding, iv, iv_len, output, output_len, ret_len,
            flags,
        )
    })
}

/// Probes every buffer [`crypt`] touches, before the key's lock (see [`probe`]).
///
/// # Safety
/// The export's arguments.
unsafe fn probe_crypt(
    k: &KeyObj,
    enc: bool,
    input: *mut u8,
    input_len: u32,
    padding: *mut c_void,
    iv: *mut u8,
    iv_len: u32,
    output: *mut u8,
    output_len: u32,
    ret_len: *mut u32,
) {
    let n = input_len as usize;
    // what crypt writes at most: n + 16 (padding) on encryption, n on decryption
    let out_n = (output_len as usize).min(if enc { n + 16 } else { n });
    // SAFETY: the caller's buffers, as crypt uses them.
    unsafe {
        probe(ret_len.cast(), 4, true);
        probe(input, n, false);
        probe(output, out_n, true);
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    if k.mode() == Mode::Gcm {
        if padding.is_null() {
            return;
        }
        let info = padding.cast::<AuthInfo>();
        // SAFETY: the caller's struct (read first, as gcm reads it).
        unsafe { probe(info.cast(), size_of::<AuthInfo>(), false) };
        // SAFETY: as above.
        let ai = unsafe { info.read_unaligned() };
        let chained = ai.flags & (AUTH_CHAIN_CALLS | AUTH_IN_PROGRESS) != 0;
        // SAFETY: the buffers the struct names, as gcm uses them.
        unsafe {
            probe(ai.nonce, ai.cb_nonce as usize, false);
            probe(ai.auth_data, ai.cb_auth_data as usize, false);
            probe(ai.tag, (ai.cb_tag as usize).min(16), enc);
            if chained {
                probe(info.cast(), size_of::<AuthInfo>(), true);
                probe(ai.mac_context, (ai.cb_mac_context as usize).min(16), true);
            }
        }
        return;
    }
    let _ = padding;
    if k.mode() != Mode::Ecb {
        // SAFETY: the caller's IV (read, and written back with the chaining value; ECB rejects
        // an IV without reading it).
        unsafe { probe(iv, iv_len as usize, true) };
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
unsafe fn crypt(
    _st: &mut KeyState,
    _enc: bool,
    _input: *mut u8,
    _input_len: u32,
    _padding: *mut c_void,
    _iv: *mut u8,
    _iv_len: u32,
    _output: *mut u8,
    _output_len: u32,
    _ret_len: *mut u32,
    _flags: u32,
) -> i32 {
    // no AES key of ours exists on this face (BCryptOpenAlgorithmProvider declines AES)
    STATUS_NOT_SUPPORTED
}

/// Wine's key_symmetric_encrypt / key_symmetric_decrypt on our key (lock held).
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
unsafe fn crypt(
    st: &mut KeyState,
    enc: bool,
    input: *mut u8,
    input_len: u32,
    padding: *mut c_void,
    iv: *mut u8,
    iv_len: u32,
    output: *mut u8,
    output_len: u32,
    ret_len: *mut u32,
    flags: u32,
) -> i32 {
    let n = input_len as usize;
    if input.is_null() && n != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    if st.mode == Mode::Gcm {
        // SAFETY: the caller's arguments.
        return unsafe {
            gcm(
                st,
                enc,
                input,
                n,
                padding.cast(),
                output,
                output_len,
                ret_len,
                flags,
            )
        };
    }
    let pad = flags & BLOCK_PADDING != 0;
    let out_n: usize = if enc && pad { (n + 16) & !15 } else { n };
    // SAFETY: checked non-null.
    unsafe { ret_len.write_unaligned(out_n as u32) };
    if (!enc || !pad) && !n.is_multiple_of(16) {
        return STATUS_INVALID_BUFFER_SIZE;
    }
    if output.is_null() {
        return STATUS_SUCCESS;
    }
    let ol = output_len as usize;
    if enc {
        if ol < out_n {
            return STATUS_BUFFER_TOO_SMALL;
        }
    } else if pad {
        if ol + 16 < n || n < 16 {
            return STATUS_BUFFER_TOO_SMALL;
        }
    } else if ol < n {
        return STATUS_BUFFER_TOO_SMALL;
    }
    if st.mode == Mode::Ecb && !iv.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let ivs = if iv.is_null() {
        None
    } else {
        // SAFETY: `iv_len` readable bytes.
        Some(unsafe { core::slice::from_raw_parts(iv, iv_len as usize) })
    };
    if matches!(st.mode, Mode::Cbc | Mode::Cfb) && ivs.is_some_and(|v| v.len() != 16) {
        return STATUS_INVALID_PARAMETER;
    }
    st.set_vector(ivs, pad);
    let _dit = vmmate_crypto::Dit::on();
    let mode = st.mode;
    let dir = usize::from(!enc);
    let mut chain = st.chain[dir];
    let aes = &st.aes;
    let run = |chain: &mut [u8; 16], d: &mut [u8], enc: bool| match (mode, enc) {
        (Mode::Ecb, true) => aes.ecb_encrypt(d),
        (Mode::Ecb, false) => aes.ecb_decrypt(d),
        (Mode::Cbc, true) => aes.cbc_encrypt(chain, d),
        (Mode::Cbc, false) => aes.cbc_decrypt(chain, d),
        (_, e) => aes.cfb8(chain, d, e),
    };
    let mut last = [0u8; 16];
    let status;
    let produced;
    if enc {
        // SAFETY: `n` readable input bytes, `out_n` <= output_len writable output bytes.
        unsafe { move_bytes(input, output, n) };
        // SAFETY: as above.
        let o = unsafe { core::slice::from_raw_parts_mut(output, out_n) };
        if pad {
            let p = (out_n - n) as u8;
            o[n..].fill(p);
        }
        run(&mut chain, o, true);
        produced = out_n;
        if out_n >= 16 {
            last.copy_from_slice(&o[out_n - 16..]);
        }
        status = STATUS_SUCCESS;
    } else {
        // the last ciphertext block, read before the output (which may be the input) is written
        let body = if pad { n - 16 } else { n };
        let mut tail = [0u8; 16];
        if n >= 16 {
            // SAFETY: `n` readable bytes.
            unsafe { ptr::copy_nonoverlapping(input.add(n - 16), last.as_mut_ptr(), 16) };
            tail = last;
        }
        // SAFETY: `body` <= output_len bytes (checked above).
        unsafe { move_bytes(input, output, body) };
        // SAFETY: as above.
        let o = unsafe { core::slice::from_raw_parts_mut(output, body) };
        run(&mut chain, o, false);
        if pad {
            run(&mut chain, &mut tail, false);
            // Wine's rule (its tests are the oracle): the last byte p <= 16 is valid padding and
            // removes p bytes. Decided without a branch on p: masks, the same work for every
            // value, one branch on the outcome (which the status reveals anyway).
            let p = u32::from(tail[15]);
            let valid = ct_mask(p < 17);
            let pe = (p & valid) as usize;
            let keep = 16 - pe;
            let unpadded = n - pe;
            let fits = ct_mask(ol >= unpadded);
            // the kept bytes of the last block into output[body..], merged under the mask over
            // every byte the caller's buffer has there (ol >= body was checked above)
            let room = (ol - body).min(16);
            // SAFETY: `room` writable bytes at output + body (within output_len).
            let dst = unsafe { out_slice(output.add(body), room) };
            let take = valid & fits;
            for (i, (d, &t)) in dst.iter_mut().zip(tail.iter()).enumerate() {
                let m = (ct_mask((i as u32) < keep as u32) & take) as u8;
                *d = (t & m) | (*d & !m);
            }
            vmmate_crypto::zeroize(&mut tail);
            if valid == 0 {
                // bad padding: Wine keeps ret_len = n; no decrypted body left in the output
                // (Wine leaves it there; nothing on Windows reads it after a failure)
                produced = n;
                // SAFETY: `body` writable bytes (written above).
                vmmate_crypto::zeroize(unsafe { out_slice(output, body) });
                status = STATUS_UNSUCCESSFUL;
            } else {
                produced = unpadded;
                // SAFETY: checked non-null.
                unsafe { ret_len.write_unaligned(produced as u32) };
                status = if fits == 0 {
                    STATUS_BUFFER_TOO_SMALL
                } else {
                    STATUS_SUCCESS
                };
            }
        } else {
            produced = n;
            status = STATUS_SUCCESS;
        }
    }
    st.chain[dir] = chain;
    if status == STATUS_SUCCESS
        && let Some(v) = &mut st.vector
    {
        let vl = v.len();
        let total = if enc { produced } else { n };
        if total >= vl && vl <= 16 {
            v.copy_from_slice(&last[16 - vl..]);
            if !iv.is_null() {
                let c = (iv_len as usize).min(vl);
                // SAFETY: `iv_len` writable bytes.
                unsafe { ptr::copy_nonoverlapping(v.as_ptr(), iv, c) };
            }
        }
    }
    status
}

/// BCRYPT_AUTH_MODE_CHAIN_CALLS_FLAG: the caller sets it on every call of a chained message but
/// the last.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
const AUTH_CHAIN_CALLS: u32 = 1;
/// BCRYPT_AUTH_MODE_IN_PROGRESS_FLAG: set by bcrypt while a chained message is open.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
const AUTH_IN_PROGRESS: u32 = 2;
/// BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
const AUTH_INFO_VERSION: u32 = 1;
/// GCM's payload limit (SP 800-38D): 2^32 - 2 blocks.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
const GCM_MAX_DATA: u64 = ((1u64 << 32) - 2) * 16;

/// AES-GCM (Wine's key_symmetric_encrypt/decrypt GCM branch), with CNG's call chaining, which
/// Wine lacks (it restarts every call at J0: keystream reuse and a wrong tag).
///
/// Chaining, as CNG documents BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO: the caller sets
/// `BCRYPT_AUTH_MODE_CHAIN_CALLS_FLAG` on every part but the last and passes a `pbMacContext` of
/// at least 16 bytes (the largest tag); the first call hashes `pbAuthData`; bcrypt keeps the
/// running GHASH in `pbMacContext`, the AAD length in `cbAAD`, the payload done so far in `cbData`
/// and marks the message with `BCRYPT_AUTH_MODE_IN_PROGRESS_FLAG`; every part but the last is a
/// whole number of blocks; the last call (no CHAIN flag) writes or checks the tag. The state lives
/// in the caller's struct, so one key can carry several chained messages at once, and the counter
/// of each part follows from `cbData` (never restarted). A chained decryption hands out the
/// plaintext of the parts before the last before the tag is known (CNG's semantics); the last
/// part is released only when the tag matches.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
unsafe fn gcm(
    st: &mut KeyState,
    enc: bool,
    input: *mut u8,
    n: usize,
    info: *mut AuthInfo,
    output: *mut u8,
    output_len: u32,
    ret_len: *mut u32,
    flags: u32,
) -> i32 {
    if info.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: the caller's struct.
    let ai = unsafe { info.read_unaligned() };
    // BCRYPT_INIT_AUTH_MODE_INFO's header: the version Windows knows and the whole struct
    if ai.version != AUTH_INFO_VERSION || (ai.cb_size as usize) < size_of::<AuthInfo>() {
        return STATUS_INVALID_PARAMETER;
    }
    if ai.nonce.is_null() || ai.tag.is_null() || !(12..=16).contains(&ai.cb_tag) {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: the caller's nonce and AAD.
    let (nonce, aad) = unsafe {
        (
            bytes(ai.nonce, ai.cb_nonce),
            bytes(ai.auth_data, ai.cb_auth_data),
        )
    };
    let (Some(nonce), Some(aad)) = (nonce, aad) else {
        return STATUS_INVALID_PARAMETER;
    };
    let more = ai.flags & AUTH_CHAIN_CALLS != 0;
    let open = ai.flags & AUTH_IN_PROGRESS != 0;
    if (more || open) && (ai.mac_context.is_null() || ai.cb_mac_context < 16) {
        return STATUS_INVALID_PARAMETER;
    }
    st.set_vector(Some(nonce), true);
    // SAFETY: checked non-null by the caller.
    unsafe { ret_len.write_unaligned(n as u32) };
    if flags & BLOCK_PADDING != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    if output.is_null() && (!enc || !input.is_null()) {
        return STATUS_SUCCESS;
    }
    if (output_len as usize) < n {
        return STATUS_BUFFER_TOO_SMALL;
    }
    // where this part starts: 0, or the payload of the open message so far (whole blocks)
    let done = if open { ai.cb_data } else { 0 };
    if more && !n.is_multiple_of(16) {
        return STATUS_INVALID_BUFFER_SIZE;
    }
    if !done.is_multiple_of(16) || done.saturating_add(n as u64) > GCM_MAX_DATA {
        return STATUS_INVALID_PARAMETER;
    }
    let total = done + n as u64;
    let first = (done / 16) as u32;
    let _dit = vmmate_crypto::Dit::on();
    // H, its powers and J0 stay in one stack frame (wiped on return)
    vmmate_crypto::aes::Gcm::with(&st.aes, nonce, |g| {
        let mut x = [0u8; 16];
        let aad_len = if open {
            // SAFETY: >= 16 bytes of MAC context (checked above).
            unsafe { ptr::copy_nonoverlapping(ai.mac_context, x.as_mut_ptr(), 16) };
            u64::from(ai.cb_aad)
        } else {
            g.ghash_update(&mut x, aad);
            aad.len() as u64
        };
        let tl = ai.cb_tag as usize;
        let status = if enc {
            // SAFETY: `n` readable input bytes, `n` <= output_len writable output bytes.
            unsafe { move_bytes(input, output, n) };
            // SAFETY: as above.
            let o = unsafe { out_slice(output, n) };
            g.ctr(first, o);
            g.ghash_update(&mut x, o);
            if !more {
                let t = g.finish(&x, aad_len, total);
                // SAFETY: `cb_tag` writable tag bytes.
                unsafe { ptr::copy_nonoverlapping(t.as_ptr(), ai.tag, tl) };
            }
            STATUS_SUCCESS
        } else {
            // the ciphertext into the GHASH first (the input may be the output: read before writing)
            // SAFETY: `n` readable input bytes.
            g.ghash_update(&mut x, unsafe { in_slice(input, n) });
            let ok = if more {
                true
            } else {
                // the last part: no plaintext of it reaches the caller unless the tag matches
                let mut t = g.finish(&x, aad_len, total);
                // SAFETY: `cb_tag` readable tag bytes.
                let want = unsafe { core::slice::from_raw_parts(ai.tag, tl) };
                let ok = vmmate_crypto::ct_eq(&t[..tl], want);
                vmmate_crypto::zeroize(&mut t);
                ok
            };
            // SAFETY: `n` <= output_len writable output bytes; the input slice is gone.
            unsafe { move_bytes(input, output, n) };
            // SAFETY: as above.
            let o = unsafe { out_slice(output, n) };
            if ok {
                g.ctr(first, o);
                STATUS_SUCCESS
            } else {
                // Windows (SymCrypt) wipes the output on a mismatch; never any plaintext here
                vmmate_crypto::zeroize(o);
                STATUS_AUTH_TAG_MISMATCH
            }
        };
        // SAFETY: the caller's struct and its MAC context (>= 16 bytes, checked) for all writes.
        unsafe {
            if more {
                ptr::copy_nonoverlapping(x.as_ptr(), ai.mac_context, 16);
                ptr::addr_of_mut!((*info).cb_aad).write_unaligned(aad_len as u32);
                ptr::addr_of_mut!((*info).cb_data).write_unaligned(total);
                ptr::addr_of_mut!((*info).flags).write_unaligned(ai.flags | AUTH_IN_PROGRESS);
            } else if open {
                // the message is closed: no GHASH state left behind
                core::slice::from_raw_parts_mut(ai.mac_context, 16).fill(0);
                ptr::addr_of_mut!((*info).cb_data).write_unaligned(total);
                ptr::addr_of_mut!((*info).flags).write_unaligned(ai.flags & !AUTH_IN_PROGRESS);
            }
        }
        vmmate_crypto::zeroize(&mut x);
        status
    })
    .unwrap_or(STATUS_INVALID_PARAMETER)
}

/// `n` readable bytes at `p` (an empty slice for n = 0, whatever `p` is).
///
/// # Safety
/// `p` holds `n` readable bytes when n > 0, not written while the slice lives.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
unsafe fn in_slice<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if n == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract.
        unsafe { core::slice::from_raw_parts(p, n) }
    }
}

/// `n` writable bytes at `p` (an empty slice for n = 0, whatever `p` is).
///
/// # Safety
/// `p` holds `n` writable bytes when n > 0, not otherwise accessed while the slice lives.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
unsafe fn out_slice<'a>(p: *mut u8, n: usize) -> &'a mut [u8] {
    if n == 0 {
        &mut []
    } else {
        // SAFETY: the caller's contract.
        unsafe { core::slice::from_raw_parts_mut(p, n) }
    }
}

// ---- calls only Wine implements, on our handles ----

pub unsafe fn generate_key_pair(
    alg: usize,
    ret: *mut usize,
    key_len: u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    let w = wine_alg(&v)?;
    // SAFETY: Wine's export, the caller's arguments with the stand-in algorithm.
    let f = unsafe { sys::wine::<GenPairFn>("BCryptGenerateKeyPair") }?;
    // SAFETY: as above.
    Some(unsafe { f(w, ret, key_len, flags) })
}

pub unsafe fn import_key_pair(
    alg: usize,
    decrypt_key: usize,
    ty: *const u16,
    ret: *mut usize,
    input: *mut u8,
    input_len: u32,
    flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    let v = unsafe { alg_view(alg) }?;
    if v.kind.is_asym() && decrypt_key == 0 && !ret.is_null() && !creators_off() {
        // a public blob we serve becomes our key; anything else is Wine's import
        // SAFETY: the caller's string and buffer; `ret` checked non-null.
        if let Some(r) = unsafe { asym::import_public(v.kind, ty, ret, input, input_len) } {
            return Some(r);
        }
    }
    let w = wine_alg(&v)?;
    // SAFETY: Wine's export, the caller's arguments with the stand-in algorithm.
    let f = unsafe { sys::wine::<ImportPairFn>("BCryptImportKeyPair") }?;
    // SAFETY: as above.
    Some(unsafe { f(w, decrypt_key, ty, ret, input, input_len, flags) })
}

/// Our keys are symmetric: Wine answers NOT_SUPPORTED for signing and verifying with one.
pub unsafe fn sign_hash(
    key: usize,
    _p: *mut c_void,
    _i: *mut u8,
    _il: u32,
    _o: *mut u8,
    _ol: u32,
    _r: *mut u32,
    _f: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        // a public key cannot sign: Wine's answer, on the shadow
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: Wine's export, the caller's arguments with the stand-in key.
        let f = unsafe { sys::wine::<SignFn>("BCryptSignHash") }?;
        // SAFETY: as above.
        return Some(unsafe { f(w, _p, _i, _il, _o, _ol, _r, _f) });
    }
    // SAFETY: the caller's handle.
    unsafe { key_of(key) }.map(|_| STATUS_NOT_SUPPORTED)
}

pub unsafe fn verify_signature(
    key: usize,
    _p: *mut c_void,
    _h: *mut u8,
    _hl: u32,
    _s: *mut u8,
    _sl: u32,
    _f: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        // SAFETY: the caller's buffers.
        return Some(unsafe { asym::verify(pk, _p, _h, _hl, _s, _sl, _f) });
    }
    // SAFETY: the caller's handle.
    unsafe { key_of(key) }.map(|_| STATUS_NOT_SUPPORTED)
}

/// A symmetric key has no key pair to finalise.
pub unsafe fn finalize_key_pair(key: usize, _flags: u32) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: Wine's export, on the stand-in key.
        let f = unsafe { sys::wine::<FinalizeFn>("BCryptFinalizeKeyPair") }?;
        // SAFETY: as above.
        return Some(unsafe { f(w, _flags) });
    }
    // SAFETY: the caller's handle.
    unsafe { key_of(key) }.map(|_| STATUS_NOT_SUPPORTED)
}

pub unsafe fn secret_agreement(
    privkey: usize,
    pubkey: usize,
    _ret: *mut usize,
    _flags: u32,
) -> Option<i32> {
    // SAFETY: the caller's handles.
    if unsafe { pub_of(privkey).is_some() || pub_of(pubkey).is_some() } {
        // ECDSA/RSA keys of ours (never agreement keys): Wine's answer on the shadows
        // SAFETY: the caller's handles.
        let (Some(a), Some(b)) = (unsafe { wine_key(privkey) }, unsafe { wine_key(pubkey) }) else {
            return Some(STATUS_NOT_IMPLEMENTED);
        };
        // SAFETY: the caller's handles.
        if unsafe { key_of(a).is_some() || key_of(b).is_some() } {
            // one of ours is symmetric: never an agreement pair (Wine: NOT_SUPPORTED)
            return Some(STATUS_NOT_SUPPORTED);
        }
        // SAFETY: Wine's export, the caller's arguments with the stand-ins.
        let f = unsafe { sys::wine::<SecretFn>("BCryptSecretAgreement") }?;
        // SAFETY: as above.
        return Some(unsafe { f(a, b, _ret, _flags) });
    }
    // SAFETY: the caller's handles.
    let (a, b) = unsafe { (key_of(privkey), key_of(pubkey)) };
    if a.is_none() && b.is_none() {
        return None;
    }
    // Wine: both must be keys (else INVALID_HANDLE), then agreement keys (ours never are)
    // SAFETY: as above.
    let valid = |h: usize, ours: bool| ours || unsafe { obj::is_wine_key(h) };
    Some(
        if valid(privkey, a.is_some()) && valid(pubkey, b.is_some()) {
            STATUS_NOT_SUPPORTED
        } else {
            STATUS_INVALID_HANDLE
        },
    )
}

pub unsafe fn key_derivation(
    key: usize,
    desc: *mut c_void,
    _o: *mut u8,
    _ol: u32,
    ret_len: *mut u32,
    _f: u32,
) -> Option<i32> {
    // SAFETY: the caller's handle.
    if let Some(pk) = unsafe { pub_of(key) } {
        let w = match shadow_or(pk) {
            Ok(w) => w,
            Err(e) => return Some(e),
        };
        // SAFETY: Wine's export, the caller's arguments with the stand-in key.
        let f = unsafe { sys::wine::<KeyDerivFn>("BCryptKeyDerivation") }?;
        // SAFETY: as above.
        return Some(unsafe { f(w, desc, _o, _ol, ret_len, _f) });
    }
    // SAFETY: the caller's handle.
    unsafe { key_of(key) }?;
    Some(if desc.is_null() || ret_len.is_null() {
        STATUS_INVALID_PARAMETER
    } else {
        STATUS_NOT_IMPLEMENTED
    })
}

#[cfg(all(test, any(target_arch = "aarch64", target_arch = "arm64ec")))]
mod dfz;
#[cfg(test)]
mod tests;
