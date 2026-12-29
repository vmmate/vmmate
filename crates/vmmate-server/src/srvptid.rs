// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Where the wineserver's process and thread ids start (COMPAT-FIX). Wine hands out ids
//! in order in every server session (server/process.c alloc_ptid: index 8, 9, ... times 4, so the
//! first id is 0x20), so the same boot followed by the same launch gives a program the same
//! process id in every session of its environment. Windows ids do not repeat that way across
//! boots. A program that records its pid in a lock file and checks it at start-up then takes the
//! lock a killed session left for a live instance: Qt's QLockFile (qlockfile.cpp
//! isApparentlyStale, qlockfile_win.cpp isProcessRunning) calls a lock stale only when
//! OpenProcess(pid) fails or GetModuleFileNameExW names another program, and in the next session
//! that pid is the new instance itself. qBittorrent 5.2 (QtLocalPeer::isClient, staleLockTime 0)
//! then takes itself for a second instance and exits 0 on every start, until its
//! %APPDATA%\qBittorrent\lockfile is deleted.
//!
//! process.c calls [`vmm_server_ptid_shift`] once, at its first id allocation (glue patch
//! server-ptid-shift); the session's ids then start at `(8 + shift) * 4`, a shift drawn at random
//! from [0, [`SPAN`]). Switch `VMMATE_PTID_SHIFT`: default on, `=0`
//! keeps Wine's 0x20. Either way one stderr line names the first id (the start proof).

use crate::shmobj::EnvGet;

/// Wine's first ptid index (process.c PTID_OFFSET).
pub const WINE_FIRST_INDEX: u32 = 8;

/// The shifts a session draws from: [0, SPAN) indexes, ids up to 0x4020 before the session's own
/// allocations, 4 hex digits as Wine's debug prefix prints them, well inside the user mirror's
/// per-thread slots (user.rs RW_SLOTS). A power of two, so a random u32 maps onto it evenly.
pub const SPAN: u32 = 4096;
const _: () = assert!(SPAN.is_power_of_two());
const _: () = assert!(((WINE_FIRST_INDEX + SPAN) as usize) < crate::user::RW_SLOTS / 2);

/// Does this environment want shifted ids? A zero (`0`, `00`, ...: the controller passes any
/// digits) says no; unset, empty or any other value says yes.
pub fn wanted(get: EnvGet) -> bool {
    get("VMMATE_PTID_SHIFT").is_none_or(|v| v.is_empty() || v.iter().any(|&c| c != b'0'))
}

/// The shift for a session: `random` mapped onto [0, SPAN) when on, 0 (Wine's ids) when off.
pub fn shift(on: bool, random: u32) -> u32 {
    if on { random & (SPAN - 1) } else { 0 }
}

/// The session's first process or thread id for `shift`.
pub fn first_id(shift: u32) -> u32 {
    (WINE_FIRST_INDEX + shift) * 4
}

/// The start line: `wineserver: vmmate: process ids from 0xNNNN (...)` in `buf`; its length.
pub fn line(buf: &mut [u8; 96], on: bool, shift: u32) -> usize {
    let mut n = 0;
    let mut put = |s: &[u8]| {
        let k = s.len().min(buf.len() - n);
        buf[n..n + k].copy_from_slice(&s[..k]);
        n += k;
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let id = first_id(shift);
    put(b"wineserver: vmmate: process ids from 0x");
    put(&[
        HEX[(id >> 12 & 15) as usize],
        HEX[(id >> 8 & 15) as usize],
        HEX[(id >> 4 & 15) as usize],
        HEX[(id & 15) as usize],
    ]);
    if on {
        put(b" (shifted at random)\n");
    } else {
        put(b" (VMMATE_PTID_SHIFT=0: Wine's)\n");
    }
    n
}

/// A random u32: arc4random on Darwin and the BSDs; getrandom on Linux (the pinned libc declares
/// arc4random only for those, as shmobj.rs's open_pair), the clock's nanoseconds if that fails.
pub(crate) fn random() -> u32 {
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: plain libc call (no state of ours).
        unsafe { libc::arc4random() }
    }
    #[cfg(target_os = "linux")]
    {
        let mut v = 0u32;
        // SAFETY: getrandom writes at most 4 bytes into the u32 it is given.
        let n = unsafe { libc::getrandom((&raw mut v).cast(), 4, 0) };
        if n == 4 {
            return v;
        }
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime fills the timespec it is given.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_nsec as u32 ^ ts.tv_sec as u32
    }
}

/// process.c alloc_ptid, before the session's first id: the shift to add to Wine's first index
/// (0 under the kill switch), then the start line on stderr. Only the first call shifts (and
/// prints): a later one (the first table grow failed and is tried again) returns 0, so the
/// offset moves once.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_server_ptid_shift() -> u32 {
    static DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if DONE.swap(true, core::sync::atomic::Ordering::Relaxed) {
        return 0;
    }
    let on = wanted(&crate::shmobj::env);
    let s = shift(on, if on { random() } else { 0 });
    let mut buf = [0u8; 96];
    let n = line(&mut buf, on, s);
    // SAFETY: a write of a stack buffer to stderr.
    unsafe { libc::write(2, buf.as_ptr().cast(), n) };
    s
}

#[cfg(test)]
#[path = "srvptid_tests.rs"]
mod tests;
