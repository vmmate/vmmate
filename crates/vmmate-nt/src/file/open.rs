// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K4.3-wide (docs/designs/k4-file-io.md §K4.3): files opened, renamed and linked in the process.
//!
//! **Opens.** `NtCreateFile`/`NtOpenFile` of an existing plain file or directory
//! (`FILE_OPEN`, or `FILE_OPEN_IF` of a file that exists) without delete-on-close, extended
//! attributes, a root directory or a security descriptor is done here:
//! 1. the file is opened as the server would open it (the same open mode from the access, the
//!    same directory and non-directory rules); a failure of any kind takes the request path, which
//!    answers with the server's status;
//! 2. the open's share counts go into the pending table (`super::share::Pend`), whose atomic add
//!    returns what the other processes' pending opens of the inode counted;
//! 3. a handle index the server reserved for this process (K5.4b's pool) becomes the handle; the
//!    descriptor is sent to the server on the process's socket (a tagged message, so the server
//!    holds the very same open file: offsets and duplicates behave as the server's own descriptor
//!    would) and an op 6 record is queued; the server places the open at that index before it
//!    handles any request, with its own share check;
//! 4. after the epoch fence (`super::share::Area::fence`), the server's summary of the inode
//!    tells whether its opens allow this one; the share check is the server's own rule over the
//!    server's and the pending opens (`super::share::shares`); a file whose last link went
//!    meanwhile, a delete pending on it, or a fence that takes too long withdraw the open (a queued
//!    close of the handle) and take the request path.
//!
//! **Renames and links** (`FileRenameInformation`, `FileLinkInformation`) to a name that does not
//! exist are done here with `renamex_np(RENAME_EXCL)` / `link` (both fail when the target appeared
//! meanwhile, then the request path decides). A rename queues an op 7 record with the new names, so
//! the server's descriptor carries them before any request. Replacing an existing target, a
//! source with several links (its name is not certain), a handle whose close would delete a file,
//! a root directory: the request path.
//!
//! Verify mode (`VMMATE_NT_VERIFY=FILE`): nothing is done here; each open and rename that would
//! have been is predicted, sent, and the server's answer compared (status, object type, granted
//! access, the file).

use super::share::{self, Area, Deadline, Pend, Srv};
use super::{
    FILE_CREATE_FALLBACK, FILE_LOCAL_CREATE, FILE_LOCAL_LINK, FILE_LOCAL_OPEN,
    FILE_LOCAL_OVERWRITE, FILE_VERIFY, ctr,
};
use crate::obj::{self, layout::ty};
use crate::section::views;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};

const FILE_OPEN: u32 = 1;
const FILE_OPEN_IF: u32 = 3;
pub(super) const FILE_DIRECTORY_FILE: u32 = 0x1;
pub(super) const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
pub(super) const FILE_DELETE_ON_CLOSE: u32 = 0x1000;
pub(super) const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
pub(super) const ACCESS_SYSTEM_SECURITY: u32 = 0x0100_0000;
pub(super) const RESERVED_ALL: u32 = 0x0c00_0000;
pub(super) const OBJ_INHERIT: u32 = 0x2;
pub(super) const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const FILE_UNIX_READ_ACCESS: u32 = 0x1 | 0x80 | 0x8;
const FILE_UNIX_WRITE_ACCESS: u32 = 0x2 | 0x4 | 0x100 | 0x10;
pub(super) const FD_TYPE_FILE: u32 = 1;
pub(super) const FD_TYPE_DIR: u32 = 2;
/// The tag the server recognises a descriptor message of an op 6 record by (in the thread-id
/// word; Wine's thread ids are multiples of 4).
pub const FOPEN_TID: u32 = 0x564d_4d31;
/// How long the waits of one decision may take in all (milliseconds; with signals blocked).
pub(super) const DECIDE_MS: u64 = 30;
/// How long an opener waits for a creation of the file it opened (K4.6) before it takes the
/// request path: past a slot's staleness, so that only a creator stalled that long can lose to it
/// (signals are not blocked in this wait). An opener that went to the server sooner could open a
/// name whose creator had not added its open yet, or whose request (H2's fallback) had not reached
/// the server. Only opens of the file being created wait (`Area::creations_settled_for`).
const SETTLE_MS: u64 = share::CREATING_STALE_MS + 10;
/// Queued records (name slots in use) at which a local open rings the server's doorbell (K4.6).
const NAME_BELL: u32 = share::NAME_SLOTS as u32 / 2;

/// The file type's generic mapping (server/file.c `file_type`).
pub fn map_access(access: u32) -> u32 {
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    let mut a = access;
    if a & GENERIC_READ != 0 {
        a |= 0x0012_0089;
    }
    if a & GENERIC_WRITE != 0 {
        a |= 0x0012_0116;
    }
    if a & GENERIC_EXECUTE != 0 {
        a |= 0x0012_00a0;
    }
    if a & GENERIC_ALL != 0 {
        a |= 0x001f_01ff;
    }
    a & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL)
}

/// The open mode the server's `open_fd` uses for `mapped` access and `options`.
pub fn open_mode(mapped: u32, options: u32) -> i32 {
    if mapped & FILE_UNIX_WRITE_ACCESS != 0 && options & FILE_DIRECTORY_FILE == 0 {
        if mapped & FILE_UNIX_READ_ACCESS != 0 {
            libc::O_RDWR
        } else {
            libc::O_WRONLY
        }
    } else {
        libc::O_RDONLY
    }
}

/// Whether the arguments of an open allow a local one (before any file is touched).
pub fn eligible(access: u32, disposition: u32, options: u32, attrs: u32) -> bool {
    (disposition == FILE_OPEN || disposition == FILE_OPEN_IF)
        && options & FILE_DELETE_ON_CLOSE == 0
        && access & (MAXIMUM_ALLOWED | ACCESS_SYSTEM_SECURITY) == 0
        && map_access(access) & !RESERVED_ALL != 0
        && attrs & !(OBJ_INHERIT | OBJ_CASE_INSENSITIVE) == 0
}

// ---------------------------------------------------------------- client state

static AREA: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static SOCKET: AtomicI32 = AtomicI32::new(-1);
/// Descriptor tags: seeded with the pid << 16 on first use, so a process that gets a gone one's
/// region starts from other tags than it (the region's outcomes are also cleared when it goes).
static TAG: AtomicU32 = AtomicU32::new(0);

fn next_tag() -> u32 {
    if TAG.load(Ordering::Relaxed) == 0 {
        // SAFETY: plain libc call.
        let seed = (unsafe { libc::getpid() } as u32) << 16;
        let _ = TAG.compare_exchange(0, seed | 1, Ordering::Relaxed, Ordering::Relaxed);
    }
    TAG.fetch_add(1, Ordering::Relaxed).max(1)
}
/// Devices known to be local disks the server caches descriptors of (APFS, HFS+).
static DEVS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(crate) fn area() -> Option<Area> {
    let p = AREA.load(Ordering::Acquire);
    if !p.is_null() {
        return Some(Area { base: p });
    }
    let base = views::client_base()?;
    let a = Area {
        // SAFETY: the views mapping covers USED, which ends with the files area.
        base: unsafe { base.add(views::FILES_OFF) },
    };
    if !a.valid() {
        return None;
    }
    AREA.store(a.base, Ordering::Release);
    Some(a)
}

/// ntdll: the process's descriptor socket to the server (server_init_process).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_file_set_socket(fd: i32) {
    SOCKET.store(fd, Ordering::Release);
    // hyg2: the process ends when this connection closes (the server died or dropped it)
    if crate::config().server_watch {
        crate::srvwatch::start(fd);
    }
    // K4.6: the process's umask, read while no Wine thread but this one runs (umask can only be
    // read by setting it; the threads started so far, malloc relief and the server watch above,
    // never create files)
    // SAFETY: plain libc calls; the mask is restored at once.
    let mask = unsafe {
        let m = libc::umask(0o022);
        libc::umask(m);
        m
    };
    UMASK.store(
        (mask as u32 & 0o777) | share::UMASK_KNOWN,
        Ordering::Release,
    );
}

/// INST1's piece C: is `dev` (`st_dev`, truncated as the table keeps it) a disk this process has
/// already found to be local (APFS, HFS+)? No system call.
pub(super) fn known_local(dev: u64) -> bool {
    let d = dev as u32 as u64;
    DEVS.iter().any(|e| e.load(Ordering::Relaxed) == d + 1)
}

/// INST1's piece C, on every mount, unmount or file-system change (inst.rs `volwatch`): no device
/// is known to be a local disk any more (each is checked again with `fstatfs` or `statfs`), so a
/// device number another volume took over is never trusted for the old one.
#[cfg(any(target_os = "macos", test))]
pub(super) fn forget_local_disks() {
    for e in &DEVS {
        e.store(0, Ordering::SeqCst);
    }
}

/// Tests: `dev` becomes a known local disk (as a first creation on it makes it).
#[cfg(test)]
pub(super) fn know_local_for_tests(dev: u64) {
    if known_local(dev) {
        return;
    }
    let d = dev as u32 as u64;
    for e in &DEVS {
        if e.compare_exchange(0, d + 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
    panic!("the table of local disks is full");
}

pub(super) fn local_disk(fd: i32, dev: u64) -> bool {
    if DEVS.iter().any(|d| d.load(Ordering::Relaxed) == dev + 1) {
        return true;
    }
    let g = super::inst::volwatch::generation();
    // SAFETY: fstatfs into a zeroed buffer.
    let mut sf: libc::statfs = unsafe { core::mem::zeroed() };
    // SAFETY: `sf` is a live local statfs buffer; fstatfs only writes into it.
    if unsafe { libc::fstatfs(fd, &mut sf) } != 0 {
        return false;
    }
    local_fs(&sf, dev, g)
}

/// K4.6: whether the directory that will hold the new name `unix` (absolute, no trailing slash)
/// is on a local disk, before anything is made there (a refused creation leaves no file behind).
fn parent_local_disk(unix: &[u8]) -> bool {
    let Some(cut) = unix.iter().rposition(|&c| c == b'/') else {
        return false;
    };
    let mut buf = [0u8; share::UNIX_MAX + 2];
    let n = cut.max(1);
    if n >= buf.len() {
        return false;
    }
    buf[..n].copy_from_slice(&unix[..n]);
    let p = buf.as_ptr().cast::<libc::c_char>();
    // SAFETY: stat into a zeroed buffer; `buf` is NUL-terminated (zeroed past `n`).
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::stat(p, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return false;
    }
    let dev = st.st_dev as u32 as u64;
    if DEVS.iter().any(|d| d.load(Ordering::Relaxed) == dev + 1) {
        return true;
    }
    let g = super::inst::volwatch::generation();
    // SAFETY: statfs into a zeroed buffer; `p` as above.
    let mut sf: libc::statfs = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statfs(p, &mut sf) } != 0 {
        return false;
    }
    local_fs(&sf, dev, g)
}

/// INST1's piece B: takes the device the name lookup noted for the parent of `unix` (at most once;
/// nothing with the piece off).
fn noted_parent(unix: &[u8]) -> Option<u64> {
    (super::inst::features() & super::inst::INST_PARENT != 0)
        .then(|| super::inst::parent_note(unix))
        .flatten()
}

/// [`parent_local_disk`], or with INST1's piece B ([`super::inst`], `VMMATE_INSTALL_FAST`) the device
/// the name lookup noted for exactly this parent, when it is a disk already known to be local: the
/// `stat` is then not repeated. No usable note: the `stat` as before. `noted` is [`noted_parent`]'s
/// take, made when the creation starts.
fn parent_local(unix: &[u8], noted: Option<u64>) -> bool {
    let f = super::inst::features();
    if f & super::inst::INST_PARENT != 0 {
        if let Some(dev) = noted
            && DEVS.iter().any(|d| d.load(Ordering::Relaxed) == dev + 1)
        {
            super::inst::bump(f, super::inst::ctr::PARENT_DEV);
            return true;
        }
        super::inst::bump(f, super::inst::ctr::PARENT_MISS);
    }
    parent_local_disk(unix)
}

/// Whether `sf` is a local disk the server caches descriptors of (remembering `dev` when it is).
/// Is `sf` a local disk? If so `dev` joins the table, unless a volume changed since `g`
/// (INST1's piece C, [`super::inst::volwatch`]); then the answer stands for this call only. With
/// the case piece on, the volume's case is read here too, once per disk and volume generation.
fn local_fs(sf: &libc::statfs, dev: u64, g: u64) -> bool {
    #[cfg(target_os = "macos")]
    let ok = {
        let name: [u8; 16] = core::array::from_fn(|i| sf.f_fstypename[i] as u8);
        let n = name.iter().position(|&c| c == 0).unwrap_or(16);
        matches!(&name[..n], b"apfs" | b"hfs")
    };
    // the Linux test host (crate::host): its local disk file systems (ext2-4, btrfs, xfs) and a
    // container's overlayfs; not tmpfs, whose magic devtmpfs shares
    #[cfg(target_os = "linux")]
    let ok = matches!(
        sf.f_type as u64,
        0xef53 | 0x9123_683e | 0x5846_5342 | 0x794c_7630
    );
    if ok {
        if let Some(d) = DEVS.iter().find(|d| {
            d.compare_exchange(0, dev + 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        }) && super::inst::volwatch::changed_since(g)
        {
            let _ = d.compare_exchange(dev + 1, 0, Ordering::SeqCst, Ordering::Relaxed);
        }
        #[cfg(target_os = "macos")]
        if super::inst::features() & super::inst::INST_CASE != 0 {
            super::inst::volwatch::learn(dev, &sf.f_mntonname, g);
        }
    }
    ok
}

/// Sends `fd` to the server tagged `tag` (Wine's descriptor message, with FOPEN_TID as the
/// thread). The server keeps it for the op 6 record that names the tag.
pub(super) fn send_tagged(fd: i32, tag: u32) -> bool {
    let sock = SOCKET.load(Ordering::Acquire);
    if sock < 0 {
        return false;
    }
    let data: [u32; 2] = [FOPEN_TID, tag];
    // SAFETY: a stack message with one SCM_RIGHTS descriptor, built with the libc macros.
    unsafe {
        let mut cbuf = [0u64; 4];
        let mut iov = libc::iovec {
            iov_base: data.as_ptr() as *mut libc::c_void,
            iov_len: 8,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(4) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        if c.is_null() {
            return false;
        }
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(4) as _;
        core::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), fd);
        msg.msg_controllen = (*c).cmsg_len as _;
        loop {
            // never blocks (the caller holds the queue's lock): a full socket takes the request path
            let r = libc::sendmsg(sock, &msg, libc::MSG_DONTWAIT);
            if r == 8 {
                return true;
            }
            if r < 0 && crate::host::errno() == libc::EINTR {
                continue;
            }
            return false;
        }
    }
}

/// What a local open found out about the file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opened {
    pub fd: i32,
    pub ty: u32,
    pub dev: u64,
    pub ino: u64,
}

