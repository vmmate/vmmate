// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The words only the wineserver writes (docs/designs/tok1-token-open.md section 9):
//! K7b's token words and K7c's debug word, which clients read on their fast paths. They used to be
//! words of the handle mirror, which every client maps read-write, so any process of the prefix
//! could rewrite them for every other process. They are now an object of their own:
//!
//! - the wineserver makes it at start ([`server_init`], crate::shmobj `create(len, true)`): on
//!   macOS a POSIX shm object whose only descriptor left is read-only (XNU `pshm_mmap` refuses
//!   PROT_WRITE to it and takes VM_PROT_WRITE out of the mapping's maximum, so `mprotect` cannot
//!   add it), sized once and without a name; on Linux a sealed memfd;
//! - it hands that descriptor out as shmobj tag 12 (`SRV_WORDS`) in the process's one
//!   `vmm_shared_fds` request, whatever `VMMATE_SRV_SHM` says;
//! - a client maps it PROT_READ ([`client_open`]) and checks the magic and the server's start time.
//!
//! The server keeps the values in private statics (crate::obj::writer) and only stores them
//! here: it never loads a word back. Without the object (it could not be made, or a client got
//! none) the features that need it are not announced or are masked ([`FEATURES`]): every token
//! query, token open and debug-port query then goes to the server.

use super::layout::{FEAT_DEBUG_SEEN, FEAT_TOKEN_EPOCH, FEAT_TOKEN_SD, View};
use core::sync::atomic::{AtomicPtr, Ordering};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMWORD1");
/// One mapping granule (16 KiB, a page on Apple Silicon).
pub const SIZE: usize = crate::shmobj::PAGE;

pub const W_MAGIC: usize = 0;
pub const W_SERVER_START: usize = 8;
/// K7b (crate::obj::token): bumped by every change a token query could see (a token's privileges,
/// default DACL or security descriptor, a process's primary token, a thread's impersonation token).
pub const W_TOKEN_EPOCH: usize = 16;
/// K7b: bumped when a token object is freed (its address may come back as another token's).
pub const W_TOKEN_DEATHS: usize = 24;
/// K7b: threads (all processes) holding an impersonation token; while 0, every thread's
/// effective token (`-6`) is its process's token.
pub const W_TOKEN_IMP: usize = 32;
/// K7c (crate::obj::procself): 1 once any process of this server was given a debug object
/// (sticky; set before the assignment). While 0, no process has a debug port.
pub const W_DEBUG_SEEN: usize = 36;
const _: () = assert!(W_DEBUG_SEEN + 4 <= SIZE);

/// The mirror features that need the words: announced by a server that has the object, used by a
/// client that mapped it.
pub const FEATURES: u32 = FEAT_TOKEN_EPOCH | FEAT_DEBUG_SEEN | FEAT_TOKEN_SD;

// ---------------------------------------------------------------- server (wineserver)

/// The server's read-write mapping (null: no object).
static SERVER: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

pub(crate) fn server_view() -> Option<View> {
    let base = SERVER.load(Ordering::Relaxed);
    (!base.is_null()).then_some(View { base, len: SIZE })
}

/// Uses `v` (at least [`SIZE`] bytes, zeroed) as the server's words and writes its header (tests,
/// and [`server_init`]); the caller then stores the values (writer's `publish_words`).
pub fn server_attach(v: View, server_start: u64) {
    if v.len < SIZE {
        return;
    }
    let v = View {
        base: v.base,
        len: SIZE,
    };
    if let (Some(s), Some(m)) = (v.a64(W_SERVER_START), v.a64(W_MAGIC)) {
        s.store(server_start, Ordering::Relaxed);
        m.store(MAGIC, Ordering::Release);
        SERVER.store(v.base, Ordering::Release);
    }
}

/// Forgets the server's words (tests, and the object that could not be made).
pub fn server_detach() {
    SERVER.store(core::ptr::null_mut(), Ordering::Release);
}

/// The wineserver, once at start and before the mirror is formatted: makes the object, keeps its
/// own read-write mapping and publishes the read-only descriptor (tag `SRV_WORDS`). False when the
/// object cannot be made: the server then announces none of [`FEATURES`].
pub(crate) fn server_init(server_start: u64) -> bool {
    use crate::shmobj;
    server_detach();
    let Some(obj) = shmobj::create(SIZE, true) else {
        return false;
    };
    server_attach(
        View {
            base: obj.base,
            len: obj.len,
        },
        server_start,
    );
    shmobj::publish(shmobj::tag::SRV_WORDS, obj.fd);
    true
}

// ---------------------------------------------------------------- client (ntdll)

/// This process's read-only mapping (null: none).
static CLIENT: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// The words as this process reads them.
#[inline]
pub fn view() -> Option<View> {
    let base = CLIENT.load(Ordering::Acquire);
    (!base.is_null()).then_some(View { base, len: SIZE })
}

/// Whether `v` is the words object of the server that started at `server_start`.
pub fn valid(v: &View, server_start: u64) -> bool {
    v.len >= SIZE
        && v.a64(W_MAGIC)
            .is_some_and(|m| m.load(Ordering::Acquire) == MAGIC)
        && v.a64(W_SERVER_START)
            .is_some_and(|s| s.load(Ordering::Relaxed) == server_start)
}

/// Uses `v` as this process's words when it is that server's (tests, and [`client_open`]).
pub fn client_attach(v: View, server_start: u64) -> bool {
    let ok = valid(&v, server_start);
    CLIENT.store(
        if ok { v.base } else { core::ptr::null_mut() },
        Ordering::Release,
    );
    ok
}

/// Forgets the words (tests, and a mirror that is not used).
pub fn client_detach() {
    CLIENT.store(core::ptr::null_mut(), Ordering::Release);
}

/// Maps the descriptor the server sent for tag `SRV_WORDS` (`fd`, closed in every case; -1: the
/// server sent none) read-only and uses it when its header names this server. The mapping is
/// kept for the life of the process.
///
/// # Safety
/// `fd` is -1 or a descriptor this process owns.
pub unsafe fn client_open(fd: i32, server_start: u64) -> bool {
    client_detach();
    // SAFETY: the caller's descriptor (map_fd closes it, and refuses -1).
    let Some(p) = (unsafe { crate::shmobj::map_fd(fd, SIZE, false) }) else {
        return false;
    };
    if client_attach(View { base: p, len: SIZE }, server_start) {
        return true;
    }
    // SAFETY: the mapping made above, not attached.
    unsafe { libc::munmap(p.cast(), SIZE) };
    false
}

/// `features` as a client without the words may use them.
pub fn mask(features: u32, have_words: bool) -> u32 {
    if have_words {
        features
    } else {
        features & !FEATURES
    }
}
