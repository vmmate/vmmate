// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON2 (docs/designs/con2-shm.md): shared memory the wineserver makes and hands to its clients
//! as descriptors, which no client can resize and, for a read-only object, cannot write.
//!
//! CON4 (docs/designs/con4-srv-shm.md): the module lives in vmmate-server (`vmmate_server::shmobj`,
//! re-exported here) so that vmmate-server's own objects use the same table and stash without
//! vmmate-server depending on this crate. What stays here: the C exports ntdll and the wineserver
//! call (engine/nt/vmmate_nt.h) and [`fetch_once`], whose mask depends on CON1's ring.

pub use vmmate_server::shmobj::*;

/// [`vmmate_server::shmobj::create`] (shadowing the re-export), with CON3's test hook: a test
/// makes creation fail on its own thread (the servers' fallback to their files).
pub fn create(len: usize, read_only: bool) -> Option<Obj> {
    #[cfg(test)]
    if tests::FAIL_CREATE.with(|f| f.get()) {
        return None;
    }
    vmmate_server::shmobj::create(len, read_only)
}

/// ntdll, at start (single-threaded): the function that asks the server for its objects.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fds_hook(fetch: Option<FetchFn>) {
    hook(fetch)
}

/// ntdll's fetch: the server sent `fd` for object `tag` (kept until [`take`] or
/// [`vmm_shared_fds_close`]; a second one for the same tag, or an unknown tag, is closed).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fd_put(tag: u32, fd: i32) {
    put(tag, fd)
}

/// The descriptor of object `tag` the server sent, now the caller's (-1: none).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fd_take(tag: u32) -> i32 {
    take(tag)
}

/// ntdll, the end of process setup: closes every descriptor nobody took.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fds_close() {
    close_all()
}

/// Asks the server for every object this process may use, once per process: the server words
/// (TOK1, asked for by every process that uses the handle mirror), with `shm`
/// (`VMMATE_SRV_SHM=1`) CON3's and CON4's (the handle mirror, the views, vmmate-server's registry
/// mirror, ring and user mirror) and, when the console ring is wanted, its two (one request for
/// all of them). Later calls do nothing.
pub fn fetch_once(shm: bool) {
    let mut mask = tag::bit(tag::SRV_WORDS);
    if shm {
        mask |= tag::SRV_SHM_MASK;
    }
    if crate::file::conring::vmm_conring_wanted() != 0 {
        mask |= tag::bit(tag::CONRING_HDR) | tag::bit(tag::CONRING_DATA);
    }
    fetch_mask(mask);
}

/// ntdll, CON1's ring setup: asks for `mask` unless this process asked already (then the ring's
/// objects, when the server has them, are in the stash).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fds_ensure(mask: u32) {
    fetch_mask(mask);
}

/// Tests: forget what this process fetched.
#[cfg(test)]
pub(crate) fn reset_client() {
    reset_client_for_tests()
}

/// wineserver, request `vmm_shared_fds`: the descriptor to send for object `tag` (the server
/// keeps it: send, never close), -1 when that object does not exist.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_fd(tag: u32) -> i32 {
    fd(tag)
}

/// C2: wineserver, request `vmm_shared_fds`: -1 when `mask` does not ask for one
/// message (send one per object, as before); else every object of `mask` goes in one message on
/// `sock` (the process's fd socket), `*sent` is the reply's `sent` and the result is 0, or the
/// errno of a send that did not go out whole (EPIPE: the client is gone).
///
/// # Safety
/// `sent` is valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_shared_fds_send(sock: i32, mask: u32, sent: *mut u32) -> i32 {
    if mask & batch::BATCH == 0 {
        return -1;
    }
    match batch::send_with(sock, mask, &fd) {
        Ok(s) => {
            // SAFETY: caller contract.
            unsafe { *sent = s };
            0
        }
        Err(e) => e,
    }
}

/// C2: ntdll, after the reply (fd_cache_mutex held): 2 when `sent` is not a one-message reply
/// (receive one descriptor per object, as before); 1 when every descriptor `sent` names is in the
/// stash; 0 when a patch 0065 push message came first (its descriptor in `*push_fd`, its first
/// word VMM_PUSH_TAG read: hand it to vmm_push_stash and call again); -1 on a protocol error and
/// -2 when the server closed the socket (nothing received is left open). Stores `machine`, the
/// reply's process machine, for [`vmm_shared_machine`].
///
/// # Safety
/// `push_fd` is valid for a write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_shared_fds_recv(
    sock: i32,
    sent: u32,
    machine: u16,
    push_fd: *mut i32,
) -> i32 {
    if sent & batch::BATCH == 0 {
        return 2;
    }
    batch::note_machine(sent, machine);
    match batch::recv_with(sock, sent, &mut put) {
        Ok(batch::Recv::Done) => 1,
        Ok(batch::Recv::Push(f)) => {
            // SAFETY: caller contract.
            unsafe { *push_fd = f };
            0
        }
        Err(batch::RecvError::Protocol) => -1,
        Err(batch::RecvError::Closed) => -2,
    }
}

/// C2: the process machine (IMAGE_FILE_MACHINE_*) the wineserver reported with its one-message
/// `vmm_shared_fds` reply; 0 when it did not (an older server, or no request yet): then ask with
/// `get_process_info`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_shared_machine() -> u16 {
    batch::server_machine()
}

#[cfg(test)]
#[path = "shmobj/tests.rs"]
pub(crate) mod tests;