/// Opens `unix` as the server's `open_fd` would for `mapped` access and `options`; None for
/// anything the request path must decide (a failure, a special file, a directory mismatch, a
/// file system whose descriptors the server does not cache).
fn open_like_server(unix: *const libc::c_char, mapped: u32, options: u32) -> Option<Opened> {
    let mode = open_mode(mapped, options);
    let flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: NUL-terminated path from the caller.
    let mut fd = unsafe { libc::open(unix, mode | flags) };
    if fd < 0 && crate::host::errno() == libc::EISDIR && mapped & FILE_UNIX_WRITE_ACCESS != 0 {
        // the server retries a directory read-only
        // SAFETY: as above.
        fd = unsafe { libc::open(unix, libc::O_RDONLY | flags) };
    }
    if fd < 0 {
        return None;
    }
    let close = |fd| {
        // SAFETY: our own descriptor.
        unsafe { libc::close(fd) };
    };
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        close(fd);
        return None;
    }
    let ty = match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => FD_TYPE_FILE,
        libc::S_IFDIR => FD_TYPE_DIR,
        _ => 0,
    };
    let dev = st.st_dev as u32 as u64;
    if ty == 0
        || (options & FILE_DIRECTORY_FILE != 0 && ty != FD_TYPE_DIR)
        || (options & FILE_NON_DIRECTORY_FILE != 0 && ty == FD_TYPE_DIR)
        || !local_disk(fd, dev)
    {
        close(fd);
        return None;
    }
    Some(Opened {
        fd,
        ty,
        dev,
        ino: st.st_ino,
    })
}

/// Files whose last queued closes this process made (their pending-table keys), newest last.
static CLOSED: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static CLOSED_NEXT: AtomicU32 = AtomicU32::new(0);

/// K2 queued the close of a handle whose cached descriptor is `fd` (still open here): remember
/// its file, which the server holds open until it applies the close.
pub fn note_queued_close(fd: i32) {
    if fd < 0 || super::vmm_nt_file_features() & FILE_LOCAL_OPEN == 0 {
        return;
    }
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return;
    }
    let i = CLOSED_NEXT.fetch_add(1, Ordering::Relaxed) as usize % CLOSED.len();
    CLOSED[i].store(
        share::pend_key(st.st_dev as u32 as u64, st.st_ino),
        Ordering::Relaxed,
    );
}

fn recently_closed(key: u64) -> bool {
    CLOSED.iter().any(|k| k.load(Ordering::Relaxed) == key)
}

/// When this process has queued closes the server has not applied, rings the doorbell, waits until
/// they are applied (the server's drain runs inside its odd epoch) and reads the summary again.
fn after_own_closes(a: &Area, dev: u64, ino: u64, deadline: Deadline) -> Option<Srv> {
    if !crate::obj::mirror::closes_pending() {
        return None;
    }
    bump(ctr::OPEN_LOCAL_DRAINED);
    crate::obj::ring_bell_now();
    if !own_closes_applied(deadline) || !a.fence(deadline) {
        return None;
    }
    a.srv_get(dev, ino)
}

/// Waits (until `deadline`: it may run with signals blocked) until the server has applied this
/// process's queued closes; the caller rang the doorbell.
pub(crate) fn own_closes_applied(deadline: Deadline) -> bool {
    let mut i = 0u32;
    loop {
        if !crate::obj::mirror::closes_pending() {
            return true;
        }
        if i < 256 {
            core::hint::spin_loop();
            i += 1;
        } else if deadline.passed() {
            return false;
        } else {
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
        }
    }
}

fn unlinked(fd: i32) -> bool {
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    unsafe { libc::fstat(fd, &mut st) != 0 || st.st_nlink == 0 }
}

fn bump(which: usize) {
    super::bump(which);
}

pub(super) fn cstr_len(p: *const libc::c_char) -> usize {
    // SAFETY: NUL-terminated by the caller.
    unsafe { libc::strlen(p) }
}

/// A local open queued for the server: the handle at a reserved index, its pending counts.
pub(super) struct Reg {
    index: usize,
    hgen: u32,
    /// the handle value
    pub h: u32,
    /// what the other processes' pending opens of the inode counted before this one
    pub before: Pend,
    /// the record's name slot and descriptor tag (they name the server's outcome)
    slot: usize,
    tag: u32,
}

/// What a queued open comes to after the fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// it stands
    Keep,
    /// it conflicts with an open the server or another process made (withdraw)
    Conflict,
    /// it must be withdrawn for another reason (a pending delete, a lost link, no consistent
    /// view of the server's state)
    Withdraw,
    /// the server could not place it (the index is a tombstone)
    Failed,
}

impl Reg {
    /// Withdraws the open: a queued close of its handle (the server applies the open first). A
    /// full close queue rings the doorbell and tries again once the server drained it. False when
    /// it is still full: the caller must close the handle through the server.
    pub(super) fn withdraw(&self, deadline: Deadline) -> bool {
        obj::pending::remove(self.index, self.hgen);
        let queued = |ring: Option<bool>| {
            // the pending flag went from 0 to 1: ring the doorbell, as every queued close does
            if ring == Some(true) {
                crate::obj::ring_bell_now();
            }
            ring.is_some()
        };
        if queued(crate::obj::mirror::enqueue(self.index, self.hgen)) {
            return true;
        }
        crate::obj::ring_bell_now();
        own_closes_applied(deadline) && queued(crate::obj::mirror::enqueue(self.index, self.hgen))
    }

    /// Decides the open after the fence from the server's summary `srv` of its inode (read before
    /// this call) and, when the server has applied the record meanwhile, its outcome.
    pub(super) fn judge(
        &self,
        a: &Area,
        region: usize,
        o: &Opened,
        mapped: u32,
        sharing: u32,
        srv: Option<Srv>,
    ) -> Verdict {
        // the outcome after the summary: when the record was not applied yet, the summary did not
        // count this open; when it was, the server's own check (which saw every earlier open)
        // decided, and the summary would count this open against itself
        let outcome = a.result(region, self.slot, self.tag);
        // the caller counted why there is no summary
        let Some(srv) = srv else {
            return Verdict::Withdraw;
        };
        // a table frozen when it filled up no longer tells the server's opens
        if a.broken() {
            bump(ctr::OPEN_LOCAL_EARLY);
            return Verdict::Withdraw;
        }
        if srv.unlink || unlinked(o.fd) {
            bump(ctr::OPEN_LOCAL_UNLINK);
            return Verdict::Withdraw;
        }
        match outcome {
            Some(share::outcome::CLEAN) => Verdict::Keep,
            Some(share::outcome::FORCED) => Verdict::Conflict,
            Some(share::outcome::FAILED) => Verdict::Failed,
            Some(_) => Verdict::Withdraw,
            None if !obj::still_reserved(self.index, self.hgen) => {
                // applied, its outcome overwritten by a later record of the same slot: the
                // summary may count this open, so it cannot decide
                bump(ctr::OPEN_LOCAL_FENCE);
                Verdict::Withdraw
            }
            None if share::shares(mapped, sharing, srv, self.before) => Verdict::Keep,
            None => Verdict::Conflict,
        }
    }
}

/// Registers the open `o` (the caller blocks signals): its pending counts, a name slot with `unix`
/// and `nt`, a handle from the pool, the descriptor sent tagged and an op 6 record with the
/// requested `access` (the server maps it again). None: nothing stays registered (the caller still
/// owns and closes the descriptor).
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
pub(super) fn register(
    a: &Area,
    ring: views::Map,
    region: usize,
    o: &Opened,
    unix: &[u8],
    nt: &[u8],
    access: u32,
    mapped: u32,
    sharing: u32,
    options: u32,
    attrs: u32,
) -> Option<Reg> {
    let contrib = Pend::contrib(mapped, sharing);
    let key = share::pend_key(o.dev, o.ino);
    let inherit = if attrs & OBJ_INHERIT != 0 {
        crate::obj::layout::ACCESS_INHERIT
    } else {
        0
    };
    let hty = if o.ty == FD_TYPE_DIR {
        ty::DIRECTORY
    } else {
        ty::FILE
    };
    // the pending counts first: the later of two racing opens sees the earlier one
    let pend = if contrib != 0 {
        let Some(p) = a.pend_add(key, contrib) else {
            bump(ctr::OPEN_LOCAL_BUSY);
            return None;
        };
        Some(p)
    } else {
        None
    };
    let undo_pend = || {
        if let Some((slot, _)) = pend {
            a.pend_sub(slot, contrib);
        }
    };
    // a conflict with an open another process counted meanwhile gives up before anything is sent
    let before = pend.map_or(Pend::default(), |p| p.1);
    if !a
        .srv_get(o.dev, o.ino)
        .is_some_and(|srv| share::shares(mapped, sharing, srv, before))
    {
        undo_pend();
        bump(ctr::OPEN_LOCAL_SHARING);
        return None;
    }
    let Some(slot) = a.name_put(region, unix, nt) else {
        undo_pend();
        bump(ctr::OPEN_LOCAL_BUSY);
        return None;
    };
    let Some((index, hgen)) = ring.pool_take(region) else {
        a.name_free(region, slot);
        undo_pend();
        bump(ctr::OPEN_LOCAL_NOPOOL);
        return None;
    };
    let h = ((index as u32) + 1) << 2;
    if !obj::pending::add(index, hgen, mapped | inherit, hty, 0, obj::still_reserved) {
        views::pool_return(ring, region, index, hgen);
        a.name_free(region, slot);
        undo_pend();
        bump(ctr::OPEN_LOCAL_BUSY);
        return None;
    }
    let tag = next_tag();
    let rec = views::Rec {
        op: views::OP_FOPEN,
        mapping: h,
        base: contrib,
        size: o.ino,
        start: o.dev | (pend.map_or(0, |p| p.0 as u64 + 1)) << 32,
        access,
        pad: [hgen, sharing, options, attrs, slot as u32, tag, o.ty],
    };
    // the descriptor before the record (the server finds it in the socket when it applies the
    // record), both under the queue's lock with room checked first: a descriptor is sent only
    // when its record is certain to follow
    if !views::push_rec_with(ring, region, &rec, || send_tagged(o.fd, tag)) {
        obj::pending::remove(index, hgen);
        views::pool_return(ring, region, index, hgen);
        a.name_free(region, slot);
        undo_pend();
        bump(ctr::OPEN_LOCAL_BUSY);
        return None;
    }
    Some(Reg {
        index,
        hgen,
        h,
        before,
        slot,
        tag,
    })
}

