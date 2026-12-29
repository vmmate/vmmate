// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K7c (STATE-k7.md §10): process-start requests answered in the process.
//!
//! A `cmd /c exit 3` child made 29 requests; four of them carry nothing the process could not
//! know without asking:
//!
//! - `get_process_info(-1)` from the loader's `ProcessImageInformation` query: the server's
//!   `process->image_info` is set only while the process is not yet initialised (the main exe's
//!   view, `server/mapping.c`), so after `init_process_done` it never changes. That reply now
//!   carries it (engine patch patches-arm64ec/0026: reply data, only when the client gives a reply buffer); ntdll
//!   hands it to [`vmm_ps_image_put`] and answers the current process's query from it.
//! - `get_process_debug_info(-1)` from the loader's `ProcessDebugPort` query: the server sets a
//!   sticky word (`W_DEBUG_SEEN`, feature `FEAT_DEBUG_SEEN`) before it gives any process a debug
//!   object; while it is 0 no process has a debug port ([`vmm_ps_debug_free`]).
//! - `close_handle(0)`: a NULL handle is never valid (`STATUS_INVALID_HANDLE`).
//! - `open_key` without a root directory and a name that does not start with `\`: the server's
//!   lookup refuses it with `STATUS_OBJECT_PATH_SYNTAX_BAD` before touching anything.
//!
//! **Switches.** Opt-in `VMMATE_NT_ON=proc_self` (OBJ family). Verify mode
//! (`VMMATE_NT_VERIFY=NtQueryInformationProcess` or `OBJ`): ntdll computes the local answer,
//! asks the server too and reports the comparison ([`vmm_ps_verified`], `ps-vdiff`).
//! Mixed versions: an old server sends no image (0 reply bytes, nothing kept) and no
//! `FEAT_DEBUG_SEEN`; an old ntdll never gives the reply buffer.

use super::layout::FEAT_DEBUG_SEEN;
use super::mirror;
use super::words::W_DEBUG_SEEN;
use crate::family::Family;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// [`vmm_ps_switches`] bits (`VMM_PS_*` in vmmate_nt.h).
pub const PS_ON: u32 = 1;
pub const PS_VERIFY: u32 = 2;
const DECIDED: u32 = 0x8000_0000;
static SWITCHES: AtomicU32 = AtomicU32::new(0);

/// What ntdll answered (`what` of [`vmm_ps_count`] / [`vmm_ps_verified`]).
pub mod what {
    pub const IMAGE: u32 = 0;
    pub const DEBUG_PORT: u32 = 1;
    pub const CLOSE_NULL: u32 = 2;
    pub const KEY_SYNTAX: u32 = 3;
    pub const N: u32 = 4;
}

/// Counters of this process (printed with the obj counters, `VMMATE_NT_OBJ_STATS=1`).
pub mod ctr {
    pub const LOCAL: usize = 0;
    pub const SERVER: usize = 1;
    pub const VERIFIED: usize = 2;
    pub const VDIFF: usize = 3;
    pub const N: usize = 4;
    pub const NAMES: [&str; N] = ["ps-local", "ps-server", "ps-verified", "ps-vdiff"];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

fn bump(which: usize) {
    COUNTERS[which].fetch_add(1, Ordering::Relaxed);
}

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

/// The switches from the configuration (pure; tested).
pub fn decide(cfg: &crate::config::Config) -> u32 {
    if !cfg.opted_in(b"proc_self", Family::Obj) {
        return 0;
    }
    PS_ON
        | if cfg.verifies(b"NtQueryInformationProcess", Family::Obj) {
            PS_VERIFY
        } else {
            0
        }
}

/// ntdll: `PS_ON` / `PS_VERIFY` for this process.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ps_switches() -> u32 {
    let s = SWITCHES.load(Ordering::Relaxed);
    if s & DECIDED != 0 {
        return s & !DECIDED;
    }
    let s = decide(crate::config());
    SWITCHES.store(s | DECIDED, Ordering::Relaxed);
    s
}

// ------------------------------------------------------------------ debug port

/// Whether the mirror's sticky word says no process of this server ever had a debug object.
pub fn debug_free_in(features: u32, seen: Option<u32>) -> bool {
    features & FEAT_DEBUG_SEEN != 0 && seen == Some(0)
}

/// ntdll, `ProcessDebugPort` on the current process: 1 = the port is 0 (no request needed).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ps_debug_free() -> i32 {
    if vmm_ps_switches() & PS_ON == 0 || super::features() & super::OBJ_MIRROR == 0 {
        return 0;
    }
    let v = super::words::view();
    let seen = v
        .as_ref()
        .and_then(|v| v.a32(W_DEBUG_SEEN))
        .map(|a| a.load(Ordering::Acquire));
    debug_free_in(mirror::features(), seen) as i32
}

// ------------------------------------------------------------------ the process's image info

/// `struct pe_image_info` is 104 bytes today; room for growth.
pub const IMAGE_MAX: usize = 256;
const IMG_EMPTY: u32 = 0;
const IMG_WRITING: u32 = 1;
const IMG_READY: u32 = 2;

struct Image {
    state: AtomicU32,
    len: AtomicU32,
    data: UnsafeCell<[u8; IMAGE_MAX]>,
}
// SAFETY: `data` is written once, by the thread that moved `state` from EMPTY to WRITING, and
// read only after `state` is READY (release/acquire).
unsafe impl Sync for Image {}

