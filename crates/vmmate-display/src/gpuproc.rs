//! The GPU process, phase 1 (`VMMATE_GPU_PROCESS=1`; design: docs/designs/gpu-process.md):
//! the Direct3D executor runs in a native arm64 process instead of inside
//! the x86_64 (Rosetta) Wine process, so Metal, IOSurface and the AGX driver run native,
//! and a GPU hang or crash costs the app its device, not an unkillable process.
//!
//! Nothing changes for vmmate_d3d.dll: it still allocates its ring and upload heap with
//! VirtualAlloc and calls `magic_gpu_attach/kick/kick_async/wait/detach`. Here, in
//! winemagic.so:
//!
//! - **attach** replaces the ring's and the heap's pages in place by a shared mapping of an
//!   anonymous shared-memory object (same address, same contents: `mmap(MAP_FIXED |
//!   MAP_SHARED)` over the committed range) and sends both descriptors to the GPU process
//!   (`SCM_RIGHTS`), which maps them and attaches its executor. Unified memory: no copies,
//!   the producer keeps writing where it always did.
//! - **kick** (synchronous) is one request on the control socket; the GPU process drains
//!   and asks back for each presented window's placement (Win32 lookups stay on the Wine
//!   thread), then answers done.
//! - **kick_async** sends the Present's placement and returns at once.
//! - **wait** never talks to the GPU process: it sleeps on the ring's completed-fence word
//!   with `os_sync_wait_on_address` (shared), which the GPU process wakes when the GPU
//!   completes a fence.
//! - **detach** drains and drops the executor there, then forgets the handle here.
//!
//! The GPU process is this process's child (`vmmate-gpu-host`, next to winemagic.so or
//! `VMMATE_GPU_HOST`), started on first attach, connected by a socket pair; it exits when
//! the socket closes (the app exited). If it dies, every remote executor here turns into a
//! completed one (kicks do nothing, waits return `u64::MAX`, like a detached executor), so
//! the app never hangs on it.
//!
//! The executor there advertises protocol 1.3: `BufferMemory`/`ReadbackMemory` name
//! producer addresses it cannot reach (phase 2 moves those regions into shared memory).

use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::gpu::PlaceFn;

/// Handles of executors in the GPU process carry this bit (in-process ones never do).
const REMOTE: u64 = 1 << 62;

/// Control messages: fixed 48-byte records, little-endian.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Msg {
    pub op: u32,
    pub flags: u32,
    pub handle: u64,
    pub a: u64,
    pub b: u64,
    pub c: u64,
    pub d: u64,
}

const MSG_LEN: usize = 48;

/// app -> GPU: attach (fds: ring, heap?); a = ring length, b = heap length.
pub(crate) const OP_ATTACH: u32 = 1;
/// app -> GPU: synchronous kick.
pub(crate) const OP_KICK: u32 = 2;
/// app -> GPU: asynchronous kick; a = present hwnd (0: none), b = root, c = x, d = y.
pub(crate) const OP_KICK_ASYNC: u32 = 3;
/// app -> GPU: detach.
pub(crate) const OP_DETACH: u32 = 4;
/// app -> GPU: a window's placement (answer to `OP_PLACE_REQ`); a = hwnd, b = root, c, d.
pub(crate) const OP_PLACE: u32 = 5;
/// GPU -> app: attached; handle = the GPU process's handle (0: failed).
pub(crate) const OP_ATTACHED: u32 = 16;
/// GPU -> app: the request is done.
pub(crate) const OP_DONE: u32 = 17;
/// GPU -> app: where is window `a`? (answered with `OP_PLACE`).
pub(crate) const OP_PLACE_REQ: u32 = 18;

impl Msg {
    pub(crate) fn new(op: u32, handle: u64, a: u64, b: u64, c: u64, d: u64) -> Msg {
        Msg {
            op,
            flags: 0,
            handle,
            a,
            b,
            c,
            d,
        }
    }

    fn encode(&self) -> [u8; MSG_LEN] {
        let mut out = [0u8; MSG_LEN];
        out[0..4].copy_from_slice(&self.op.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        for (i, v) in [self.handle, self.a, self.b, self.c, self.d]
            .into_iter()
            .enumerate()
        {
            out[8 + i * 8..16 + i * 8].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn decode(b: &[u8; MSG_LEN]) -> Msg {
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let u64_at = |o: usize| {
            let mut w = [0u8; 8];
            w.copy_from_slice(&b[o..o + 8]);
            u64::from_le_bytes(w)
        };
        Msg {
            op: u32_at(0),
            flags: u32_at(4),
            handle: u64_at(8),
            a: u64_at(16),
            b: u64_at(24),
            c: u64_at(32),
            d: u64_at(40),
        }
    }
}

/// Packs a window placement into (b, c, d) of a message.
fn pack_place((root, x, y): (u64, i32, i32)) -> (u64, u64, u64) {
    (root, x as i64 as u64, y as i64 as u64)
}

fn unpack_place(m: &Msg) -> (u64, i32, i32) {
    (m.b, m.c as i64 as i32, m.d as i64 as i32)
}

/// Sends one message with `fds` attached (SCM_RIGHTS on the first byte).
pub(crate) fn send_msg(sock: RawFd, m: &Msg, fds: &[RawFd]) -> io::Result<()> {
    let buf = m.encode();
    let mut sent = 0usize;
    // Room for up to 4 descriptors.
    let mut cbuf = [0u64; 8];
    while sent < MSG_LEN {
        let mut iov = libc::iovec {
            iov_base: buf[sent..].as_ptr() as *mut c_void,
            iov_len: MSG_LEN - sent,
        };
        // SAFETY: plain struct; zeroed is a valid msghdr.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        if sent == 0 && !fds.is_empty() {
            let n = fds.len().min(4);
            let space = cmsg_space(n * 4);
            hdr.msg_control = cbuf.as_mut_ptr().cast();
            hdr.msg_controllen = space as _;
            // SAFETY: the control buffer is `space` bytes (<= 64), aligned for cmsghdr;
            // CMSG_FIRSTHDR/CMSG_DATA stay inside it for `n` descriptors.
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&hdr);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = libc::SCM_RIGHTS;
                (*c).cmsg_len = libc::CMSG_LEN((n * 4) as u32) as _;
                std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), n);
            }
        }
        // SAFETY: valid msghdr over live buffers.
        let r = unsafe { libc::sendmsg(sock, &hdr, 0) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        sent += r as usize;
    }
    Ok(())
}