/// `NtCreateFile` of `unix` (the Unix name ntdll resolved, NUL-terminated) by the NT name `nt`
/// (`nt_len` bytes of UTF-16) in the process. 1: opened; `*handle` is the new handle, `*fd` its
/// descriptor for the caller to cache (type `*ty`, granted access `*granted`). 0: take the request
/// path (nothing changed). -1: withdrawn, the close queue full: the caller closes `*handle` with a
/// request, restores the signal mask `*granted` (left blocked), then takes the request path.
///
/// # Safety
/// `unix` is NUL-terminated, `nt` points to `nt_len` readable bytes, the out pointers are writable.
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
pub unsafe extern "C" fn vmm_file_open_local(
    unix: *const libc::c_char,
    nt: *const u8,
    nt_len: u32,
    access: u32,
    sharing: u32,
    disposition: u32,
    options: u32,
    attrs: u32,
    handle: *mut u32,
    fd: *mut i32,
    ty: *mut u32,
    granted: *mut u32,
) -> i32 {
    let f = super::vmm_nt_file_features();
    if f & FILE_LOCAL_OPEN == 0 || f & FILE_VERIFY != 0 || unix.is_null() || nt.is_null() {
        return 0;
    }
    if !eligible(access, disposition, options, attrs) {
        bump(ctr::OPEN_LOCAL_ARGS);
        return 0;
    }
    let ulen = cstr_len(unix);
    // SAFETY: caller contract.
    let (ub, nb) = unsafe {
        (
            core::slice::from_raw_parts(unix.cast::<u8>(), ulen),
            core::slice::from_raw_parts(nt, nt_len as usize),
        )
    };
    if ub.first() != Some(&b'/')
        || (nb.len() >= 2 && nb[..2] != [b'\\', 0])
        || ulen > share::UNIX_MAX
        || nb.len() > share::NT_MAX
        || !nb.len().is_multiple_of(2)
    {
        bump(ctr::OPEN_LOCAL_ARGS);
        return 0;
    }
    let (Some(a), Some((ring, region))) = (area(), views::client_ring()) else {
        bump(ctr::OPEN_LOCAL_EARLY);
        return 0;
    };
    if a.broken() {
        bump(ctr::OPEN_LOCAL_EARLY);
        return 0;
    }
    let mapped = map_access(access);
    let Some(o) = open_like_server(unix, mapped, options) else {
        bump(ctr::OPEN_LOCAL_FILE);
        return 0;
    };
    let open_ms = share::now_ms();
    // K4.6: a file another process is creating right now counts once its creator has added its
    // open (bounded; a creation slot left by a stopped creator goes stale)
    if !creations_settled(
        &a,
        Deadline::after_ms(SETTLE_MS),
        open_ms,
        share::pend_key(o.dev, o.ino),
    ) {
        // SAFETY: our own descriptor.
        unsafe { libc::close(o.fd) };
        bump(ctr::OPEN_LOCAL_FENCE);
        return 0;
    }
    // SAFETY: caller contract (the out pointers).
    unsafe {
        decide_local(
            &a, ring, region, &o, ub, nb, access, mapped, sharing, options, attrs, None, false,
            handle, fd, ty, granted,
        )
    }
}

/// Waits until no creation of the file with key `key` that began by the caller's `open` (at
/// `open_ms`) is in flight (K4.6, `Area::creating_begin`); false when `deadline` passed first.
fn creations_settled(a: &Area, deadline: Deadline, open_ms: u64, key: u64) -> bool {
    let mut i = 0u32;
    loop {
        if a.creations_settled_for(share::now_ms(), open_ms, key) {
            return true;
        }
        if i < 256 {
            core::hint::spin_loop();
            i += 1;
        } else if deadline.passed() {
            return false;
        } else if i < 2048 {
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            i += 1;
        } else {
            // a creation waiting for its request's answer (or a stalled creator)
            // SAFETY: plain libc call.
            unsafe { libc::usleep(50) };
        }
    }
}

/// K4.3's steps 2-4 for the open `o` the caller made (an existing file opened, or K4.6's new
/// one): a visible conflict first, then the registration, the fence and the decision. 1: kept,
/// the out values set as `vmm_file_open_local` sets them. 0: the descriptor is closed, nothing
/// stays registered. -1: withdrawn with the close queue full (`*handle`, `*granted` as for
/// `vmm_file_open_local`; the descriptor is closed). `creating`: K4.6's creation slot, which the
/// caller ends (after the decision when kept, after the request path's answer when not).
///
/// # Safety
/// The out pointers are writable.
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
unsafe fn decide_local(
    a: &Area,
    ring: views::Map,
    region: usize,
    o: &Opened,
    ub: &[u8],
    nb: &[u8],
    access: u32,
    mapped: u32,
    sharing: u32,
    options: u32,
    attrs: u32,
    creating: Option<share::Creating>,
    trunc: bool,
    handle: *mut u32,
    fd: *mut i32,
    ty: *mut u32,
    granted: *mut u32,
) -> i32 {
    let close_fd = || {
        // SAFETY: our own descriptor.
        unsafe { libc::close(o.fd) };
    };
    let key = share::pend_key(o.dev, o.ino);

    // a conflict already visible goes to the request path before anything is registered; one
    // with a file this process just closed (its close still queued) waits for the server to apply
    // this process's closes, then looks again
    let clear = |a: &Area| {
        a.srv_get(o.dev, o.ino)
            .is_some_and(|srv| !srv.unlink && share::shares(mapped, sharing, srv, a.pend_get(key)))
    };
    // K4.6: a creator does not wait for its own closes here (its creation slot stays held until
    // it ends it, and openers of the new file wait for that): a conflict on the new file goes to
    // the request path
    if !clear(a)
        && !(creating.is_none()
            && recently_closed(key)
            && after_own_closes(a, o.dev, o.ino, Deadline::after_ms(DECIDE_MS)).is_some()
            && clear(a))
    {
        close_fd();
        bump(ctr::OPEN_LOCAL_SHARING);
        return 0;
    }
    // step 3 (overwrite): only a file no other handle could map (M3, below)
    if trunc
        && !a
            .srv_get(o.dev, o.ino)
            .is_some_and(|srv| unmappable(srv, a.pend_get(key)))
    {
        close_fd();
        bump(ctr::OVERWRITE_LOCAL_HELD);
        return 0;
    }

    // from the registration to the decision with signals blocked: a thread stopped or ended in
    // between would leave the handle, its descriptor and its share counts behind (the waits are
    // bounded)
    let guard = crate::sig::Blocked::new();
    let reg = register(
        a, ring, region, o, ub, nb, access, mapped, sharing, options, attrs,
    );
    // a creator whose slot went stale before its counts were added (stalled over
    // `CREATING_STALE_MS`) may have lost to an opener that ignored the slot: the request path
    // decides then
    let stale = creating.is_some_and(|c| c.stale(share::now_ms()));
    let Some(reg) = reg else {
        drop(guard);
        close_fd();
        return 0;
    };
    // from here on the server applies the open; a withdrawal is a close of the handle
    let deadline = Deadline::after_ms(DECIDE_MS);
    // only a request handler can make an open the summary does not show yet: the doorbell's
    // drains (K4.6: rung by processes opening many files) apply queued records, and a queued open
    // counts in the pending table until its summary is published (`vmm_fopen_apply`), so waiting
    // for a drain would only serialize this open behind other processes' records
    let fenced = a.fence_req(deadline);
    let verdict = if stale {
        bump(ctr::CREATE_LOCAL_STALE);
        Verdict::Withdraw
    } else if !fenced {
        bump(ctr::OPEN_LOCAL_FENCE);
        Verdict::Withdraw
    } else {
        let srv = a.srv_get(o.dev, o.ino);
        if srv.is_none() {
            bump(ctr::OPEN_LOCAL_FENCE);
        }
        let v = reg.judge(a, region, o, mapped, sharing, srv);
        // an open this process closed a moment ago may still be the server's (its close is
        // queued): let the server apply the queued closes, then look again (a wait that runs
        // out is counted as drained: the request path decides)
        if v == Verdict::Conflict && recently_closed(key) {
            let srv = after_own_closes(a, o.dev, o.ino, deadline);
            reg.judge(a, region, o, mapped, sharing, srv)
        } else {
            v
        }
    };
    // step 3 (overwrite): Wine's server answers STATUS_USER_MAPPED_FILE to a truncating open of a
    // mapped file and truncates in the same request; here the truncate follows the decision, so
    // it is done only when no handle that could map the file exists (none with read or execute
    // access, no mapping, no pending mapping). A new mapping needs a read open and a section:
    // made by the server, a request far longer than the few system calls from here to the
    // truncate, made with signals blocked; made in a process (K5.6a), it is counted as pending
    // before that process's last writer check, which sees this open's registration, so one of
    // the two backs off. When the record was applied already, the summary counts this open's own
    // read access: only mappings are seen.
    let verdict = if trunc && verdict == Verdict::Keep {
        let ok = overwrite_unmappable(a, region, &reg, o, mapped, sharing);
        // the truncate always runs, even on an empty file (it moves the file's times)
        // SAFETY: our own descriptor.
        if ok && unsafe { libc::ftruncate(o.fd, 0) } == 0 {
            Verdict::Keep
        } else {
            bump(ctr::OVERWRITE_LOCAL_HELD);
            Verdict::Withdraw
        }
    } else {
        verdict
    };
    match verdict {
        Verdict::Keep => {}
        Verdict::Failed => {
            // the server could not place it: the index is a tombstone, nothing to close
            obj::pending::remove(reg.index, reg.hgen);
            drop(guard);
            close_fd();
            return 0;
        }
        Verdict::Withdraw | Verdict::Conflict => {
            if verdict == Verdict::Conflict {
                bump(ctr::OPEN_LOCAL_SHARING);
            }
            close_fd();
            if !reg.withdraw(deadline) {
                // the close queue stays full: the caller closes the handle through the server
                // (whose request applies the open first), then takes the request path. Signals
                // stay blocked until then: `*granted` holds the mask the caller restores.
                // SAFETY: caller contract.
                unsafe {
                    *handle = reg.h;
                    *granted = guard.keep();
                }
                return -1;
            }
            drop(guard);
            return 0;
        }
    }
    drop(guard);
    bump(ctr::OPEN_LOCAL);
    // K4.6: a process that opens or creates many files without a request in between (7-Zip's
    // extraction) wakes the server to apply its records while it goes on, before its name slots
    // run out (a full set would send the next open through the request path, which waits for
    // the whole batch)
    let queued = a.names_in_use(region);
    if queued == NAME_BELL || queued == NAME_BELL * 3 / 2 {
        crate::obj::ring_bell_now();
    }
    // SAFETY: caller contract.
    unsafe {
        *handle = reg.h;
        *fd = o.fd;
        *ty = o.ty;
        *granted = mapped & !RESERVED_ALL;
    }
    1
}

/// Step 3 (overwrite): whether no handle of the inode could map it (M3): no server open with read,
/// execute or mapping access, no pending open with read access, no pending mapping (K5.6a's data
/// sections made in a process, whose mapping access the summary shows only once applied).
fn unmappable(srv: Srv, pend: Pend) -> bool {
    srv.access & (share::READ_ACCESS | share::MAPPING_ANY) == 0
        && pend.n[0] == 0
        && pend.n[share::MAP] == 0
}

/// Step 3, right before the truncate: whether no other handle of the inode could map it, from the
/// summary and the pending counts read now (a reader that opened after the first check counts).
/// This open's own share: none when it does not read (its contribution has no reader, and the
/// summary's read bits are others'); when it reads, its reader is taken out of the pending counts
/// while its record is not applied (the server takes the counts back before it records the
/// outcome, so an outcome seen first means they are gone), and only the summary's mapping bits are
/// checked (its read bits may be this open's).
fn overwrite_unmappable(
    a: &Area,
    region: usize,
    reg: &Reg,
    o: &Opened,
    mapped: u32,
    sharing: u32,
) -> bool {
    let key = share::pend_key(o.dev, o.ino);
    let srv = a.srv_get(o.dev, o.ino).unwrap_or(Srv::NONE);
    if mapped & share::READ_ACCESS == 0 {
        return unmappable(srv, a.pend_get(key));
    }
    let own = Pend::unpack(Pend::contrib(mapped, sharing)).n[0];
    let (pend, maps) = if a.result(region, reg.slot, reg.tag).is_some() {
        let p = a.pend_get(key);
        (p.n[0], p.n[share::MAP])
    } else {
        let p = a.pend_get(key);
        if a.result(region, reg.slot, reg.tag).is_some() {
            // applied meanwhile: its counts may have gone before the read above
            let p = a.pend_get(key);
            (p.n[0], p.n[share::MAP])
        } else {
            (p.n[0].saturating_sub(own), p.n[share::MAP])
        }
    };
    // a data section made in another process (K5.6a) counts as a mapping from before its last
    // writer check until the server applied it and its mapping access is in the summary (read
    // above, after this open's registration: both sides add, then read, sequentially consistent)
    srv.access & share::MAPPING_ANY == 0 && pend == 0 && maps == 0
}

// ---------------------------------------------------------------- K4.6: creations

const FILE_SUPERSEDE: u32 = 0;
const FILE_CREATE: u32 = 2;
const FILE_OVERWRITE: u32 = 4;
const FILE_OVERWRITE_IF: u32 = 5;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const FILE_ATTRIBUTE_READONLY: u32 = 1;

/// The process's umask | `share::UMASK_KNOWN` (0: not read yet).
static UMASK: AtomicU32 = AtomicU32::new(0);