static IMAGE: Image = Image {
    state: AtomicU32::new(IMG_EMPTY),
    len: AtomicU32::new(0),
    data: UnsafeCell::new([0; IMAGE_MAX]),
};

/// Keeps `src` (the first call only; later calls are ignored). False if refused.
pub fn image_put(src: &[u8]) -> bool {
    if src.is_empty() || src.len() > IMAGE_MAX {
        return false;
    }
    if IMAGE
        .state
        .compare_exchange(IMG_EMPTY, IMG_WRITING, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    // SAFETY: this thread owns `data` while the state is WRITING.
    unsafe { (&mut *IMAGE.data.get())[..src.len()].copy_from_slice(src) };
    IMAGE.len.store(src.len() as u32, Ordering::Relaxed);
    IMAGE.state.store(IMG_READY, Ordering::Release);
    true
}

/// Copies the kept image info into `dst` if one of exactly `dst.len()` bytes is kept.
pub fn image_get(dst: &mut [u8]) -> bool {
    if IMAGE.state.load(Ordering::Acquire) != IMG_READY
        || IMAGE.len.load(Ordering::Relaxed) as usize != dst.len()
    {
        return false;
    }
    // SAFETY: READY: `data` is no longer written.
    dst.copy_from_slice(unsafe { &(&*IMAGE.data.get())[..dst.len()] });
    true
}

#[cfg(test)]
pub(crate) fn image_reset_for_tests() {
    IMAGE.state.store(IMG_EMPTY, Ordering::Release);
    IMAGE.len.store(0, Ordering::Relaxed);
}

/// ntdll, after `init_process_done`: the server's `process->image_info` (the reply's data).
///
/// # Safety
/// `p` points to `len` readable bytes (or `len` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ps_image_put(p: *const u8, len: u32) {
    if p.is_null() || len == 0 {
        return;
    }
    // SAFETY: caller contract.
    image_put(unsafe { core::slice::from_raw_parts(p, len as usize) });
}

/// ntdll, `ProcessImageInformation` on the current process: 1 = `len` bytes of the kept
/// `pe_image_info` copied to `p` (switch on), else 0 (ask the server).
///
/// # Safety
/// `p` points to `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ps_image_get(p: *mut u8, len: u32) -> i32 {
    if vmm_ps_switches() & PS_ON == 0 || p.is_null() || len == 0 || len as usize > IMAGE_MAX {
        return 0;
    }
    // SAFETY: caller contract.
    image_get(unsafe { core::slice::from_raw_parts_mut(p, len as usize) }) as i32
}

// ------------------------------------------------------------------ counters

/// ntdll: one query of kind `what` answered here (`local` 1) or by the server (0).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ps_count(what: u32, local: i32) {
    let _ = what;
    bump(if local != 0 { ctr::LOCAL } else { ctr::SERVER });
}

/// ntdll, verify mode: the local answer of kind `what` compared with the server's (`same` 0: a
/// difference, logged with the two statuses).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ps_verified(what: u32, same: i32, expected: u32, got: u32) {
    bump(ctr::VERIFIED);
    if same == 0 {
        bump(ctr::VDIFF);
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            crate::log::line(format_args!(
                "verify proc_self {what}: local {expected:#x}, server {got:#x}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &'static [(&'static str, &'static str)]) -> crate::config::Config {
        crate::config::Config::from_env(&|k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    }

    #[test]
    fn switches() {
        assert_eq!(decide(&cfg(&[])), 0);
        assert_eq!(decide(&cfg(&[("VMMATE_NT_ON", "proc_self")])), PS_ON);
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "proc_self"),
                ("VMMATE_NT_VERIFY", "NtQueryInformationProcess")
            ])),
            PS_ON | PS_VERIFY
        );
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "proc_self"),
                ("VMMATE_NT_VERIFY", "OBJ")
            ])),
            PS_ON | PS_VERIFY
        );
        assert_eq!(
            decide(&cfg(&[
                ("VMMATE_NT_ON", "proc_self"),
                ("VMMATE_NT_OBJ", "0")
            ])),
            0
        );
    }

    #[test]
    fn debug_word() {
        assert!(debug_free_in(FEAT_DEBUG_SEEN, Some(0)));
        assert!(!debug_free_in(FEAT_DEBUG_SEEN, Some(1)));
        assert!(!debug_free_in(0, Some(0)), "old server: no feature, ask");
        assert!(!debug_free_in(FEAT_DEBUG_SEEN, None), "no mirror: ask");
    }

    #[test]
    fn image_once_and_exact_size() {
        let _g = super::super::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        image_reset_for_tests();
        let mut d = [0u8; 104];
        assert!(!image_get(&mut d), "nothing kept yet");
        let a: Vec<u8> = (0..104u8).collect();
        assert!(image_put(&a));
        assert!(!image_put(&[9u8; 104]), "kept once");
        assert!(image_get(&mut d));
        assert_eq!(&d[..], &a[..]);
        let mut short = [0u8; 100];
        assert!(!image_get(&mut short), "a different size is not answered");
        assert!(!image_put(&[]));
        image_reset_for_tests();
        assert!(!image_put(&[0u8; IMAGE_MAX + 1]));
        image_reset_for_tests();
    }
}