fn cmsg_space(len: usize) -> usize {
    // SAFETY: pure arithmetic macro.
    unsafe { libc::CMSG_SPACE(len as u32) as usize }
}

/// Receives one message and any descriptors sent with it. EOF is `UnexpectedEof`.
pub(crate) fn recv_msg(sock: RawFd) -> io::Result<(Msg, Vec<OwnedFd>)> {
    let mut buf = [0u8; MSG_LEN];
    let mut got = 0usize;
    let mut fds = Vec::new();
    let mut cbuf = [0u64; 8];
    while got < MSG_LEN {
        let mut iov = libc::iovec {
            iov_base: buf[got..].as_mut_ptr().cast(),
            iov_len: MSG_LEN - got,
        };
        // SAFETY: plain struct; zeroed is a valid msghdr.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = cbuf.as_mut_ptr().cast();
        hdr.msg_controllen = std::mem::size_of_val(&cbuf) as _;
        // SAFETY: valid msghdr over live buffers.
        let r = unsafe { libc::recvmsg(sock, &mut hdr, 0) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // SAFETY: the kernel filled `hdr`'s control buffer; walk it with the CMSG macros.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&hdr);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(c).cast::<RawFd>();
                    let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..bytes / 4 {
                        fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&hdr, c);
            }
        }
        got += r as usize;
    }
    Ok((Msg::decode(&buf), fds))
}

fn no_sigpipe(fd: RawFd) {
    let one: libc::c_int = 1;
    // SAFETY: plain setsockopt on our socket.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&one as *const libc::c_int).cast(),
            4,
        );
    }
}

// ---------------------------------------------------------------- app side (winemagic.so)

/// Whether executors should run in the GPU process (`VMMATE_GPU_PROCESS=1`).
pub(crate) fn wanted() -> bool {
    static W: OnceLock<bool> = OnceLock::new();
    *W.get_or_init(|| vmmate_brand::var("VMMATE_GPU_PROCESS").is_ok_and(|v| v == "1"))
}

pub(crate) fn is_remote(handle: u64) -> bool {
    handle & REMOTE != 0
}

/// The connection to this process's GPU process.
struct Client {
    /// The control socket; requests and their replies are exchanged under this lock.
    sock: Mutex<OwnedFd>,
    /// `sock`'s descriptor, for [`Client::check_peer`] without the lock (a request can hold it
    /// for a whole drain).
    fd: RawFd,
    dead: AtomicBool,
    pid: libc::pid_t,
    remotes: Mutex<HashMap<u64, Arc<Remote>>>,
}

/// One executor in the GPU process, seen from the app.
struct Remote {
    place: Option<PlaceFn>,
    /// Placements this side last answered, by window: what a call from a thread that must not
    /// look one up (the WoW64 native front's kicks, on the PE side) answers instead.
    known: Mutex<HashMap<u64, (u64, i32, i32)>>,
    /// This side's own mapping of the ring (waiters read the fence word through it: it
    /// stays mapped while a waiter holds the Arc, whatever the producer does with its
    /// pages after detach).
    view: *mut u8,
    view_len: usize,
    closed: AtomicBool,
}

// SAFETY: `view` is a private shared mapping only read atomically (the fence word).
unsafe impl Send for Remote {}
// SAFETY: as above.
unsafe impl Sync for Remote {}

impl Remote {
    /// Window hwnd's placement: looked up through the glue on a Wine thread (`app_thread`, kept
    /// for later), else the last one looked up (the window itself at 0, 0 before any).
    fn place_of(&self, hwnd: u64, app_thread: bool) -> (u64, i32, i32) {
        if app_thread {
            let p = locate(self.place, hwnd);
            if let Ok(mut k) = self.known.lock() {
                k.insert(hwnd, p);
            }
            return p;
        }
        self.known
            .lock()
            .ok()
            .and_then(|k| k.get(&hwnd).copied())
            .unwrap_or((hwnd, 0, 0))
    }

    fn fence(&self) -> &AtomicU64 {
        // SAFETY: the view maps the whole ring (>= header), 8-aligned word inside it.
        unsafe {
            &*self
                .view
                .add(vmmate_gpucmd::ring::FENCE_OFFSET)
                .cast::<AtomicU64>()
        }
    }

    /// G21: the ring's words and their sleeper counts, through this side's mapping.
    fn words(&self) -> vmmate_gpucmd::WaitWords {
        // SAFETY: the view maps the whole ring (>= header), alive while we hold `self`.
        unsafe { vmmate_gpucmd::WaitWords::new(self.view) }
    }

    fn wake_waiters(&self) {
        // SAFETY: address inside our live mapping.
        unsafe {
            libc::os_sync_wake_by_address_all(
                (self.fence() as *const AtomicU64).cast_mut().cast(),
                8,
                libc::OS_SYNC_WAKE_BY_ADDRESS_SHARED,
            );
        }
        vmmate_gpucmd::waitword::os::wake_all(self.words().read(), true);
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        // SAFETY: our own mapping, unmapped once.
        unsafe { libc::munmap(self.view.cast(), self.view_len) };
    }
}