/// Whether the arguments of a creation allow a local one (before any file is touched): the
/// dispositions that create a missing name (a directory only with `FILE_CREATE` / `FILE_OPEN_IF`:
/// the server refuses a directory with a truncating disposition), K4.3's other rules.
pub fn create_eligible(access: u32, disposition: u32, options: u32, attrs: u32) -> bool {
    let dir = options & FILE_DIRECTORY_FILE != 0;
    let disposition_ok = match disposition {
        FILE_CREATE | FILE_OPEN_IF => true,
        FILE_OVERWRITE_IF | FILE_SUPERSEDE => !dir,
        _ => false,
    };
    disposition_ok
        && !(dir && options & FILE_NON_DIRECTORY_FILE != 0)
        && options & FILE_DELETE_ON_CLOSE == 0
        && access & (MAXIMUM_ALLOWED | ACCESS_SYSTEM_SECURITY) == 0
        && map_access(access) & !RESERVED_ALL != 0
        && attrs & !(OBJ_INHERIT | OBJ_CASE_INSENSITIVE) == 0
}

/// Step 3: whether the arguments allow an overwrite of an existing file here (`FILE_OVERWRITE`,
/// `FILE_OVERWRITE_IF`, `FILE_SUPERSEDE`; plain files only: the server answers a directory with a
/// collision), K4.3's other rules.
pub fn overwrite_eligible(access: u32, disposition: u32, options: u32, attrs: u32) -> bool {
    matches!(
        disposition,
        FILE_OVERWRITE | FILE_OVERWRITE_IF | FILE_SUPERSEDE
    ) && options & FILE_DIRECTORY_FILE == 0
        && options & FILE_DELETE_ON_CLOSE == 0
        && access & (MAXIMUM_ALLOWED | ACCESS_SYSTEM_SECURITY) == 0
        && map_access(access) & !RESERVED_ALL != 0
        && attrs & !(OBJ_INHERIT | OBJ_CASE_INSENSITIVE) == 0
}

/// The access the server's `create_file` asks for (`FILE_OVERWRITE_IF` and `FILE_OVERWRITE` add
/// the attributes write).
pub fn create_access(access: u32, disposition: u32) -> u32 {
    if disposition == FILE_OVERWRITE_IF || disposition == FILE_OVERWRITE {
        access | FILE_WRITE_ATTRIBUTES
    } else {
        access
    }
}

/// The mode bits the server's `create_file` gives a new file or directory with no security
/// descriptor (before the umask): read-only by the DOS attribute, executable bits for `.exe` and
/// `.com` wherever the read bits are.
pub fn create_mode(dir: bool, file_attrs: u32, unix_name: &[u8]) -> u32 {
    let ro = file_attrs & FILE_ATTRIBUTE_READONLY != 0;
    let mut m = match (dir, ro) {
        (true, true) => 0o555,
        (true, false) => 0o777,
        (false, true) => 0o444,
        (false, false) => 0o666,
    };
    if is_executable(unix_name) {
        m |= (m & 0o444) >> 2;
    }
    m
}

/// Whether a file made with `mode` under `umask` can be opened again by the request path for the
/// open mode the creation asks for (H2: a creation made here but not kept is finished by the
/// server's `FILE_OPEN_IF` of the made name, which checks the new file's owner bits: a read-only
/// file opened for writing would fail with STATUS_ACCESS_DENIED, where `create_file` writes the
/// new file it opened with `O_CREAT`). Directories always open read-only.
pub fn create_reopenable(mapped: u32, options: u32, mode: u32, umask: u32) -> bool {
    open_mode(mapped, options) == libc::O_RDONLY || (mode & !umask) & 0o200 != 0
}

/// The device and inode `unix` names, without following a final link (None when it cannot be
/// read).
fn lstat_id(unix: *const libc::c_char) -> Option<(u64, u64)> {
    // SAFETY: lstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: NUL-terminated path from the caller; `st` is a live local buffer.
    (unsafe { libc::lstat(unix, &mut st) } == 0).then_some((st.st_dev as u32 as u64, st.st_ino))
}

/// Makes the new file or directory `unix` and opens it as the server would; None when nothing was
/// made (`exists`: the name was there).
fn create_like_server(
    unix: *const libc::c_char,
    mapped: u32,
    options: u32,
    mode: u32,
    exists: &mut bool,
) -> Option<Result<Opened, ()>> {
    let flags = libc::O_NONBLOCK | libc::O_CLOEXEC;
    let errno = crate::host::errno;
    let dir = options & FILE_DIRECTORY_FILE != 0;
    let fd = if dir {
        // SAFETY: NUL-terminated path from the caller.
        if unsafe { libc::mkdir(unix, mode as libc::mode_t) } != 0 {
            *exists = errno() == libc::EEXIST;
            return None;
        }
        // made: from here on the name exists, whatever the outcome
        // SAFETY: as above.
        unsafe {
            libc::open(
                unix,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | flags,
            )
        }
    } else {
        // O_EXCL: a name that appeared meanwhile, or a symbolic link (never followed), is the
        // request path's
        // SAFETY: as above.
        let fd = unsafe {
            libc::open(
                unix,
                open_mode(mapped, options) | libc::O_CREAT | libc::O_EXCL | flags,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            *exists = errno() == libc::EEXIST;
            return None;
        }
        fd
    };
    if fd < 0 {
        return Some(Err(()));
    }
    let close = |fd| {
        // SAFETY: our own descriptor.
        unsafe { libc::close(fd) };
    };
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        close(fd);
        return Some(Err(()));
    }
    let (want, ty) = if dir {
        (libc::S_IFDIR, FD_TYPE_DIR)
    } else {
        (libc::S_IFREG, FD_TYPE_FILE)
    };
    let dev = st.st_dev as u32 as u64;
    if st.st_mode & libc::S_IFMT != want || !local_disk(fd, dev) {
        close(fd);
        return Some(Err(()));
    }
    Some(Ok(Opened {
        fd,
        ty,
        dev,
        ino: st.st_ino,
    }))
}

/// K4.6: `NtCreateFile` of `unix` that may create it (docs/designs/k4-file-io.md §K4.6). As
/// `vmm_file_open_local`, with the disposition by pointer and the file attributes `file_attrs`:
/// `FILE_OPEN` / `FILE_OPEN_IF` of an existing file are K4.3's open; a missing name is created here
/// (`O_CREAT | O_EXCL`, or `mkdir`, with the server's mode bits) and the new file is registered as
/// K4.3 registers an open, with its fence and decision. When the name was made here but the open
/// is not kept (0 or -1), `*disposition` `FILE_CREATE` becomes `FILE_OPEN_IF`: the request opens
/// the new file, and the caller still reports it created. `made_id`: four values the caller zeroes;
/// the made file's device and inode, then the creation slot held over that request, which the
/// caller ends with `vmm_file_create_done` after the request's answer.
///
/// # Safety
/// As `vmm_file_open_local`; `disposition` is readable and writable, `made_id` holds four values.
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
pub unsafe extern "C" fn vmm_file_open_local2(
    unix: *const libc::c_char,
    nt: *const u8,
    nt_len: u32,
    access: u32,
    sharing: u32,
    disposition: *mut u32,
    options: u32,
    attrs: u32,
    file_attrs: u32,
    made_id: *mut u64,
    handle: *mut u32,
    fd: *mut i32,
    ty: *mut u32,
    granted: *mut u32,
) -> i32 {
    if disposition.is_null() || made_id.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let disp = unsafe { *disposition };
    // INST1's piece B: the note the lookup left for this creation is taken here, before any way
    // out, so a creation that ends early leaves no note a later one could take
    let noted = (disp != FILE_OPEN && disp != FILE_OVERWRITE && !unix.is_null())
        .then(|| {
            // SAFETY: caller contract (`unix` is a NUL-terminated string).
            noted_parent(unsafe { core::slice::from_raw_parts(unix.cast::<u8>(), cstr_len(unix)) })
        })
        .flatten();
    if disp == FILE_OPEN || disp == FILE_OPEN_IF {
        // SAFETY: caller contract.
        let r = unsafe {
            vmm_file_open_local(
                unix, nt, nt_len, access, sharing, disp, options, attrs, handle, fd, ty, granted,
            )
        };
        if r != 0 || disp == FILE_OPEN {
            return r;
        }
    }
    let f = super::vmm_nt_file_features();
    if f & FILE_VERIFY != 0 || unix.is_null() || nt.is_null() {
        return 0;
    }
    let create = f & FILE_LOCAL_CREATE != 0 && create_eligible(access, disp, options, attrs);
    let overwrite =
        f & FILE_LOCAL_OVERWRITE != 0 && overwrite_eligible(access, disp, options, attrs);
    if !create && !overwrite {
        return 0;
    }
    let ulen = cstr_len(unix);
    // SAFETY: caller contract.
    let (ub, nb) = unsafe {
        (
            core::slice::from_raw_parts(unix.cast::<u8>(), ulen),
            core::slice::from_raw_parts(nt, nt_len as usize),
        )
    };
    if ub.first() != Some(&b'/')
        || ub.last() == Some(&b'/')
        || (nb.len() >= 2 && nb[..2] != [b'\\', 0])
        || ulen > share::UNIX_MAX
        || nb.len() > share::NT_MAX
        || !nb.len().is_multiple_of(2)
    {
        bump(ctr::OPEN_LOCAL_ARGS);
        return 0;
    }
    let (Some(a), Some((ring, region))) = (area(), views::client_ring()) else {
        bump(ctr::OPEN_LOCAL_EARLY);
        return 0;
    };
    let req_access = create_access(access, disp);
    // step 3: `FILE_OVERWRITE` (never creates), or an overwrite with creations off
    if !create {
        // SAFETY: caller contract (the out pointers).
        return unsafe {
            overwrite_existing(
                &a, ring, region, unix, ub, nb, req_access, sharing, options, attrs, handle, fd,
                ty, granted,
            )
        };
    }
    // the new file's mode bits are the server's only under the server's umask
    let own = UMASK.load(Ordering::Acquire);
    if a.broken() || own & share::UMASK_KNOWN == 0 || a.umask() != Some(own & 0o777) {
        bump(ctr::CREATE_LOCAL_REFUSED);
        return 0;
    }
    let mapped = map_access(req_access);
    let mode = create_mode(options & FILE_DIRECTORY_FILE != 0, file_attrs, ub);
    // a creation on a volume the server keeps no descriptors of is the server's from the start
    // (nothing is made there)
    if !parent_local(ub, noted) {
        bump(ctr::CREATE_LOCAL_REFUSED);
        return 0;
    }
    // a read-only file made here for writing (git's objects, CopyFile of a read-only source) can
    // be opened again for writing by H2's fallback only once it is writable: see below
    let reopenable = create_reopenable(mapped, options, mode, own & 0o777);
    // every signal stays blocked while the creation slot is held: a suspension or a thread's
    // termination in between would leave the slot to go stale, and an opener would then win
    // against the creator (the waits inside are bounded)
    let guard = crate::sig::Blocked::new();
    let Some(slot) = a.creating_begin(region, share::now_ms()) else {
        drop(guard);
        bump(ctr::CREATE_LOCAL_REFUSED);
        return 0;
    };
    let mut exists = false;
    let made = match create_like_server(unix, mapped, options, mode, &mut exists) {
        None => {
            a.creating_end(slot);
            drop(guard);
            bump(if exists {
                ctr::CREATE_LOCAL_EXISTS
            } else {
                ctr::CREATE_LOCAL_REFUSED
            });
            if exists && overwrite {
                // step 3: the name exists, `FILE_OVERWRITE_IF` / `FILE_SUPERSEDE` overwrite it
                // SAFETY: caller contract (the out pointers).
                return unsafe {
                    overwrite_existing(
                        &a, ring, region, unix, ub, nb, req_access, sharing, options, attrs,
                        handle, fd, ty, granted,
                    )
                };
            }
            return 0;
        }
        Some(m) => m,
    };
    // only openers of the made file wait for this slot from here on (a name made but not opened
    // here is looked up without following a link; unknown, every opener waits for it)
    let made_file = match &made {
        Ok(o) => Some((o.dev, o.ino)),
        Err(()) => lstat_id(unix),
    };
    if let Some((dev, ino)) = made_file {
        a.creating_set_key(slot, share::pend_key(dev, ino));
    }
    let made_file = made.as_ref().ok().map(|o| (o.dev, o.ino));
    let keep = f & FILE_CREATE_FALLBACK == 0;
    let r = match made {
        // test switch: every made name goes through H2's fallback
        Ok(o) if !keep => {
            // SAFETY: our own descriptor.
            unsafe { libc::close(o.fd) };
            0
        }
        // SAFETY: caller contract (the out pointers).
        Ok(o) => unsafe {
            decide_local(
                &a,
                ring,
                region,
                &o,
                ub,
                nb,
                req_access,
                mapped,
                sharing,
                options,
                attrs,
                Some(slot),
                false,
                handle,
                fd,
                ty,
                granted,
            )
        },
        Err(()) => 0,
    };
    // the slot stays held until the open is the server's: kept here, the decision added its
    // counts; not kept, the name exists without any open the server knows of until the request
    // path's answer, so the slot goes with the request (`vmm_file_create_done`) and openers in
    // other processes keep waiting for it (an opener that went ahead in between opened
    // a name a `CREATE_NEW` with no sharing was making)
    if r == 1 {
        a.creating_end(slot);
    } else {
        hold_for_request(made_id, slot);
    }
    if r == -1 {
        // withdrawn with the close queue full: signals stay blocked until the caller's close, and
        // the mask it restores is the one from before this call
        // SAFETY: caller contract.
        unsafe { *granted = guard.keep() };
    } else {
        drop(guard);
    }
    if r == 1 {
        bump(ctr::CREATE_LOCAL);
    } else {
        // the name exists now (made here): the request opens it
        bump(ctr::CREATE_LOCAL_FALLBACK);
        let mut d = if disp == FILE_CREATE {
            FILE_OPEN_IF
        } else {
            disp
        };
        if let (false, Some((dev, ino))) = (reopenable, made_file) {
            // the request opens the made file for writing: owner-writable until the caller has
            // its answer, then the server's mode again (`vmm_file_create_restore`); only the
            // file made here (by device and inode), never through a symbolic link
            let eff = mode & !(own & 0o777) & 0o7777;
            if chmod_made(unix, -1, dev, ino, eff | 0o200) {
                d |= DISP_RESTORE_MODE | (eff << 16);
                // SAFETY: caller contract (two values).
                unsafe {
                    *made_id = dev;
                    *made_id.add(1) = ino;
                }
            }
        }
        // SAFETY: caller contract.
        unsafe { *disposition = d };
    }
    r
}

/// Step 3: the overwrite of the existing file `unix` (K4.3's open for `req_access`, the server's
/// access of the disposition, then the truncate after the decision, see `decide_local`). As
/// `vmm_file_open_local`'s results; 0 also when the name is missing (the request path creates it)
/// or is not a plain file.
///
/// # Safety
/// As `vmm_file_open_local`; `unix` is NUL-terminated and `ub` / `nb` its and the NT name's bytes.
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
unsafe fn overwrite_existing(
    a: &Area,
    ring: views::Map,
    region: usize,
    unix: *const libc::c_char,
    ub: &[u8],
    nb: &[u8],
    req_access: u32,
    sharing: u32,
    options: u32,
    attrs: u32,
    handle: *mut u32,
    fd: *mut i32,
    ty: *mut u32,
    granted: *mut u32,
) -> i32 {
    if a.broken() {
        bump(ctr::OPEN_LOCAL_EARLY);
        return 0;
    }
    let mapped = map_access(req_access);
    let Some(o) = open_like_server(unix, mapped, options) else {
        bump(ctr::OPEN_LOCAL_FILE);
        return 0;
    };
    let open_ms = share::now_ms();
    let close = || {
        // SAFETY: our own descriptor.
        unsafe { libc::close(o.fd) };
    };
    if o.ty != FD_TYPE_FILE {
        close();
        bump(ctr::OPEN_LOCAL_FILE);
        return 0;
    }
    // as K4.3's opens: a file another process is creating counts once its creator added its open
    if !creations_settled(
        a,
        Deadline::after_ms(SETTLE_MS),
        open_ms,
        share::pend_key(o.dev, o.ino),
    ) {
        close();
        bump(ctr::OPEN_LOCAL_FENCE);
        return 0;
    }
    // SAFETY: caller contract (the out pointers).
    let r = unsafe {
        decide_local(
            a, ring, region, &o, ub, nb, req_access, mapped, sharing, options, attrs, None, true,
            handle, fd, ty, granted,
        )
    };
    if r == 1 {
        bump(ctr::OVERWRITE_LOCAL);
    }
    r
}

/// Keeps `slot` in the caller's `made_id[2..4]` until `vmm_file_create_done`. Signals are
/// unblocked from here to that call: a thread suspended or ended in between leaves the slot live
/// until it goes stale (`share::CREATING_STALE_MS`). Its key is the made file's by then (set right
/// after the name was made), so only opens of that file wait for it; other opens never do.
fn hold_for_request(made_id: *mut u64, slot: share::Creating) {
    let w = slot.to_words();
    // SAFETY: caller contract of `vmm_file_open_local2` (four values).
    unsafe {
        *made_id.add(2) = w[0];
        *made_id.add(3) = w[1];
    }
}

/// Ends the slot `hold_for_request` kept in `made_id[2..4]`, if any (and clears it).
fn end_held(a: &Area, made_id: *mut u64) {
    // SAFETY: caller contract (four values).
    let w = unsafe { [*made_id.add(2), *made_id.add(3)] };
    if let Some(c) = share::Creating::from_words(w) {
        a.creating_end(c);
    }
    // SAFETY: as above.
    unsafe {
        *made_id.add(2) = 0;
        *made_id.add(3) = 0;
    }
}

/// K4.6, after the request path's answer for a name `vmm_file_open_local2` made but did not keep
/// (and on the caller's early returns): ends the creation slot held over that request (kept in
/// `made_id[2..4]`), so other processes' opens of the name, which waited for it, now find the
/// server's open. Nothing when none is held.
///
/// # Safety
/// `made_id` holds four values (or is null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_file_create_done(made_id: *mut u64) {
    // SAFETY: caller contract.
    if made_id.is_null() || unsafe { *made_id.add(2) } == 0 {
        return;
    }
    if let Some(a) = area() {
        end_held(&a, made_id);
    }
}

/// K4.6: set in `*disposition` by `vmm_file_open_local2` (with the mode bits in bits 16-27) when
/// the request path must open a read-only file made here for writing: the file was made
/// owner-writable, and the caller gives it its mode back after the request with
/// `vmm_file_create_restore`. The request takes the disposition's low 16 bits.
pub const DISP_RESTORE_MODE: u32 = 0x8000_0000;

/// K4.6, after the request path for a name made by `vmm_file_open_local2` (or instead of it, when
/// the caller returns early): gives a read-only file made writable for that request its mode again
/// (`disposition` as the call left it, `made_id` its device and inode; nothing without
/// `DISP_RESTORE_MODE`). `fd`: the new handle's descriptor (the server's open of that file, which
/// the name may no longer lead to), or -1, then the file the name leads to now, only when it is
/// still the made one. The server's open made with `O_CREAT` keeps its write access the same way:
/// Unix checks the mode only at open. A process gone before this leaves the file writable.
///
/// # Safety
/// `unix` is NUL-terminated (or null); `made_id` holds two values (or is null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_file_create_restore(
    unix: *const libc::c_char,
    disposition: u32,
    fd: i32,
    made_id: *const u64,
) {
    if made_id.is_null() || disposition & DISP_RESTORE_MODE == 0 {
        return;
    }
    // SAFETY: caller contract.
    let (dev, ino) = unsafe { (*made_id, *made_id.add(1)) };
    chmod_made(unix, fd, dev, ino, (disposition >> 16) & 0o7777);
}

/// Sets `mode` on the file made by a K4.6 creation (`dev`, `ino`): through `fd` when it is that
/// file, else through the name `unix` opened without following a final link, when it still leads
/// to that file. False when neither does (nothing changed).
fn chmod_made(unix: *const libc::c_char, fd: i32, dev: u64, ino: u64, mode: u32) -> bool {
    let same = |fd: i32| {
        // SAFETY: fstat into a zeroed buffer.
        let mut st: libc::stat = unsafe { core::mem::zeroed() };
        // SAFETY: `st` is a live local stat buffer.
        let ok = unsafe { libc::fstat(fd, &mut st) } == 0;
        ok && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_dev as u32 as u64 == dev
            && st.st_ino == ino
    };
    // SAFETY: plain libc call on a descriptor checked to be the made file.
    let set = |fd: i32| unsafe { libc::fchmod(fd, mode as libc::mode_t) } == 0;
    if fd >= 0 && same(fd) {
        return set(fd);
    }
    if unix.is_null() {
        return false;
    }
    // SAFETY: NUL-terminated path from the caller; O_NONBLOCK: never waits on a FIFO put there.
    let nfd = unsafe {
        libc::open(
            unix,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if nfd < 0 {
        return false;
    }
    let ok = same(nfd) && set(nfd);
    // SAFETY: our own descriptor.
    unsafe { libc::close(nfd) };
    ok
}

/// The bits of the server table's sequence a prediction keeps.
const SEQ_MASK: u64 = (1 << 21) - 1;

/// Verify mode, before the request: what a local open would do. `pred[0]` = 1 when it would have
/// opened, else 0. Layout: pred[0] = ok, pred[1] = the server table's sequence (21 bits) << 43 |
/// sharing << 40 | type << 32 | granted access, pred[2] = device, pred[3] = inode.
///
/// # Safety
/// As [`vmm_file_open_local`]; `pred` points to 4 writable words.
#[unsafe(no_mangle)]
#[allow(
    clippy::too_many_arguments,
    reason = "the open's inputs as the C caller passes them; a struct would only repack them"
)]
pub unsafe extern "C" fn vmm_file_open_predict(
    unix: *const libc::c_char,
    nt_len: u32,
    access: u32,
    sharing: u32,
    disposition: u32,
    options: u32,
    attrs: u32,
    pred: *mut u64,
) {
    // SAFETY: caller contract.
    let p = unsafe { core::slice::from_raw_parts_mut(pred, 4) };
    p.fill(0);
    let f = super::vmm_nt_file_features();
    if f & FILE_LOCAL_OPEN == 0
        || f & FILE_VERIFY == 0
        || unix.is_null()
        || !eligible(access, disposition, options, attrs)
        || cstr_len(unix) > share::UNIX_MAX
        || nt_len as usize > share::NT_MAX
    {
        return;
    }
    let Some(a) = area() else { return };
    let mapped = map_access(access);
    let Some(o) = open_like_server(unix, mapped, options) else {
        return;
    };
    let seq = a.seq();
    let srv = a.srv_get(o.dev, o.ino);
    let pend = a.pend_get(share::pend_key(o.dev, o.ino));
    if let Some(srv) = srv
        && !srv.unlink
        && share::shares(mapped, sharing, srv, pend)
    {
        p[0] = 1;
        p[1] = (seq & SEQ_MASK) << 43
            | ((sharing & 7) as u64) << 40
            | (o.ty as u64) << 32
            | (mapped & !RESERVED_ALL) as u64;
        p[2] = o.dev;
        p[3] = o.ino;
    }
    // SAFETY: our own descriptor.
    unsafe { libc::close(o.fd) };
}

/// Verify mode, after the request: compares the prediction with the server's `status` and new
/// `handle` (its mirror entry and its pushed descriptor `fd`, -1 when none).
///
/// # Safety
/// `pred` points to 4 readable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_file_open_compare(
    pred: *const u64,
    status: u32,
    handle: u32,
    fd: i32,
) {
    // SAFETY: caller contract.
    let p = unsafe { core::slice::from_raw_parts(pred, 4) };
    if p[0] == 0 {
        return;
    }
    const STATUS_SHARING_VIOLATION: u32 = 0xc000_0043;
    let (granted, pty, sharing) = (
        p[1] as u32,
        (p[1] >> 32) as u32 & 0xff,
        (p[1] >> 40) as u32 & 7,
    );
    if status == STATUS_SHARING_VIOLATION
        && let Some(a) = area()
        // the server's table changed since the prediction (an open came or went)
        && a.seq() & SEQ_MASK != p[1] >> 43
        && a.srv_get(p[2], p[3]).is_some_and(|srv| {
            !share::shares(
                granted,
                sharing,
                srv,
                a.pend_get(share::pend_key(p[2], p[3])),
            )
        })
    {
        // an open another process made between the prediction and the request (it is still
        // there): a race the prediction could not see, not a difference
        bump(ctr::VRACED);
        return;
    }
    let mut same = status == 0;
    if same && let Some(e) = obj::live(handle) {
        let want_ty = if pty == FD_TYPE_DIR {
            ty::DIRECTORY
        } else {
            ty::FILE
        };
        same &= e.ty == want_ty && e.access & !crate::obj::layout::ACCESS_RESERVED == granted;
    }
    if same && fd >= 0 {
        // SAFETY: fstat into a zeroed buffer.
        let mut st: libc::stat = unsafe { core::mem::zeroed() };
        // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
        same &= unsafe { libc::fstat(fd, &mut st) } == 0
            && st.st_dev as u32 as u64 == p[2]
            && st.st_ino == p[3];
    }
    if !same {
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
            crate::log::line(format_args!(
                "verify local open: predicted an open (type {}, access {:#x}), the server answered \
                 {status:#x} handle {handle:#x}",
                pty, granted
            ));
        }
    }
    super::vmm_nt_file_count(ctr::VERIFY as u32, same as i32);
}

// ---------------------------------------------------------------- renames and links

/// The current path of `fd` (F_GETPATH) into `buf`; its length.
#[cfg(target_os = "macos")]
fn fd_path(fd: i32, buf: &mut [u8; libc::PATH_MAX as usize]) -> Option<usize> {
    // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes into the buffer.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0)?;
    (n > 0 && buf[0] == b'/').then_some(n)
}