fn client() -> Option<&'static Client> {
    static C: OnceLock<Option<Client>> = OnceLock::new();
    C.get_or_init(|| match spawn_host() {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("winemagic gpu: cannot start the GPU process: {e}");
            None
        }
    })
    .as_ref()
}

/// `vmmate-gpu-host`: `VMMATE_GPU_HOST`, else next to winemagic.so.
fn host_path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("VMMATE_GPU_HOST") {
        return Some(p.into());
    }
    // SAFETY: dladdr on an address inside this library; Dl_info is plain data.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let here = wanted as *const c_void;
    // SAFETY: as above.
    if unsafe { libc::dladdr(here, &mut info) } == 0 || info.dli_fname.is_null() {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: dladdr returned a NUL-terminated path.
    let lib = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
    let lib = std::path::Path::new(std::ffi::OsStr::from_bytes(lib.to_bytes()));
    Some(lib.parent()?.join("vmmate-gpu-host"))
}

unsafe extern "C" {
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
    static environ: *const *mut libc::c_char;
}

fn spawn_host() -> io::Result<Client> {
    use std::os::unix::ffi::OsStrExt;
    let path = host_path().ok_or_else(|| io::Error::other("no vmmate-gpu-host path"))?;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("bad host path"))?;
    let mut sv = [0 as RawFd; 2];
    // SAFETY: plain socketpair into a 2-element array.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptors we own.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
    no_sigpipe(ours.as_raw_fd());
    // SAFETY: plain fcntl on our descriptor.
    unsafe { libc::fcntl(ours.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    let devnull = c"/dev/null";
    let arg0 = cpath.clone();
    let argv = [arg0.as_ptr().cast_mut(), std::ptr::null_mut()];
    let mut pid: libc::pid_t = 0;
    // SAFETY: posix_spawn with initialized attribute/file-action objects (destroyed
    // below), a NUL-terminated argv and the process environment; only stdin (/dev/null),
    // stdout, stderr and the socket (as fd 3) reach the child (CLOEXEC_DEFAULT): none of
    // Wine's other descriptors.
    let rc = unsafe {
        let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut fa);
        libc::posix_spawnattr_init(&mut attr);
        libc::posix_spawn_file_actions_addopen(&mut fa, 0, devnull.as_ptr(), libc::O_RDONLY, 0);
        posix_spawn_file_actions_addinherit_np(&mut fa, 1);
        posix_spawn_file_actions_addinherit_np(&mut fa, 2);
        libc::posix_spawn_file_actions_adddup2(&mut fa, theirs.as_raw_fd(), 3);
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        let mut all: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::posix_spawnattr_setsigmask(&mut attr, &none);
        libc::posix_spawnattr_setsigdefault(&mut attr, &all);
        libc::posix_spawnattr_setflags(
            &mut attr,
            (libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | libc::POSIX_SPAWN_SETSIGMASK
                | libc::POSIX_SPAWN_SETSIGDEF) as libc::c_short,
        );
        let rc = libc::posix_spawn(&mut pid, cpath.as_ptr(), &fa, &attr, argv.as_ptr(), environ);
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut attr);
        rc
    };
    drop(theirs);
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    eprintln!(
        "winemagic gpu: GPU process {pid} started ({})",
        path.display()
    );
    Ok(Client {
        fd: ours.as_raw_fd(),
        sock: Mutex::new(ours),
        dead: AtomicBool::new(false),
        pid,
        remotes: Mutex::new(HashMap::new()),
    })
}

impl Client {
    /// The GPU process is gone: every remote executor completes (waiters wake).
    fn died(&self, why: &io::Error) {
        if !self.dead.swap(true, Ordering::AcqRel) {
            eprintln!(
                "winemagic gpu: GPU process {} lost ({why}): its executors stop (presents are dropped)",
                self.pid
            );
            if let Ok(r) = self.remotes.lock() {
                for rem in r.values() {
                    rem.closed.store(true, Ordering::Release);
                    rem.wake_waiters();
                }
            }
        }
    }