/// The Linux test host (crate::host): `/proc/self/fd/<fd>`'s link, NUL-terminated as F_GETPATH
/// leaves it (a deleted file's " (deleted)" suffix makes a path the caller's checks refuse).
#[cfg(target_os = "linux")]
fn fd_path(fd: i32, buf: &mut [u8; libc::PATH_MAX as usize]) -> Option<usize> {
    let mut link = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0";
    let mut digits = [0u8; 10];
    let (mut v, mut k) = (u32::try_from(fd).ok()?, 0);
    loop {
        digits[k] = b'0' + (v % 10) as u8;
        k += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for (i, d) in digits[..k].iter().rev().enumerate() {
        link[14 + i] = *d;
    }
    // SAFETY: a NUL-terminated link path; readlink writes at most len - 1 bytes into `buf`.
    let n = unsafe { libc::readlink(link.as_ptr().cast(), buf.as_mut_ptr().cast(), buf.len() - 1) };
    let n = usize::try_from(n).ok()?;
    buf[n] = 0;
    (n > 0 && buf[0] == b'/' && !buf[..n].ends_with(b" (deleted)")).then_some(n)
}

/// `rename` that fails with EEXIST when `to` exists (Darwin's `renamex_np(RENAME_EXCL)`).
///
/// # Safety
/// `from` and `to` are NUL-terminated paths.
unsafe fn rename_excl(from: *const libc::c_char, to: *const libc::c_char) -> bool {
    // SAFETY: caller contract.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::renamex_np(from, to, libc::RENAME_EXCL) };
    // SAFETY: caller contract.
    #[cfg(target_os = "linux")]
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from,
            libc::AT_FDCWD,
            to,
            libc::RENAME_NOREPLACE,
        )
    };
    r == 0
}

fn is_executable(name: &[u8]) -> bool {
    name.len() >= 4 && {
        let ext = &name[name.len() - 4..];
        ext.eq_ignore_ascii_case(b".exe") || ext.eq_ignore_ascii_case(b".com")
    }
}

/// The source of a local rename or link: `handle`'s descriptor and its current path (None: the
/// request path).
fn rename_source(
    handle: u32,
    link: bool,
) -> Option<(i32, [u8; libc::PATH_MAX as usize], usize, libc::stat)> {
    let e = obj::live(handle)?;
    // a handle whose close may be queued: not one whose close deletes a file
    if !(e.ty == ty::FILE || e.ty == ty::DIRECTORY) || e.flags & crate::obj::layout::F_DEFER == 0 {
        return None;
    }
    let mut fd = -1;
    let mut fty = 0;
    // SAFETY: out pointers to locals.
    if unsafe {
        obj::vmm_nt_fd_get(
            handle,
            &mut fd,
            &mut fty,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    } != 0
        || fd < 0
    {
        return None;
    }
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    let dir = st.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let reg = st.st_mode & libc::S_IFMT == libc::S_IFREG;
    // a file with several names: the server's name of it is not certain
    if !(dir || reg && st.st_nlink == 1)
        || (link && dir)
        || !local_disk(fd, st.st_dev as u32 as u64)
    {
        return None;
    }
    let mut buf = [0u8; libc::PATH_MAX as usize];
    let n = fd_path(fd, &mut buf)?;
    if buf[n - 1] == b'?' || n > share::UNIX_MAX {
        return None;
    }
    Some((fd, buf, n, st))
}

/// `FileRenameInformation` (`link` 0) or `FileLinkInformation` (`link` 1) of `handle` to `unix`
/// (NUL-terminated; ntdll found no file of that name) by the NT name `nt`. 1: done (the result is
/// STATUS_SUCCESS), 0: take the request path (nothing changed).
///
/// # Safety
/// `unix` is NUL-terminated, `nt` points to `nt_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_file_rename_local(
    handle: u32,
    unix: *const libc::c_char,
    nt: *const u8,
    nt_len: u32,
    link: i32,
) -> i32 {
    let f = super::vmm_nt_file_features();
    if f & FILE_LOCAL_LINK == 0 || f & FILE_VERIFY != 0 || unix.is_null() || nt.is_null() {
        return 0;
    }
    let ulen = cstr_len(unix);
    // SAFETY: caller contract.
    let (ub, nb) = unsafe {
        (
            core::slice::from_raw_parts(unix.cast::<u8>(), ulen),
            core::slice::from_raw_parts(nt, nt_len as usize),
        )
    };
    if ub.first() != Some(&b'/')
        || ub.last() == Some(&b'?')
        || ulen > share::UNIX_MAX
        || nb.len() > share::NT_MAX
        || !nb.len().is_multiple_of(2)
    {
        bump(ctr::RENAME_SERVER);
        return 0;
    }
    let Some((fd, src, n, st)) = rename_source(handle, link != 0) else {
        bump(ctr::RENAME_SERVER);
        return 0;
    };
    if &src[..n] == ub {
        bump(ctr::RENAME_SERVER);
        return 0;
    }
    let mut srcz = src;
    srcz[n] = 0;
    if link != 0 {
        // nothing of the server's changes: the new name is another link of the same inode
        // SAFETY: NUL-terminated paths.
        if unsafe { libc::link(srcz.as_ptr().cast(), unix) } != 0 {
            bump(ctr::RENAME_SERVER);
            return 0;
        }
        bump(ctr::LINK_LOCAL);
        return 1;
    }
    let (Some(a), Some((ring, region))) = (area(), views::client_ring()) else {
        bump(ctr::RENAME_SERVER);
        return 0;
    };
    let _guard = crate::sig::Blocked::new();
    let Some(slot) = a.name_put(region, ub, nb) else {
        bump(ctr::RENAME_SERVER);
        return 0;
    };
    let rec = views::Rec {
        op: views::OP_RENAMED,
        mapping: handle,
        pad: [0, 0, 0, 0, slot as u32, 0, 0],
        ..Default::default()
    };
    // the rename and its record under the queue's lock: the record always follows a rename
    let done = views::push_rec_with(ring, region, &rec, || {
        // SAFETY: NUL-terminated paths.
        unsafe { rename_excl(srcz.as_ptr().cast(), unix) }
    });
    if !done {
        a.name_free(region, slot);
        bump(ctr::RENAME_SERVER);
        return 0;
    }
    // the server sets the executable bits from the new name's extension
    if is_executable(&src[..n]) != is_executable(ub) {
        let mut mode = st.st_mode;
        if is_executable(ub) {
            mode |= (mode & 0o444) >> 2;
        } else {
            mode &= !0o111;
        }
        // SAFETY: plain libc call on the handle's descriptor.
        unsafe { libc::fchmod(fd, mode) };
    }
    bump(ctr::RENAME_LOCAL);
    1
}

/// Verify mode: 1 when a local rename or link would have been done (the caller compares the
/// server's status with success).
///
/// # Safety
/// `unix` is NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_file_rename_predict(
    handle: u32,
    unix: *const libc::c_char,
    link: i32,
) -> i32 {
    let f = super::vmm_nt_file_features();
    if f & FILE_LOCAL_LINK == 0 || f & FILE_VERIFY == 0 || unix.is_null() {
        return 0;
    }
    let ulen = cstr_len(unix);
    // SAFETY: caller contract.
    let ub = unsafe { core::slice::from_raw_parts(unix.cast::<u8>(), ulen) };
    if ub.first() != Some(&b'/') || ub.last() == Some(&b'?') {
        return 0;
    }
    match rename_source(handle, link != 0) {
        Some((_, src, n, _)) if &src[..n] != ub => {
            // the target must not exist
            // SAFETY: libc::stat is plain C data; all-zero is a valid value.
            let mut st: libc::stat = unsafe { core::mem::zeroed() };
            // SAFETY: NUL-terminated path.
            (unsafe { libc::lstat(unix, &mut st) } != 0) as i32
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------- server side

static SERVER: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

pub(super) fn server_area() -> Option<Area> {
    let p = SERVER.load(Ordering::Acquire);
    (!p.is_null()).then_some(Area { base: p })
}

pub(super) fn attach_server(p: *mut u8) {
    SERVER.store(p, Ordering::Release);
}

/// wineserver: 1 when the files area is in use (processes may open and rename files themselves).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_active() -> i32 {
    server_area().is_some() as i32
}

/// wineserver: a request handler starts (`enter` 1, before the queues are drained) or returned
/// (0); the doorbell's drain starts (2) or ended (3): K4.6's request epoch does not count drains.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_epoch(enter: i32) {
    if let Some(a) = server_area() {
        match enter {
            0 => a.epoch_leave_req(),
            2 => a.epoch_enter(),
            3 => a.epoch_leave(),
            _ => a.epoch_enter_req(),
        }
    }
}

/// wineserver: the summary of inode `(dev, ino)` changed: `access` the union of its opens'
/// access, `share` the intersection of the share modes of those taking part, `open` whether it
/// has any, `unlink` whether a delete is pending.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_inode(
    dev: u64,
    ino: u64,
    access: u32,
    share: u32,
    open: i32,
    unlink: i32,
) {
    if let Some(a) = server_area() {
        let s = Srv {
            access,
            share,
            open: open != 0,
            unlink: unlink != 0,
        };
        a.srv_set(
            dev & 0xffff_ffff,
            ino,
            if open != 0 || unlink != 0 {
                s.pack()
            } else {
                0
            },
        );
    }
}

/// wineserver: the outcome of an op 6 record (`share::outcome::*`), for its process (by name slot
/// and descriptor `tag`). Recorded before the inode's summary counts the open.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_open_result(region: i32, slot: u32, tag: u32, outcome: u32) {
    if let Some(a) = server_area()
        && region >= 0
    {
        a.result_set(region as usize, slot as usize, tag, outcome);
    }
}

/// wineserver: an op 6 record was applied (`outcome`: `share::outcome::*`, 0 when recorded with
/// `vmm_files_open_result` or its process is gone): its pending counts are taken back, its
/// outcome recorded for the process (by name slot and descriptor `tag`) and its name slot freed.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_open_done(
    region: i32,
    slot: u32,
    pend: u32,
    contrib: u64,
    tag: u32,
    outcome: u32,
) {
    if let Some(a) = server_area() {
        if pend != 0 {
            a.pend_sub(pend as usize - 1, contrib);
        }
        if region >= 0 {
            if outcome != 0 {
                a.result_set(region as usize, slot as usize, tag, outcome);
            }
            a.name_free(region as usize, slot as usize);
        }
    }
}

/// wineserver: the names of an op 6 or 7 record (slot `slot` of `region`) into `unix` (1025 bytes,
/// NUL-terminated) and `nt` (`NT_MAX` bytes). 0 when the slot is invalid.
///
/// # Safety
/// The buffers have the sizes above, the lengths are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_files_names(
    region: i32,
    slot: u32,
    unix: *mut u8,
    nt: *mut u8,
    unix_len: *mut u32,
    nt_len: *mut u32,
) -> i32 {
    let Some(a) = server_area() else { return 0 };
    if region < 0 {
        return 0;
    }
    // SAFETY: caller contract on the buffer sizes.
    let (u, n) = unsafe {
        (
            &mut *(unix as *mut [u8; share::UNIX_MAX + 1]),
            &mut *(nt as *mut [u8; share::NT_MAX]),
        )
    };
    match a.name_get(region as usize, slot as usize, u, n) {
        Some((ul, nl)) => {
            // SAFETY: caller contract.
            unsafe {
                *unix_len = ul as u32;
                *nt_len = nl as u32;
            }
            1
        }
        None => 0,
    }
}

/// wineserver: frees name slot `slot` of `region`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_name_free(region: i32, slot: u32) {
    if let Some(a) = server_area()
        && region >= 0
    {
        a.name_free(region as usize, slot as usize);
    }
}

/// wineserver: counts an event of applying records (`share::stat::*`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_files_note(what: u32) {
    if let Some(a) = server_area() {
        a.stat_add(what as usize);
    }
}

/// wineserver: K5.6a's data section record was applied (or dropped): its pending mapping (the
/// record's `start`: the pending entry + 1, 0 when none) goes back.
pub fn server_data_map_done(start: u64) {
    if let Some(a) = server_area()
        && (1..=share::PEND_N as u64).contains(&start)
    {
        a.pend_sub(start as usize - 1, Pend::map_contrib());
    }
}

/// A record the server drops with its process: its pending counts and name slot go back.
pub(super) fn record_dropped(region: usize, rec: &views::Rec) {
    let Some(a) = server_area() else { return };
    match rec.op {
        views::OP_FOPEN => {
            let pend = (rec.start >> 32) as u32;
            if pend != 0 {
                a.pend_sub(pend as usize - 1, rec.base);
            }
            a.name_free(region, rec.pad[4] as usize);
            a.stat_add(share::stat::DROPPED);
        }
        views::OP_RENAMED => a.name_free(region, rec.pad[4] as usize),
        _ => {}
    }
}

pub(super) fn region_gone(region: usize) {
    if let Some(a) = server_area() {
        a.region_reset(region);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_mapping_stops_an_overwrite() {
        // K5.6 review F1: a data section made in another process whose record the server has
        // not applied (its mapping access not in the summary yet) holds the file like a mapping
        let mut p = Pend::default();
        assert!(unmappable(Srv::NONE, p));
        p.n[share::MAP] = 1;
        assert!(!unmappable(Srv::NONE, p));
        let mapped = Srv {
            access: share::MAPPING_ACCESS,
            share: 7,
            open: true,
            unlink: false,
        };
        assert!(!unmappable(mapped, Pend::default()));
    }

    #[test]
    fn generic_access_maps_as_the_servers_file_type() {
        assert_eq!(map_access(0x8000_0000), 0x0012_0089);
        assert_eq!(map_access(0x8010_0000), 0x0012_0089 | 0x0010_0000);
        assert_eq!(map_access(0xc000_0000), 0x0012_019f);
        assert_eq!(map_access(0x1000_0000), 0x001f_01ff);
        assert_eq!(map_access(0x0011_0080), 0x0011_0080);
    }

    #[test]
    fn open_modes_follow_open_fd() {
        assert_eq!(open_mode(0x0012_0089, 0), libc::O_RDONLY);
        assert_eq!(open_mode(0x0012_019f, 0), libc::O_RDWR);
        assert_eq!(open_mode(0x2, 0), libc::O_WRONLY);
        assert_eq!(open_mode(0x0012_019f, FILE_DIRECTORY_FILE), libc::O_RDONLY);
        // write attributes alone opens for writing, as the server does
        assert_eq!(open_mode(0x100, 0), libc::O_WRONLY);
        assert_eq!(open_mode(0x0011_0080, 0), libc::O_RDONLY);
    }

    #[test]
    fn eligible_opens() {
        // git's reads, attribute-only directory opens, MoveFileEx's delete open
        assert!(eligible(0x8010_0000, FILE_OPEN, 0x60, 0x40));
        assert!(eligible(0x0010_0081, FILE_OPEN, 0x4020, 0x40));
        assert!(eligible(0x0011_0080, FILE_OPEN, 0x0020_4020, 0x40));
        assert!(eligible(0xc010_0080, FILE_OPEN_IF, 0x60, 0x42));
        // creations, delete-on-close, maximum allowed, no access, other attributes
        assert!(!eligible(0xc010_0080, 2, 0x60, 0x40));
        assert!(!eligible(0x0011_0000, FILE_OPEN, 0x1040, 0x40));
        assert!(!eligible(MAXIMUM_ALLOWED, FILE_OPEN, 0, 0x40));
        assert!(!eligible(0, FILE_OPEN, 0, 0x40));
        assert!(!eligible(0x8000_0000, FILE_OPEN, 0, 0x40 | 0x80));
    }

    #[test]
    fn eligible_creations() {
        // 7-Zip's CREATE_ALWAYS, git's temporary objects, CreateDirectoryW, an OPEN_ALWAYS log
        assert!(create_eligible(0xc011_0080, FILE_OVERWRITE_IF, 0x60, 0x40));
        assert!(create_eligible(0xc012_019f, FILE_CREATE, 0x60, 0x40));
        assert!(create_eligible(0x0010_0001, FILE_CREATE, 0x21, 0x40));
        assert!(create_eligible(0x4000_0000, FILE_OPEN_IF, 0x60, 0x42));
        assert!(create_eligible(0x4000_0000, FILE_SUPERSEDE, 0x60, 0x40));
        // opens, overwrites of an existing name, a truncating directory, delete-on-close,
        // maximum allowed, a directory that must not be one, other attributes
        assert!(!create_eligible(0x8000_0000, FILE_OPEN, 0x60, 0x40));
        assert!(!create_eligible(0x4000_0000, 4, 0x60, 0x40));
        assert!(!create_eligible(0x0010_0001, FILE_OVERWRITE_IF, 0x21, 0x40));
        assert!(!create_eligible(0x0010_0001, FILE_SUPERSEDE, 0x21, 0x40));
        assert!(!create_eligible(0xc011_0080, FILE_CREATE, 0x1060, 0x40));
        assert!(!create_eligible(MAXIMUM_ALLOWED, FILE_CREATE, 0x60, 0x40));
        assert!(!create_eligible(0x0010_0001, FILE_CREATE, 0x61, 0x40));
        assert!(!create_eligible(
            0xc011_0080,
            FILE_CREATE,
            0x60,
            0x40 | 0x100
        ));
    }

    #[test]
    fn eligible_overwrites() {
        // CREATE_ALWAYS / TRUNCATE_EXISTING of a file, FILE_SUPERSEDE
        assert!(overwrite_eligible(
            0xc011_0080,
            FILE_OVERWRITE_IF,
            0x60,
            0x40
        ));
        assert!(overwrite_eligible(0x4000_0000, FILE_OVERWRITE, 0x60, 0x40));
        assert!(overwrite_eligible(0x4000_0000, FILE_SUPERSEDE, 0x60, 0x40));
        // creations and opens, directories, delete-on-close, maximum allowed, other attributes
        assert!(!overwrite_eligible(0x4000_0000, FILE_CREATE, 0x60, 0x40));
        assert!(!overwrite_eligible(0x4000_0000, FILE_OPEN_IF, 0x60, 0x40));
        assert!(!overwrite_eligible(
            0x4000_0000,
            FILE_OVERWRITE_IF,
            0x21,
            0x40
        ));
        assert!(!overwrite_eligible(
            0x4001_0000,
            FILE_OVERWRITE_IF,
            0x1060,
            0x40
        ));
        assert!(!overwrite_eligible(
            MAXIMUM_ALLOWED,
            FILE_OVERWRITE,
            0x60,
            0x40
        ));
        assert!(!overwrite_eligible(
            0x4000_0000,
            FILE_OVERWRITE,
            0x60,
            0x40 | 0x100
        ));
        // TRUNCATE_EXISTING asks for the attributes write as the server does
        assert_eq!(create_access(0x4000_0000, FILE_OVERWRITE), 0x4000_0100);
    }

    #[test]
    fn overwrites_only_files_no_handle_could_map() {
        let none = Srv::NONE;
        assert!(unmappable(none, Pend::default()));
        // a writer that does not read cannot map; a reader, an executor or a mapping could
        let writer = Srv {
            access: share::WRITE_ACCESS,
            share: 7,
            open: true,
            unlink: false,
        };
        assert!(unmappable(writer, Pend::default()));
        for access in [
            1,
            0x20,
            share::MAPPING_ACCESS,
            share::MAPPING_IMAGE,
            share::MAPPING_WRITE,
        ] {
            assert!(!unmappable(Srv { access, ..writer }, Pend::default()));
        }
        // a pending open with read access
        let reader = Pend::unpack(Pend::contrib(1, 7));
        assert!(!unmappable(none, reader));
        assert!(unmappable(none, Pend::unpack(Pend::contrib(2, 7))));
    }

    #[test]
    fn creation_access_and_mode() {
        // the server's create_file: FILE_OVERWRITE_IF adds the attributes write
        assert_eq!(create_access(0x4000_0000, FILE_OVERWRITE_IF), 0x4000_0100);
        assert_eq!(create_access(0x4000_0000, FILE_CREATE), 0x4000_0000);
        assert_eq!(create_access(0x4000_0000, FILE_SUPERSEDE), 0x4000_0000);
        assert_eq!(open_mode(map_access(0x4000_0000), 0x60), libc::O_WRONLY);
        assert_eq!(open_mode(map_access(0x0010_0001), 0x21), libc::O_RDONLY);
        // mode bits before the umask
        assert_eq!(create_mode(false, 0, b"/p/a.txt"), 0o666);
        assert_eq!(create_mode(false, 1, b"/p/a.txt"), 0o444);
        assert_eq!(create_mode(false, 0x20, b"/p/setup.EXE"), 0o777);
        assert_eq!(create_mode(false, 1, b"/p/x.com"), 0o555);
        assert_eq!(create_mode(true, 0, b"/p/d"), 0o777);
        assert_eq!(create_mode(true, 1, b"/p/d"), 0o555);
        assert_eq!(create_mode(false, 0, b"/p/exe"), 0o666);
        // the review's CopyFile of a read-only source: a read-only file opened for writing is
        // the server's (its fallback could not open the made file again); for reading it is not
        let w = map_access(0x4000_0000);
        let r = map_access(0x8000_0000);
        assert!(!create_reopenable(
            w,
            0x60,
            create_mode(false, 1, b"/p/a"),
            0o022
        ));
        assert!(create_reopenable(
            r,
            0x60,
            create_mode(false, 1, b"/p/a"),
            0o022
        ));
        assert!(create_reopenable(
            w,
            0x60,
            create_mode(false, 0, b"/p/a"),
            0o022
        ));
        assert!(!create_reopenable(
            w,
            0x60,
            create_mode(false, 0, b"/p/a"),
            0o222
        ));
        assert!(create_reopenable(
            w,
            0x21,
            create_mode(true, 1, b"/p/d"),
            0o022
        ));
        // the parent of a new name: a local disk (this test's temporary directory), or refused
        let dir = std::env::temp_dir();
        let mut name = dir.as_os_str().as_encoded_bytes().to_vec();
        while name.last() == Some(&b'/') {
            name.pop();
        }
        name.extend_from_slice(b"/k46-not-made.txt");
        assert!(parent_local_disk(&name));
        assert!(parent_local_disk(b"/k46-not-made.txt"));
        assert!(!parent_local_disk(b"/nonexistent-k46-dir/x.txt"));
        assert!(
            !parent_local_disk(b"/dev/x.txt"),
            "devfs is not a local disk"
        );
    }

    /// INST1 piece B: a note for exactly the parent, of a device already known to be a local disk,
    /// answers without the `stat`; any other note leaves the answer to `parent_local_disk`.
    /// M3: a disk found local across a volume change does not stay in the table (its
    /// number may already be another volume's); a finding after the change does.
    #[test]
    fn a_disk_found_across_a_volume_change_is_not_kept() {
        use super::super::inst::volwatch;
        let _s = super::super::inst::set_features_for_tests(0);
        // SAFETY: plain data, zeroed.
        let mut sf: libc::statfs = unsafe { core::mem::zeroed() };
        #[cfg(target_os = "linux")]
        {
            sf.f_type = 0xef53 as _;
        }
        #[cfg(target_os = "macos")]
        for (d, s) in sf.f_fstypename.iter_mut().zip(b"apfs") {
            *d = *s as libc::c_char;
        }
        let dev = 0x0300_0007;
        let g = volwatch::generation();
        volwatch::volumes_changed();
        assert!(local_fs(&sf, dev, g), "this call's answer stands");
        assert!(!known_local(dev));
        assert!(local_fs(&sf, dev, volwatch::generation()));
        assert!(known_local(dev));
        volwatch::volumes_changed();
        assert!(!known_local(dev));
    }

    #[test]
    fn a_noted_parent_on_a_known_disk_needs_no_stat() {
        use super::super::inst::{self, INST_COUNT, INST_PARENT};
        use std::os::unix::fs::MetadataExt;
        let note = |dir: &[u8], dev: u64| {
            // SAFETY: a live slice and its own length.
            unsafe { inst::vmm_inst_parent(dir.as_ptr().cast(), dir.len() as u32, dev) }
        };
        // held throughout: a test that clears the table of local disks (volumes_changed) waits
        let _s = inst::set_features_for_tests(0);
        let tmp = std::env::temp_dir();
        let mut dir = tmp.as_os_str().as_encoded_bytes().to_vec();
        while dir.last() == Some(&b'/') {
            dir.pop();
        }
        let mut name = dir.clone();
        name.extend_from_slice(b"/inst1-not-made.txt");
        let dev = std::fs::metadata(&tmp).unwrap().dev();
        // the temporary directory's disk becomes known (as the first creation there makes it);
        // a host whose temporary directory is not a local disk (tmpfs) cannot run this test
        if !parent_local_disk(&name) {
            eprintln!("skipped: {} is not on a local disk", tmp.display());
            return;
        }
        assert!(
            DEVS.iter()
                .any(|d| d.load(Ordering::Relaxed) == (dev as u32 as u64) + 1)
        );
        let missing = b"/nonexistent-inst1-dir/x.txt";
        assert!(!parent_local_disk(missing));
        {
            // the piece off: the note is ignored (the missing directory shows that stat decided)
            inst::reset_features_for_tests(INST_COUNT);
            note(b"/nonexistent-inst1-dir", dev);
            assert!(!parent_local(missing, noted_parent(missing)));
            assert!(parent_local(&name, noted_parent(&name)));
            assert_eq!(inst::counter(inst::ctr::PARENT_DEV), 0);
            assert_eq!(inst::counter(inst::ctr::PARENT_MISS), 0);
        }
        inst::reset_features_for_tests(INST_COUNT | INST_PARENT);
        note(&dir, dev);
        assert!(parent_local(&name, noted_parent(&name)));
        assert_eq!(inst::counter(inst::ctr::PARENT_DEV), 1);
        // the note answered, not a stat: a directory that does not exist, noted with that device
        note(b"/nonexistent-inst1-dir", dev);
        assert!(parent_local(missing, noted_parent(missing)));
        assert_eq!(inst::counter(inst::ctr::PARENT_DEV), 2);
        // taken once: the same name again goes to the stat
        assert!(!parent_local(missing, noted_parent(missing)));
        assert_eq!(inst::counter(inst::ctr::PARENT_DEV), 2);
        let miss = inst::counter(inst::ctr::PARENT_MISS);
        assert!(miss >= 1);
        // a device that is not known to be local: the stat decides, with parent_local_disk's answer
        let foreign = 0x7fff_fff1;
        assert!(
            !DEVS
                .iter()
                .any(|d| d.load(Ordering::Relaxed) == foreign + 1)
        );
        note(&dir, foreign);
        assert_eq!(
            parent_local(&name, noted_parent(&name)),
            parent_local_disk(&name)
        );
        note(b"/nonexistent-inst1-dir", foreign);
        assert_eq!(
            parent_local(missing, noted_parent(missing)),
            parent_local_disk(missing)
        );
        assert!(inst::counter(inst::ctr::PARENT_MISS) >= miss + 2);
        // a note for another directory: the same
        note(b"/nonexistent-inst1-dir", dev);
        assert!(parent_local(&name, noted_parent(&name)));
        assert!(inst::counter(inst::ctr::PARENT_MISS) >= miss + 3);
        assert_eq!(inst::counter(inst::ctr::PARENT_DEV), 2);
        // L5: a creation that ends before its parent check still takes the note, so no
        // later creation finds it (here it ends at once: no NT name)
        note(&dir, dev);
        let c = std::ffi::CString::new(name.clone()).unwrap();
        let mut disp = FILE_CREATE;
        let (mut made, mut h, mut fd, mut ty, mut granted) = (0u64, 0u32, -1i32, 0u32, 0u32);
        // SAFETY: a NUL-terminated name, a null NT name (refused before it is read), live outs.
        let r = unsafe {
            vmm_file_open_local2(
                c.as_ptr(),
                core::ptr::null(),
                0,
                0x0012_0116,
                0,
                &mut disp,
                0,
                0,
                0,
                &mut made,
                &mut h,
                &mut fd,
                &mut ty,
                &mut granted,
            )
        };
        assert_eq!(r, 0);
        assert_eq!(inst::parent_note(&name), None);
        // and a lookup that opens (FILE_OPEN) never takes another creation's note
        note(&dir, dev);
        let mut disp = FILE_OPEN;
        let nt: Vec<u8> = "\\??\\Z:\\nonexistent-inst1-dir\\x.txt"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        // SAFETY: as above, with an NT name of the given length.
        unsafe {
            vmm_file_open_local2(
                c.as_ptr(),
                nt.as_ptr(),
                nt.len() as u32,
                0x0012_0089,
                0,
                &mut disp,
                0,
                0,
                0,
                &mut made,
                &mut h,
                &mut fd,
                &mut ty,
                &mut granted,
            )
        };
        assert_eq!(inst::parent_note(&name), Some(dev as u32 as u64));
    }

    #[test]
    fn the_mode_goes_back_only_onto_the_made_file() {
        use std::os::unix::fs::PermissionsExt;
        let made = std::env::temp_dir().join(format!("vmmnt-made-{}", std::process::id()));
        let other = std::env::temp_dir().join(format!("vmmnt-other-{}", std::process::id()));
        let _ = std::fs::remove_file(&made);
        let _ = std::fs::remove_file(&other);
        std::fs::write(&made, b"m").unwrap();
        let c = std::ffi::CString::new(made.to_str().unwrap()).unwrap();
        let o = open_like_server(c.as_ptr(), 0x0012_0089, 0).unwrap();
        let mode = |p: &std::path::Path| {
            std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
        };
        assert!(chmod_made(c.as_ptr(), -1, o.dev, o.ino, 0o444));
        assert_eq!(mode(&made), 0o444);
        let id = [o.dev, o.ino];
        // SAFETY: a NUL-terminated name and two values.
        unsafe {
            vmm_file_create_restore(
                c.as_ptr(),
                DISP_RESTORE_MODE | (0o640 << 16),
                o.fd,
                id.as_ptr(),
            )
        };
        assert_eq!(mode(&made), 0o640);
        // nothing without the flag
        // SAFETY: as above.
        unsafe { vmm_file_create_restore(c.as_ptr(), 0o444 << 16, -1, id.as_ptr()) };
        assert_eq!(mode(&made), 0o640);
        // renamed over: the name leads to another file, left alone; the descriptor still works
        std::fs::rename(&made, &other).unwrap();
        std::fs::write(&made, b"new").unwrap();
        let fresh = mode(&made);
        assert!(!chmod_made(c.as_ptr(), -1, o.dev, o.ino, 0o444));
        assert_eq!(mode(&made), fresh);
        assert!(chmod_made(c.as_ptr(), o.fd, o.dev, o.ino, 0o444));
        assert_eq!(mode(&other), 0o444);
        // a symbolic link to the made file is never followed
        std::fs::remove_file(&made).unwrap();
        std::os::unix::fs::symlink(&other, &made).unwrap();
        assert!(!chmod_made(c.as_ptr(), -1, o.dev, o.ino, 0o600));
        assert_eq!(mode(&other), 0o444);
        // SAFETY: our own descriptor.
        unsafe { libc::close(o.fd) };
        let _ = std::fs::remove_file(&made);
        let _ = std::fs::remove_file(&other);
    }

    #[test]
    fn a_made_name_not_kept_stays_in_flight_until_the_request_answered() {
        // the slot of a creation that falls back (H2) is held over the request path,
        // so an opener elsewhere waits instead of opening the new name before the server has
        // the creator's open (fileshare "create: racing open opened" under load)
        let mut v = std::vec![0u64; share::SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        let now = share::now_ms();
        let mut made = [5u64, 77, 0, 0];
        let slot = a.creating_begin(1, now).unwrap();
        hold_for_request(made.as_mut_ptr(), slot);
        assert!(!a.creations_settled(now), "held over the request");
        assert!(
            !creations_settled(&a, Deadline::after_ms(2), now, 0),
            "an opener waits"
        );
        end_held(&a, made.as_mut_ptr());
        assert!(a.creations_settled(now), "ended after the answer");
        assert_eq!(
            made,
            [5, 77, 0, 0],
            "the made file's id stays, the slot words clear"
        );
        end_held(&a, made.as_mut_ptr()); // nothing held: nothing to end
        // forged words end nothing (an index past the slots, or a value the slot does not hold)
        let live = a.creating_begin(1, now).unwrap();
        for w in [[u64::MAX, 1], [live.to_words()[0], 12345]] {
            let mut m = [0, 0, w[0], w[1]];
            end_held(&a, m.as_mut_ptr());
            assert!(!a.creations_settled(now));
        }
        a.creating_end(live);
        const {
            assert!(
                SETTLE_MS > share::CREATING_STALE_MS,
                "openers outwait a live slot"
            )
        };
    }

    #[test]
    fn overwrite_checks_readers_right_before_the_truncate() {
        let mut v = std::vec![0u64; share::SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        let o = Opened {
            fd: -1,
            ty: FD_TYPE_FILE,
            dev: 5,
            ino: 77,
        };
        let key = share::pend_key(5, 77);
        let reg = Reg {
            index: 1100,
            hgen: 3,
            h: 1101 << 2,
            before: Pend::default(),
            slot: 4,
            tag: 99,
        };
        let w = map_access(0x4000_0000);
        let rw = map_access(0xc000_0000);
        let all = 7;
        // a writer that does not read: no other open, kept
        assert!(overwrite_unmappable(&a, 7, &reg, &o, w, all));
        // a reader that opened after the first check (its pending add) is seen now
        let (other, _) = a.pend_add(key, Pend::contrib(1, all)).unwrap();
        assert!(!overwrite_unmappable(&a, 7, &reg, &o, w, all));
        a.pend_sub(other, Pend::contrib(1, all));
        // a reading overwrite: its own pending reader is not counted while its record is queued
        let (mine, _) = a.pend_add(key, Pend::contrib(rw, all)).unwrap();
        assert!(overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        let (other, _) = a.pend_add(key, Pend::contrib(1, all)).unwrap();
        assert!(!overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        a.pend_sub(other, Pend::contrib(1, all));
        // applied: its counts are gone, the outcome recorded; a reader then counts in full
        a.pend_sub(mine, Pend::contrib(rw, all));
        a.result_set(7, 4, 99, share::outcome::CLEAN);
        assert!(overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        let (other, _) = a.pend_add(key, Pend::contrib(1, all)).unwrap();
        assert!(!overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        a.pend_sub(other, Pend::contrib(1, all));
        // a mapping in the summary always stops it; the summary's read bits only for a writer
        let mut srv = Srv {
            access: share::MAPPING_ACCESS,
            share: 7,
            open: true,
            unlink: false,
        };
        a.srv_set(5, 77, srv.pack());
        assert!(!overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        srv.access = share::READ_ACCESS;
        a.srv_set(5, 77, srv.pack());
        assert!(overwrite_unmappable(&a, 7, &reg, &o, rw, all));
        assert!(!overwrite_unmappable(&a, 7, &reg, &o, w, all));
    }

    #[test]
    fn verdicts_after_the_fence() {
        let mut v = std::vec![0u64; share::SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        let file = std::env::temp_dir().join(format!("vmmnt-judge-{}", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let c = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        let o = open_like_server(c.as_ptr(), 0x0012_0089, 0).unwrap();
        let reg = Reg {
            index: 1100,
            hgen: 3,
            h: 1101 << 2,
            before: Pend::default(),
            slot: 4,
            tag: 99,
        };
        let read = map_access(0x8000_0000);
        // the server's own check passed: kept even though its summary now counts this open
        // (a writer sharing read only would conflict with itself)
        let me = Srv {
            access: 0x0012_019f,
            share: share::SHARE_READ,
            open: true,
            unlink: false,
        };
        a.result_set(7, 4, 99, share::outcome::CLEAN);
        assert_eq!(
            reg.judge(&a, 7, &o, 0x0012_019f, 1, Some(me)),
            Verdict::Keep
        );
        a.result_set(7, 4, 99, share::outcome::FORCED);
        assert_eq!(
            reg.judge(&a, 7, &o, read, 1, Some(Srv::NONE)),
            Verdict::Conflict
        );
        a.result_set(7, 4, 99, share::outcome::FAILED);
        assert_eq!(
            reg.judge(&a, 7, &o, read, 1, Some(Srv::NONE)),
            Verdict::Failed
        );
        // not applied yet (another record's outcome in the slot, the index still reserved is
        // not visible without a mirror here: the outcome of region 8 is used instead)
        let srv_writer = Srv {
            access: 2,
            share: 7,
            open: true,
            unlink: false,
        };
        assert_eq!(
            reg.judge(&a, 8, &o, read, 7, None),
            Verdict::Withdraw,
            "no summary"
        );
        a.result_set(8, 4, 99, share::outcome::CLEAN);
        assert_eq!(
            reg.judge(
                &a,
                8,
                &o,
                read,
                7,
                Some(Srv {
                    unlink: true,
                    ..srv_writer
                })
            ),
            Verdict::Withdraw,
            "a delete pending"
        );
        // a table frozen when full decides nothing
        a.set_broken();
        assert!(a.broken());
        assert_eq!(
            reg.judge(&a, 8, &o, read, 7, Some(srv_writer)),
            Verdict::Withdraw
        );
        // SAFETY: closes the descriptor open_like_server returned to this test.
        unsafe { libc::close(o.fd) };
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn executable_names() {
        assert!(is_executable(b"/a/b.EXE"));
        assert!(is_executable(b"x.com"));
        assert!(!is_executable(b"exe"));
        assert!(!is_executable(b"/a/b.dll"));
    }

    #[test]
    fn opens_like_the_server_and_rejects_what_it_must_decide() {
        let dir = std::env::temp_dir().join(format!("vmmnt-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        std::fs::write(&file, b"x").unwrap();
        let c = |p: &std::path::Path| std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        let o = open_like_server(c(&file).as_ptr(), 0x0012_0089, 0).unwrap();
        assert_eq!(o.ty, FD_TYPE_FILE);
        // SAFETY: closes the descriptor open_like_server returned to this test.
        unsafe { libc::close(o.fd) };
        let d = open_like_server(c(&dir).as_ptr(), 0x0012_0089, FILE_DIRECTORY_FILE).unwrap();
        assert_eq!(d.ty, FD_TYPE_DIR);
        // SAFETY: closes the descriptor open_like_server returned to this test.
        unsafe { libc::close(d.fd) };
        // a directory opened for writing is retried read-only, as the server does
        let w = open_like_server(c(&dir).as_ptr(), 0x0012_019f, 0).unwrap();
        assert_eq!(w.ty, FD_TYPE_DIR);
        // SAFETY: closes the descriptor open_like_server returned to this test.
        unsafe { libc::close(w.fd) };
        assert!(open_like_server(c(&file).as_ptr(), 0x0012_0089, FILE_DIRECTORY_FILE).is_none());
        assert!(open_like_server(c(&dir).as_ptr(), 0x0012_0089, FILE_NON_DIRECTORY_FILE).is_none());
        assert!(open_like_server(c(&dir.join("none")).as_ptr(), 0x0012_0089, 0).is_none());
        assert!(
            open_like_server(
                c(std::path::Path::new("/dev/null")).as_ptr(),
                0x0012_0089,
                0
            )
            .is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