    /// Notices a GPU process that died while nothing was sent to it (a waiter only polls the
    /// fence word, e.g. the D3D recorder's space wait): its end of the socket closed. A
    /// non-blocking peek, so it consumes nothing a request is reading; one system call, on
    /// the GPU-process path only.
    fn check_peer(&self) {
        if self.dead.load(Ordering::Acquire) {
            return;
        }
        let mut b = 0u8;
        // SAFETY: a 1-byte peek into a local into our live descriptor.
        let n = unsafe {
            libc::recv(
                self.fd,
                (&raw mut b).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if n == 0 {
            self.died(&io::Error::from(io::ErrorKind::UnexpectedEof));
        } else if n < 0 {
            let e = io::Error::last_os_error();
            if !matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                self.died(&e);
            }
        }
    }

    fn remote(&self, handle: u64) -> Option<Arc<Remote>> {
        self.remotes.lock().ok()?.get(&handle).cloned()
    }

    /// Sends `m` and serves the GPU process's placement questions until it answers
    /// `OP_DONE`/`OP_ATTACHED` (returned). `place` answers the questions.
    fn request(
        &self,
        m: &Msg,
        fds: &[RawFd],
        place: &dyn Fn(u64) -> (u64, i32, i32),
    ) -> Option<Msg> {
        if self.dead.load(Ordering::Acquire) {
            return None;
        }
        let sock = self.sock.lock().ok()?;
        let fd = sock.as_raw_fd();
        let r = (|| -> io::Result<Msg> {
            send_msg(fd, m, fds)?;
            loop {
                let (reply, _) = recv_msg(fd)?;
                match reply.op {
                    OP_PLACE_REQ => {
                        let p = place(reply.a);
                        let (b, c, d) = pack_place(p);
                        send_msg(fd, &Msg::new(OP_PLACE, m.handle, reply.a, b, c, d), &[])?;
                    }
                    _ => return Ok(reply),
                }
            }
        })();
        match r {
            Ok(reply) => Some(reply),
            Err(e) => {
                drop(sock);
                self.died(&e);
                None
            }
        }
    }

    /// Sends `m` without waiting for an answer.
    fn post(&self, m: &Msg) {
        if self.dead.load(Ordering::Acquire) {
            return;
        }
        vmmate_bstats::unix::add(vmmate_bstats::col::GPUPROC, 1);
        let Ok(sock) = self.sock.lock() else { return };
        if let Err(e) = send_msg(sock.as_raw_fd(), m, &[]) {
            drop(sock);
            self.died(&e);
        }
    }
}

/// A window's placement through the C glue (this is a Wine thread).
fn locate(place: Option<PlaceFn>, hwnd: u64) -> (u64, i32, i32) {
    let (mut root, mut x, mut y) = (hwnd, 0i32, 0i32);
    if let Some(f) = place {
        // SAFETY: C callback contract (writes the three outputs, may leave them unchanged).
        unsafe { f(hwnd, &mut root, &mut x, &mut y) };
    }
    if root == 0 {
        root = hwnd;
    }
    (root, x, y)
}

const APP_PAGE: usize = 4096;
/// Apple Silicon's page: the GPU process maps (and Metal wraps) whole 16 KiB pages.
const NATIVE_PAGE: usize = 16384;

/// Replaces the committed pages at `ptr` (`len` bytes, page-aligned) by a shared mapping
/// of a new anonymous shared-memory object holding the same bytes; returns the object
/// and its size.
///
/// # Safety
/// `ptr..ptr + round_up(len, 4 KiB)` is committed read/write memory of this process that
/// nothing else writes during the call.
pub(crate) unsafe fn share_in_place(ptr: *mut u8, len: usize) -> io::Result<(OwnedFd, usize)> {
    if ptr.is_null() || len == 0 || !(ptr as usize).is_multiple_of(APP_PAGE) {
        return Err(io::Error::other("not a page-aligned range"));
    }
    let app_len = len.next_multiple_of(APP_PAGE);
    let obj_len = len.next_multiple_of(NATIVE_PAGE);
    let fd = shm_anonymous(obj_len)?;
    // SAFETY: fresh shared mapping of the object, filled from the committed range (per the
    // contract), then mapped over that range at the same address.
    unsafe {
        let tmp = libc::mmap(
            std::ptr::null_mut(),
            obj_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        );
        if tmp == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        std::ptr::copy_nonoverlapping(ptr, tmp.cast::<u8>(), app_len);
        libc::munmap(tmp, obj_len);
        let at = libc::mmap(
            ptr.cast(),
            app_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED,
            fd.as_raw_fd(),
            0,
        );
        if at != ptr.cast() {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((fd, obj_len))
}

/// An unnamed shared-memory object of `len` bytes (POSIX shm under a random name,
/// unlinked at once: only descriptors reach it).
fn shm_anonymous(len: usize) -> io::Result<OwnedFd> {
    static N: AtomicU64 = AtomicU64::new(0);
    let mut rnd = [0u8; 8];
    // SAFETY: fills the buffer.
    unsafe { libc::arc4random_buf(rnd.as_mut_ptr().cast(), rnd.len()) };
    let name = format!(
        "/mvg{}.{}.{:x}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed),
        u64::from_le_bytes(rnd) & 0xffff_ffff
    );
    let c = std::ffi::CString::new(name).map_err(|_| io::Error::other("shm name"))?;
    // SAFETY: plain shm_open/unlink with a NUL-terminated name.
    let fd = unsafe {
        let fd = libc::shm_open(
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600 as libc::c_uint,
        );
        libc::shm_unlink(c.as_ptr());
        fd
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh descriptor we own.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: plain ftruncate (sizes a new object once).
    if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Maps a whole shared-memory object (`len` bytes) read/write.
pub(crate) fn map_shared(fd: RawFd, len: usize) -> io::Result<*mut u8> {
    // SAFETY: shared mapping of a descriptor we hold; checked for failure.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(p.cast())
}

/// `vmm_gpu_attach` in the GPU process. None: not available (the caller attaches in
/// process).
///
/// # Safety
/// As `vmm_gpu_attach`, including that nothing reads or writes the ring or heap during the
/// call (their pages are copied and replaced in place, [`share_in_place`]).
pub(crate) unsafe fn attach(
    ring: *mut c_void,
    ring_len: u64,
    heap: *mut c_void,
    heap_len: u64,
    place: Option<PlaceFn>,
) -> Option<u64> {
    let c = client()?;
    let ring_len = usize::try_from(ring_len).ok()?;
    let heap_len = usize::try_from(heap_len).ok()?;
    // SAFETY: per the contract (VirtualAlloc'd, committed, page-aligned).
    let (ring_fd, ring_obj) = match unsafe { share_in_place(ring.cast(), ring_len) } {
        Ok(v) => v,
        Err(e) => {
            eprintln!("winemagic gpu: ring not shareable: {e}");
            return None;
        }
    };
    let heap_fd = if heap.is_null() || heap_len == 0 {
        None
    } else {
        // SAFETY: as above.
        match unsafe { share_in_place(heap.cast(), heap_len) } {
            Ok((fd, _)) => Some(fd),
            Err(e) => {
                eprintln!("winemagic gpu: heap not shareable: {e}");
                return None;
            }
        }
    };
    let view = map_shared(ring_fd.as_raw_fd(), ring_obj).ok()?;
    if crate::gpu::wait_word_switch() {
        // G21: this side's fence sleepers register, so the GPU process may wake only for them
        // SAFETY: the view maps the whole ring (>= header) and stays mapped (Remote owns it).
        unsafe { vmmate_gpucmd::WaitWords::new(view) }
            .sleep_flags()
            .fetch_or(vmmate_gpucmd::ring::sleep_flags::FENCE, Ordering::Release);
    }
    let rem = Arc::new(Remote {
        place,
        known: Mutex::new(HashMap::new()),
        view,
        view_len: ring_obj,
        closed: AtomicBool::new(false),
    });
    let mut fds = vec![ring_fd.as_raw_fd()];
    if let Some(h) = &heap_fd {
        fds.push(h.as_raw_fd());
    }
    let m = Msg::new(
        OP_ATTACH,
        0,
        ring_len as u64,
        if heap_fd.is_some() {
            heap_len as u64
        } else {
            0
        },
        0,
        0,
    );
    let reply = c.request(&m, &fds, &|h| rem.place_of(h, true))?;
    if reply.op != OP_ATTACHED || reply.handle == 0 || reply.handle & REMOTE != 0 {
        // The pages stay shared: harmless, the in-process executor uses them as before.
        return None;
    }
    let handle = reply.handle | REMOTE;
    c.remotes.lock().ok()?.insert(handle, rem);
    eprintln!("winemagic gpu: executor {handle:#x} attached in the GPU process");
    Some(handle)
}

/// `app_thread` false: the caller must not look a placement up (the WoW64 native
/// front's PE-side kicks); the GPU process's questions get the last placements looked up.
pub(crate) fn kick(handle: u64, app_thread: bool) {
    let Some(c) = client() else { return };
    let Some(r) = c.remote(handle) else { return };
    let _ = c.request(
        &Msg::new(OP_KICK, handle & !REMOTE, 0, 0, 0, 0),
        &[],
        &|h| r.place_of(h, app_thread),
    );
}

pub(crate) fn kick_async(handle: u64, present_hwnd: u64) {
    let Some(c) = client() else { return };
    let Some(r) = c.remote(handle) else { return };
    let (b, cc, d) = if present_hwnd != 0 {
        pack_place(r.place_of(present_hwnd, true))
    } else {
        (0, 0, 0)
    };
    c.post(&Msg::new(
        OP_KICK_ASYNC,
        handle & !REMOTE,
        present_hwnd,
        b,
        cc,
        d,
    ));
}

/// Sleeps on the ring's completed-fence word until it reaches `value` (the GPU process
/// wakes it) or the timeout; `u64::MAX` once the executor is gone.
pub(crate) fn wait(handle: u64, value: u64, timeout_ms: u32) -> u64 {
    let Some(c) = client() else {
        return u64::MAX;
    };
    let Some(r) = c.remote(handle) else {
        return u64::MAX;
    };
    wait_on(c, &r, value, timeout_ms)
}

/// G21: sleeps once on the ring's read cursor until it reaches `target` (the GPU process's
/// consumer wakes it at a publish, an error or a hang change) or the timeout; the read cursor,
/// `u64::MAX` once the executor is gone. One sleep: the recorder rechecks the consumer's status
/// and hang words after every return.
pub(crate) fn wait_read(handle: u64, target: u64, timeout_ms: u32) -> u64 {
    let Some(c) = client() else {
        return u64::MAX;
    };
    let Some(r) = c.remote(handle) else {
        return u64::MAX;
    };
    let words = r.words();
    wait_word(
        c,
        &r,
        words.read(),
        words.read_waiters(),
        target,
        timeout_ms,
        true,
    )
}

/// [`wait`] on one remote executor; checks the GPU process is alive at entry and at least
/// every 100 ms ([`Client::check_peer`]).
fn wait_on(c: &Client, r: &Remote, value: u64, timeout_ms: u32) -> u64 {
    let words = r.words();
    wait_word(
        c,
        r,
        words.fence(),
        words.fence_waiters(),
        value,
        timeout_ms,
        false,
    )
}

/// Sleeps on `word` of `r`'s ring until it reaches `target` or the timeout; checks the GPU
/// process is alive at entry and at least every 100 ms. `read` (G21's read-cursor wait):
/// always registered in `waiters`, and returns after one sleep. Otherwise (the fence word)
/// registered only with `VMMATE_D3D_WAIT_WORD` (attach set [`sleep_flags::FENCE`] then).
///
/// [`sleep_flags::FENCE`]: vmmate_gpucmd::ring::sleep_flags::FENCE
fn wait_word(
    c: &Client,
    r: &Remote,
    word: &AtomicU64,
    waiters: &std::sync::atomic::AtomicU32,
    target: u64,
    timeout_ms: u32,
    read: bool,
) -> u64 {
    let end = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    loop {
        c.check_peer();
        if r.closed.load(Ordering::Acquire) {
            return u64::MAX;
        }
        let v = word.load(Ordering::Acquire);
        if v >= target {
            return v;
        }
        if !read && r.words().gpu_removed() {
            return vmmate_gpucmd::ring::WAIT_REMOVED;
        }
        let now = Instant::now();
        if now >= end {
            return v;
        }
        // Re-check `closed` at least every 100 ms (a dead GPU process wakes us anyway).
        let left = (end - now).min(Duration::from_millis(100));
        let sleep = |seen| vmmate_gpucmd::waitword::os::sleep(word, seen, left, true);
        if read || crate::gpu::wait_word_switch() {
            // registered: the GPU process wakes the word only while someone sleeps on it
            let v = vmmate_gpucmd::waitword::wait_once(word, waiters, target, sleep);
            if read {
                return if r.closed.load(Ordering::Acquire) {
                    u64::MAX
                } else {
                    v
                };
            }
        } else {
            sleep(v);
        }
    }
}

/// `app_thread`: as [kick]'s.
pub(crate) fn detach(handle: u64, app_thread: bool) {
    let Some(c) = client() else { return };
    let Some(r) = c.remote(handle) else { return };
    let _ = c.request(
        &Msg::new(OP_DETACH, handle & !REMOTE, 0, 0, 0, 0),
        &[],
        &|h| r.place_of(h, app_thread),
    );
    r.closed.store(true, Ordering::Release);
    r.wake_waiters();
    if let Ok(mut m) = c.remotes.lock() {
        m.remove(&handle);
    }
}

// ---------------------------------------------------------------- GPU process side

/// A ring and heap the GPU process mapped for one attached executor.
struct Mapped {
    ring: (*mut u8, usize),
    heap: Option<(*mut u8, usize)>,
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: our own mappings, unmapped once, after the executor detached.
        unsafe {
            libc::munmap(self.ring.0.cast(), self.ring.1);
            if let Some((p, l)) = self.heap {
                libc::munmap(p.cast(), l);
            }
        }
    }
}

fn fd_size(fd: RawFd) -> io::Result<usize> {
    // SAFETY: plain fstat into a zeroed struct.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st.st_size as usize)
}

/// The GPU process's wake after a drain or a completed fence of the ring at `base`: wakes the
/// producer's fence sleepers. With `VMMATE_D3D_WAIT_WORD` here (`gated`, G21) and an app side
/// whose sleepers register (its [`sleep_flags::FENCE`]), only while one is registered, so a
/// fence nobody waits for costs no system call; otherwise on every call, as before.
///
/// [`sleep_flags::FENCE`]: vmmate_gpucmd::ring::sleep_flags::FENCE
fn wake_fence_gated(base: usize, gated: bool) {
    let fence = base + vmmate_gpucmd::ring::FENCE_OFFSET;
    // SAFETY: as `wake_fence`: the ring mapping outlives the executor that runs this wake.
    let words = unsafe { vmmate_gpucmd::WaitWords::new(base as *mut u8) };
    let registers =
        words.sleep_flags().load(Ordering::Acquire) & vmmate_gpucmd::ring::sleep_flags::FENCE != 0;
    if !gated || !registers {
        return wake_fence(fence);
    }
    vmmate_gpucmd::waitword::wake_waiters(words.fence_waiters(), || wake_fence(fence));
}

/// Wakes the producer's sleepers on the fence word at `addr` (cross-process).
fn wake_fence(addr: usize) {
    // SAFETY: `addr` is the fence word of a ring mapping that outlives the executor (the
    // wake closure dies with the session, before the mapping is unmapped).
    unsafe {
        libc::os_sync_wake_by_address_all(
            addr as *mut c_void,
            8,
            libc::OS_SYNC_WAKE_BY_ADDRESS_SHARED,
        );
    }
}

fn host_attach(m: &Msg, fds: Vec<OwnedFd>) -> Result<(u64, Mapped), String> {
    let mut fds = fds.into_iter();
    let ring_fd = fds.next().ok_or("no ring descriptor")?;
    let ring_len = usize::try_from(m.a).map_err(|_| "ring length")?;
    let heap_len = usize::try_from(m.b).map_err(|_| "heap length")?;
    let ring_size = fd_size(ring_fd.as_raw_fd()).map_err(|e| e.to_string())?;
    if ring_len == 0 || ring_len > ring_size {
        return Err("ring larger than its memory".into());
    }
    let ring = map_shared(ring_fd.as_raw_fd(), ring_size).map_err(|e| e.to_string())?;
    let mut mapped = Mapped {
        ring: (ring, ring_size),
        heap: None,
    };
    let mut heap = std::ptr::null_mut();
    if heap_len > 0 {
        let fd = fds.next().ok_or("no heap descriptor")?;
        let size = fd_size(fd.as_raw_fd()).map_err(|e| e.to_string())?;
        if heap_len > size {
            return Err("heap larger than its memory".into());
        }
        heap = map_shared(fd.as_raw_fd(), size).map_err(|e| e.to_string())?;
        mapped.heap = Some((heap, size));
    }
    // the ring mapping is at least a header (ring_len >= header, checked by the consumer)
    let base = ring as usize;
    let gated = crate::gpu::wait_word_switch();
    let h = crate::gpu::attach_foreign(
        ring.cast(),
        ring_len as u64,
        heap.cast(),
        heap_len as u64,
        Arc::new(move || wake_fence_gated(base, gated)),
    )?;
    Ok((h, mapped))
}

/// The GPU process's main loop on the control socket `sock` (fd 3 of
/// `vmmate-gpu-host`): serves one app process until it closes the socket, then
/// detaches everything (draining and waiting for the GPU) and returns.
pub fn serve(sock: RawFd) {
    no_sigpipe(sock);
    let mut mapped: HashMap<u64, Mapped> = HashMap::new();
    loop {
        let (m, fds) = match recv_msg(sock) {
            Ok(v) => v,
            Err(_) => break,
        };
        let ok = match m.op {
            OP_ATTACH => {
                let h = match host_attach(&m, fds) {
                    Ok((h, map)) => {
                        mapped.insert(h, map);
                        h
                    }
                    Err(e) => {
                        eprintln!("vmmate-gpu-host: attach failed: {e}");
                        0
                    }
                };
                send_msg(sock, &Msg::new(OP_ATTACHED, h, 0, 0, 0, 0), &[]).is_ok()
            }
            OP_KICK => {
                let mut lost = false;
                let mut ask = |hwnd: u64| -> Option<(u64, i32, i32)> {
                    if lost {
                        return None;
                    }
                    let q = Msg::new(OP_PLACE_REQ, m.handle, hwnd, 0, 0, 0);
                    match send_msg(sock, &q, &[]).and_then(|()| recv_msg(sock)) {
                        Ok((a, _)) if a.op == OP_PLACE && a.a == hwnd => Some(unpack_place(&a)),
                        _ => {
                            lost = true;
                            None
                        }
                    }
                };
                crate::gpu::kick_foreign(m.handle, &mut ask);
                !lost && send_msg(sock, &Msg::new(OP_DONE, m.handle, 0, 0, 0, 0), &[]).is_ok()
            }
            OP_KICK_ASYNC => {
                let placed = (m.a != 0).then(|| (m.a, unpack_place(&m)));
                crate::gpu::kick_async_foreign(m.handle, placed);
                true
            }
            OP_DETACH => {
                crate::gpu::vmm_gpu_detach(m.handle);
                mapped.remove(&m.handle);
                send_msg(sock, &Msg::new(OP_DONE, m.handle, 0, 0, 0, 0), &[]).is_ok()
            }
            _ => false,
        };
        if !ok {
            break;
        }
    }
    for (h, map) in mapped.drain() {
        crate::gpu::vmm_gpu_detach(h);
        drop(map);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static PLACED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe extern "C" fn test_place(hwnd: u64, root: *mut u64, x: *mut i32, y: *mut i32) {
        PLACED.fetch_add(1, Ordering::SeqCst);
        // SAFETY: locate passes three live outputs.
        unsafe {
            *root = hwnd + 1;
            *x = 5;
            *y = -6;
        }
    }

    #[test]
    fn a_known_call_never_looks_a_placement_up() {
        let r = Remote {
            place: Some(test_place),
            view: std::ptr::null_mut(),
            view_len: 0,
            closed: AtomicBool::new(true),
            known: Mutex::new(HashMap::new()),
        };
        assert_eq!(r.place_of(0x40, false), (0x40, 0, 0), "nothing known yet");
        assert_eq!(PLACED.load(Ordering::SeqCst), 0);
        assert_eq!(r.place_of(0x40, true), (0x41, 5, -6));
        assert_eq!(PLACED.load(Ordering::SeqCst), 1);
        assert_eq!(
            r.place_of(0x40, false),
            (0x41, 5, -6),
            "the last Wine-thread answer"
        );
        assert_eq!(r.place_of(0x80, false), (0x80, 0, 0), "per window");
        assert_eq!(
            PLACED.load(Ordering::SeqCst),
            1,
            "known calls never call the glue"
        );
        std::mem::forget(r);
    }

    #[test]
    fn messages_round_trip_with_descriptors() {
        let mut sv = [0 as RawFd; 2];
        assert_eq!(
            // SAFETY: socketpair writes two descriptors into sv, a 2-element array.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) },
            0
        );
        // SAFETY: fresh descriptors we own.
        let (a, b) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        let shm = shm_anonymous(NATIVE_PAGE).unwrap();
        let m = Msg::new(OP_KICK_ASYNC, 7, 0x10010, 0x20020, (-2i64) as u64, 5);
        send_msg(a.as_raw_fd(), &m, &[shm.as_raw_fd()]).unwrap();
        send_msg(a.as_raw_fd(), &Msg::new(OP_DONE, 1, 2, 3, 4, 5), &[]).unwrap();
        let (got, fds) = recv_msg(b.as_raw_fd()).unwrap();
        assert_eq!(got, m);
        assert_eq!(unpack_place(&got), (0x20020, -2, 5));
        assert_eq!(fds.len(), 1);
        assert_eq!(fd_size(fds[0].as_raw_fd()).unwrap(), NATIVE_PAGE);
        let (got, fds) = recv_msg(b.as_raw_fd()).unwrap();
        assert_eq!((got.op, got.handle, got.d, fds.len()), (OP_DONE, 1, 5, 0));
        drop(a);
        assert_eq!(
            recv_msg(b.as_raw_fd()).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    /// The ring's pages become a shared object in place: same address, same bytes, and
    /// writes on either side are seen by the other (as by the GPU process).
    #[test]
    fn memory_is_shared_in_place() {
        let len = 3 * APP_PAGE + 100;
        let layout = std::alloc::Layout::from_size_align(4 * APP_PAGE, NATIVE_PAGE).unwrap();
        // SAFETY: nonzero layout.
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        for i in 0..len {
            // SAFETY: inside the allocation.
            unsafe { *p.add(i) = (i % 251) as u8 };
        }
        // SAFETY: our committed allocation, nobody else writes it.
        let (fd, obj) = unsafe { share_in_place(p, len) }.unwrap();
        assert_eq!(obj, NATIVE_PAGE);
        let other = map_shared(fd.as_raw_fd(), obj).unwrap();
        for i in 0..len {
            // SAFETY: inside both mappings.
            assert_eq!(unsafe { *other.add(i) }, (i % 251) as u8);
        }
        // SAFETY: inside both mappings.
        unsafe {
            *p.add(5) = 0xEE;
            assert_eq!(*other.add(5), 0xEE);
            *other.add(9000) = 0xAB;
            assert_eq!(*p.add(9000), 0xAB);
            libc::munmap(other.cast(), obj);
            std::alloc::dealloc(p, layout);
        }
    }

    /// The GPU process dies while a thread waits on its fence, with nothing sent to it: the
    /// wait sees its end of the socket close and returns `u64::MAX`, as after a failed request.
    #[test]
    fn a_wait_ends_when_the_gpu_process_closes_its_socket() {
        let mut sv = [0 as RawFd; 2];
        assert_eq!(
            // SAFETY: socketpair writes two descriptors into sv, a 2-element array.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) },
            0
        );
        // SAFETY: fresh descriptors we own.
        let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) };
        let c = Client {
            fd: ours.as_raw_fd(),
            sock: Mutex::new(ours),
            dead: AtomicBool::new(false),
            pid: 0,
            remotes: Mutex::new(HashMap::new()),
        };
        let shm = shm_anonymous(NATIVE_PAGE).unwrap();
        let r = Arc::new(Remote {
            place: None,
            view: map_shared(shm.as_raw_fd(), NATIVE_PAGE).unwrap(),
            view_len: NATIVE_PAGE,
            closed: AtomicBool::new(false),
            known: Mutex::new(HashMap::new()),
        });
        c.remotes.lock().unwrap().insert(REMOTE | 1, r.clone());
        assert_eq!(wait_on(&c, &r, 0, 0), 0, "alive: the fence");
        std::thread::scope(|s| {
            let w = s.spawn(|| {
                let t = Instant::now();
                (wait_on(&c, &r, 5, 10_000), t.elapsed())
            });
            std::thread::sleep(Duration::from_millis(50));
            drop(theirs);
            let (v, took) = w.join().unwrap();
            assert_eq!(v, u64::MAX, "gone");
            assert!(took < Duration::from_secs(5), "{took:?}");
        });
        assert!(c.dead.load(Ordering::Acquire));
        assert_eq!(wait_on(&c, &r, 0, 0), u64::MAX);
    }

    /// A waiter on a shared word in one mapping is woken through another mapping of the
    /// same object (the app and the GPU process map the ring separately).
    #[test]
    fn fence_waiters_wake_across_mappings() {
        let shm = shm_anonymous(NATIVE_PAGE).unwrap();
        let a = map_shared(shm.as_raw_fd(), NATIVE_PAGE).unwrap() as usize;
        let b = map_shared(shm.as_raw_fd(), NATIVE_PAGE).unwrap() as usize;
        let off = vmmate_gpucmd::ring::FENCE_OFFSET;
        let t = std::thread::spawn(move || {
            // SAFETY: inside mapping `a` (unmapped only after the join).
            let w = unsafe { &*((a + off) as *const AtomicU64) };
            let start = Instant::now();
            while w.load(Ordering::Acquire) < 3 {
                // SAFETY: as above.
                unsafe {
                    libc::os_sync_wait_on_address_with_timeout(
                        (a + off) as *mut c_void,
                        w.load(Ordering::Acquire),
                        8,
                        libc::OS_SYNC_WAIT_ON_ADDRESS_SHARED,
                        libc::OS_CLOCK_MACH_ABSOLUTE_TIME,
                        5_000_000_000,
                    );
                }
                assert!(start.elapsed() < Duration::from_secs(4), "woken");
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: inside mapping `b`.
        unsafe { &*((b + off) as *const AtomicU64) }.store(3, Ordering::Release);
        wake_fence(b + off);
        t.join().unwrap();
        // SAFETY: our mappings.
        unsafe {
            libc::munmap(a as *mut c_void, NATIVE_PAGE);
            libc::munmap(b as *mut c_void, NATIVE_PAGE);
        }
    }

    /// G21: the GPU process's gated fence wake, through a second mapping of the ring (the app's
    /// and the GPU process's). `registers`: the app side set `sleep_flags::FENCE` and its sleeper
    /// registers in the count (the wake is then gated on it); clear: an app side that does not
    /// register (an older winemagic.so, or its switch off), whose sleeper the gated wake must
    /// still wake. Either way the sleeper wakes at once, not at its 5 s timeout.
    fn gated_fence_wake_reaches(registers: bool) {
        use vmmate_gpucmd::waitword::{os, wait_once};
        let shm = shm_anonymous(NATIVE_PAGE).unwrap();
        let a = map_shared(shm.as_raw_fd(), NATIVE_PAGE).unwrap() as usize;
        let b = map_shared(shm.as_raw_fd(), NATIVE_PAGE).unwrap() as usize;
        // SAFETY: mapping `a` holds a whole header (a page) and outlives the words.
        let app = unsafe { vmmate_gpucmd::WaitWords::new(a as *mut u8) };
        if registers {
            app.sleep_flags()
                .fetch_or(vmmate_gpucmd::ring::sleep_flags::FENCE, Ordering::Release);
        }
        let t = std::thread::spawn(move || {
            // SAFETY: as above (unmapped only after the join).
            let w = unsafe { vmmate_gpucmd::WaitWords::new(a as *mut u8) };
            let start = Instant::now();
            while w.fence().load(Ordering::Acquire) < 3 {
                let sleep = |seen| os::sleep(w.fence(), seen, Duration::from_secs(5), true);
                if registers {
                    wait_once(w.fence(), w.fence_waiters(), 3, sleep);
                } else {
                    sleep(w.fence().load(Ordering::Acquire));
                }
                assert!(start.elapsed() < Duration::from_secs(4), "woken");
            }
        });
        // the sleeper is registered (or, unregistered, given time to fall asleep)
        let start = Instant::now();
        while registers && app.fence_waiters().load(Ordering::Acquire) == 0 {
            assert!(start.elapsed() < Duration::from_secs(4), "registered");
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        // SAFETY: mapping `b` holds a whole header.
        let host = unsafe { vmmate_gpucmd::WaitWords::new(b as *mut u8) };
        host.fence().store(3, Ordering::Release);
        wake_fence_gated(b, true);
        t.join().unwrap();
        assert_eq!(app.fence_waiters().load(Ordering::Acquire), 0);
        // SAFETY: our mappings.
        unsafe {
            libc::munmap(a as *mut c_void, NATIVE_PAGE);
            libc::munmap(b as *mut c_void, NATIVE_PAGE);
        }
    }

    #[test]
    fn gated_fence_wake_wakes_a_registered_sleeper_across_mappings() {
        gated_fence_wake_reaches(true);
    }

    #[test]
    fn gated_fence_wake_wakes_a_sleeper_that_does_not_register() {
        gated_fence_wake_reaches(false);
    }
}
