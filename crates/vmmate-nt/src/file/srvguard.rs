// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON2 (docs/designs/con2-shm.md §5): Unix-namespace and root-relative
//! names into the server directory are refused. **Hygiene, not a boundary**: a
//! process making native syscalls is not stopped, and renaming an ancestor between the check and
//! the open is a race. A program cannot map a drive letter there through mountmgr (patch 0106
//! refuses every `IOCTL_MOUNTMGR_DEFINE_UNIX_DRIVE` and every dosdevices link but serial ports),
//! but a drive whose root already is the server directory or an ancestor (a stock `z:` → `/`
//! outside the controller) reaches it by a plain drive name: CON3's drive check
//! (docs/designs/con3-srv-shm.md §4, `VMMATE_SRV_SHM=1`) looks at those, per name for an ancestor
//! drive, and refuses entering or changing the prefix's `dosdevices` through Wine's file APIs (R2,
//! R3). A letter's class is reused only while `<prefix>/dosdevices/x:` still resolves (one `stat`
//! per open through it) to the root it was decided for, so renaming the prefix, `drive_c` or a drive
//! target and moving another directory into its place gets a fresh classification. Left
//! open: a change between that `stat` and Wine's own open of the name (a race). An ancestor of the
//! server directory moved inside a `free` drive (the root keeps its identity) cannot
//! happen through Wine's file APIs: CON4's CON-rename refuses a rename whose source is the server
//! directory, `dosdevices` or an ancestor of either ([`rename_refused`]). The ring no longer lives
//! there (CON2); with CON3 neither do the handle mirror, its doorbell and the views.
//!
//! Wine turns `\??\unix\<path>` (ntdll `get_nt_and_unix_names`) and the `unix` DOS device
//! (`nt_to_unix_file_name_no_root`) into that Unix path, unrestricted, and a handle to a directory
//! opened that way is a root for relative names (`nt_to_unix_file_name`; `..` elements are refused
//! there, so a relative name reaches the server directory only from it or an ancestor). The
//! sandbox lets every process of the environment read and write the server directory (its socket).
//! The controller points `z:` at the engine bundle, so no drive it makes reaches it.
//!
//! The glue asks [`vmm_srvdir_refused`] for every Unix-namespace name and [`vmm_srvdir_refused_at`]
//! for every root-relative one; a name that resolves to the server directory or below is refused
//! (STATUS_ACCESS_DENIED). Identity is by device and inode of the deepest existing directory and
//! its ancestors, so symlinks and letter case do not matter. Cost: drive-letter names pay nothing;
//! a Unix-namespace name pays a `realpath` and one `stat` when it lies on another volume than the
//! server directory, and a `realpath` plus up to 32 `stat` calls on that volume (on macOS the data
//! volume, with /Users and /private); a root-relative name pays one `fstat` of its root, and when the
//! root is an ancestor of the server directory also an `F_GETPATH` and the Unix-namespace cost. A
//! string pre-filter would skip that work only by trusting `realpath`'s spelling (letter case,
//! firmlinks), which is the weakness the identity walk avoids, so there is none.
//!
//! On with the ring (`VMMATE_CON_RING=1`) or CON3 (`VMMATE_SRV_SHM=1`); kill
//! `VMMATE_NT_OFF=srvdir_guard`. The drive check and R2/R3 only with CON3; kill
//! `VMMATE_NT_OFF=srvdir_drives`. A drive name through a letter of class `free` pays one `stat` of
//! the letter's link (2.5 µs measured on the x86_64 cloud VM; docs/designs/con3-srv-shm.md §3); a
//! letter's first use in a process, or a changed root, adds a `realpath` and up to 32 `stat` calls.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

const MAX_DEPTH: usize = 32;
const PATH: usize = libc::PATH_MAX as usize;

struct Dir {
    /// the server directory and each ancestor up to `/`: (device, inode), the directory first
    ids: [(u64, u64); MAX_DEPTH],
    n: usize,
}

struct Cell(UnsafeCell<Dir>);
// SAFETY: written once by [`set`] before STATE says so, read-only after.
unsafe impl Sync for Cell {}

static DIR: Cell = Cell(UnsafeCell::new(Dir {
    ids: [(0, 0); MAX_DEPTH],
    n: 0,
}));
/// 0: not set, 1: being set, 2: set (the guard is on)
static STATE: AtomicU32 = AtomicU32::new(0);
/// CON3: the prefix's `dosdevices` directory and its ancestors (the drive check, R2 and R3).
static DOS: Cell = Cell(UnsafeCell::new(Dir {
    ids: [(0, 0); MAX_DEPTH],
    n: 0,
}));
static DOS_STATE: AtomicU32 = AtomicU32::new(0);
/// CON3: each drive letter's class for this process, with the identity of the root it was decided
/// for (a class is used only while `<prefix>/dosdevices/x:` still resolves to that root).
/// A seqlock: a writer that wins `seq` even → odd stores the fields and makes it even again; a reader
/// that sees `seq` odd or changed reclassifies instead of using a torn record. Writers never wait.
struct Letter {
    seq: AtomicU32,
    dev: AtomicU64,
    ino: AtomicU64,
    class: AtomicU8,
}

static LETTERS: [Letter; 26] = [const {
    Letter {
        seq: AtomicU32::new(0),
        dev: AtomicU64::new(0),
        ino: AtomicU64::new(0),
        class: AtomicU8::new(0),
    }
}; 26];

impl Letter {
    /// The class decided for `root`, if this letter's record is for exactly that root.
    fn get(&self, root: (u64, u64)) -> Option<u8> {
        let s = self.seq.load(Ordering::Acquire);
        if s == 0 || s & 1 != 0 {
            return None;
        }
        let (c, d, i) = (
            self.class.load(Ordering::Relaxed),
            self.dev.load(Ordering::Relaxed),
            self.ino.load(Ordering::Relaxed),
        );
        core::sync::atomic::fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == s && (d, i) == root).then_some(c)
    }

    /// Records `class` for `root` unless another thread is recording (it then records its own).
    fn set(&self, root: (u64, u64), class: u8) {
        let s = self.seq.load(Ordering::Relaxed);
        if s & 1 != 0
            || self
                .seq
                .compare_exchange(s, s.wrapping_add(1), Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        core::sync::atomic::fence(Ordering::Release);
        self.class.store(class, Ordering::Relaxed);
        self.dev.store(root.0, Ordering::Relaxed);
        self.ino.store(root.1, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Tests: the class recorded, whatever the root.
    #[cfg(test)]
    fn class(&self) -> u8 {
        self.class.load(Ordering::Acquire)
    }
}
const C_FREE: u8 = 1;
const C_ANCESTOR: u8 = 2;
const C_INSIDE: u8 = 3;

fn id_of(st: &libc::stat) -> (u64, u64) {
    (st.st_dev as i64 as u64, st.st_ino)
}

fn stat_path(p: &[u8]) -> Option<(u64, u64)> {
    // SAFETY: `p` is NUL-terminated (callers); plain stat.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        (libc::stat(p.as_ptr().cast(), &mut st) == 0).then(|| id_of(&st))
    }
}

fn dir() -> Option<&'static Dir> {
    // SAFETY: STATE 2 means DIR was filled and is never written again.
    (STATE.load(Ordering::Acquire) == 2).then(|| unsafe { &*DIR.0.get() })
}

/// Records the server directory `path` (NUL-terminated) and its ancestors. False: already set,
/// or the directory cannot be resolved.
pub fn set(path: &[u8]) -> bool {
    fill(&DIR, &STATE, path)
}

/// CON3: records the prefix's `dosdevices` directory (`dosdevices`, NUL-terminated) and its
/// ancestors. False: already set, or it cannot be resolved.
pub fn set_dosdevices(dosdevices: &[u8]) -> bool {
    fill(&DOS, &DOS_STATE, dosdevices)
}

/// Fills `cell` with `path`'s identity and its ancestors' once (`state`: 0, 1 while filling, 2).
fn fill(cell: &Cell, state: &AtomicU32, path: &[u8]) -> bool {
    if state
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let mut real = [0u8; PATH];
    // SAFETY: NUL-terminated input, a PATH-byte output buffer.
    let ok = unsafe { !libc::realpath(path.as_ptr().cast(), real.as_mut_ptr().cast()).is_null() };
    // SAFETY: the only writer, between state 1 and 2.
    let d = unsafe { &mut *cell.0.get() };
    d.n = 0;
    if ok {
        let mut len = real.iter().position(|&b| b == 0).unwrap_or(0);
        while d.n < MAX_DEPTH {
            let Some(id) = stat_path(&real[..=len]) else {
                break;
            };
            d.ids[d.n] = id;
            d.n += 1;
            if len <= 1 {
                break;
            }
            len = real[..len]
                .iter()
                .rposition(|&b| b == b'/')
                .unwrap_or(0)
                .max(1);
            real[len] = 0;
        }
    }
    let good = d.n > 0;
    state.store(if good { 2 } else { 0 }, Ordering::Release);
    good
}

fn dos() -> Option<&'static Dir> {
    // SAFETY: DOS_STATE 2 means DOS was filled and is never written again.
    (DOS_STATE.load(Ordering::Acquire) == 2).then(|| unsafe { &*DOS.0.get() })
}

/// The guard is on in this process.
fn on() -> bool {
    use crate::family::Family::File;
    let c = crate::config();
    (super::conring::server_wants(c) || c.srv_shm) && c.routes_to_rust(b"srvdir_guard", File)
}

/// CON3: the drive check and R2/R3 are on (`VMMATE_SRV_SHM=1`; kill `VMMATE_NT_OFF=srvdir_drives`).
fn drives_on() -> bool {
    use crate::family::Family::File;
    let c = crate::config();
    on() && c.srv_shm && c.routes_to_rust(b"srvdir_drives", File)
}

/// ntdll, at start (after [`vmm_srvdir_set`]): the prefix (`config_dir`, NUL-terminated; NULL:
/// none), whose `dosdevices` directory Wine's file APIs may then neither enter nor change.
///
/// # Safety
/// `config_dir` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srvdir_prefix(config_dir: *const libc::c_char) {
    if config_dir.is_null() || dir().is_none() || !drives_on() {
        return;
    }
    // SAFETY: the caller's NUL-terminated string.
    let s = unsafe { core::ffi::CStr::from_ptr(config_dir) }.to_bytes();
    const TAIL: &[u8] = b"/dosdevices\0";
    if s.is_empty() || s.len() + TAIL.len() > PATH {
        return;
    }
    let mut buf = [0u8; PATH];
    buf[..s.len()].copy_from_slice(s);
    buf[s.len()..s.len() + TAIL.len()].copy_from_slice(TAIL);
    set_dosdevices(&buf[..s.len() + TAIL.len()]);
}

/// ntdll, at start: the server directory (NUL-terminated; NULL: none).
///
/// # Safety
/// `path` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srvdir_set(path: *const libc::c_char) {
    if path.is_null() || !on() {
        return;
    }
    // SAFETY: the caller's NUL-terminated string.
    let s = unsafe { core::ffi::CStr::from_ptr(path) };
    set(s.to_bytes_with_nul());
}

/// Whether the absolute Unix path `p` (NUL-terminated) resolves to the server directory or below;
/// with the drive check (CON3) also to the prefix's `dosdevices` or below (R2), or names an
/// existing entry of `dosdevices` whose last component ends with `:` (R3, a drive link: its
/// `realpath` follows the link, so its parent is what is checked).
pub fn refused_path(p: &[u8]) -> bool {
    refused(p, true)
}

fn refused(p: &[u8], r3: bool) -> bool {
    let Some(d) = dir() else {
        return false;
    };
    let dos = dos();
    let len = p.iter().position(|&b| b == 0).unwrap_or(p.len());
    if len == 0 || len >= PATH || p[0] != b'/' {
        return false;
    }
    let mut buf = [0u8; PATH];
    buf[..len].copy_from_slice(&p[..len]);
    // the deepest existing ancestor: what does not exist yet cannot be a symlink, but a missing
    // component before a ".." could hide where the name goes: refuse such names outright
    let mut end = len;
    let mut real = [0u8; PATH];
    if r3
        && let Some(x) = dos
        && p[..len].ends_with(b":")
        && is_drive_link(&buf, len, x)
    {
        return true;
    }
    loop {
        buf[end] = 0;
        // SAFETY: NUL-terminated input, a PATH-byte output buffer.
        if unsafe { !libc::realpath(buf.as_ptr().cast(), real.as_mut_ptr().cast()).is_null() } {
            break;
        }
        let Some(cut) = buf[..end].iter().rposition(|&b| b == b'/') else {
            return false;
        };
        if buf[cut + 1..end] == *b".." {
            return true;
        }
        if cut == 0 {
            return false;
        }
        end = cut;
    }
    // the deepest existing one and each ancestor: one of them the server directory? A path whose
    // deepest existing directory is on another device than the server directory is not below it
    // (that would need a mount inside the server directory): one stat (font scans of
    // \??\unix\System\Library\Fonts pay only that)
    let mut n = real.iter().position(|&b| b == 0).unwrap_or(0);
    let dos_id = dos.map(|x| x.ids[0]);
    if stat_path(&real[..=n])
        .is_none_or(|id| id.0 != d.ids[0].0 && dos_id.is_none_or(|x| id.0 != x.0))
    {
        return false;
    }
    for _ in 0..MAX_DEPTH {
        let id = stat_path(&real[..=n]);
        if id == Some(d.ids[0]) || (id.is_some() && id == dos_id) {
            return true;
        }
        if n <= 1 {
            break;
        }
        n = real[..n]
            .iter()
            .rposition(|&b| b == b'/')
            .unwrap_or(0)
            .max(1);
        real[n] = 0;
    }
    false
}

/// R3: `buf[..len]` names something that exists and whose parent directory is `dosdevices`.
fn is_drive_link(buf: &[u8; PATH], len: usize, dos: &Dir) -> bool {
    let Some(cut) = buf[..len].iter().rposition(|&b| b == b'/') else {
        return false;
    };
    let mut parent = [0u8; PATH];
    parent[..cut.max(1)].copy_from_slice(&buf[..cut.max(1)]);
    let mut name = [0u8; PATH];
    name[..len].copy_from_slice(&buf[..len]);
    // SAFETY: a NUL-terminated path (`name` is zero beyond len) and a plain-data stat buffer.
    let exists = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        libc::lstat(name.as_ptr().cast(), &mut st) == 0
    };
    exists && stat_path(&parent[..=cut.max(1)]) == Some(dos.ids[0])
}

/// Whether name `rel` (NUL-terminated, relative, as ntdll resolved it: `./a/b`) under the
/// directory open as `root_fd` resolves to the server directory or below. Only a root that is the
/// server directory or one of its ancestors is looked at further (one `fstat` otherwise).
pub fn refused_at(root_fd: i32, rel: &[u8]) -> bool {
    let Some(d) = dir() else {
        return false;
    };
    // a reparse point resolved under the root leaves an absolute name (its root no longer applies)
    if rel.first() == Some(&b'/') {
        return refused_path(rel);
    }
    // SAFETY: plain fstat.
    let root = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(root_fd, &mut st) != 0 {
            return false;
        }
        id_of(&st)
    };
    let dos = dos();
    if !d.ids[..d.n].contains(&root) && dos.is_none_or(|x| !x.ids[..x.n].contains(&root)) {
        return false;
    }
    if root == d.ids[0] || dos.is_some_and(|x| root == x.ids[0]) {
        return true;
    }
    let mut full = [0u8; PATH];
    let Some(n) = fd_path(root_fd, &mut full) else {
        return true;
    };
    let rel_len = rel.iter().position(|&b| b == 0).unwrap_or(rel.len());
    let rel = rel[..rel_len].strip_prefix(b".").unwrap_or(&rel[..rel_len]);
    let rel = rel.strip_prefix(b"/").unwrap_or(rel);
    if n + 1 + rel.len() >= PATH {
        return true;
    }
    full[n] = b'/';
    full[n + 1..n + 1 + rel.len()].copy_from_slice(rel);
    full[n + 1 + rel.len()] = 0;
    refused_path(&full)
}

/// The path of an open directory (macOS F_GETPATH, Linux /proc): its length in `out`.
fn fd_path(fd: i32, out: &mut [u8; PATH]) -> Option<usize> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: F_GETPATH writes at most MAXPATHLEN (PATH) bytes.
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, out.as_mut_ptr()) } != 0 {
            return None;
        }
        out.iter().position(|&b| b == 0)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut link = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0";
        let mut num = [0u8; 20];
        let d = crate::shm::dec(fd as u64, &mut num);
        link[14..14 + d.len()].copy_from_slice(d);
        // SAFETY: NUL-terminated link path, a PATH-byte buffer.
        let n = unsafe { libc::readlink(link.as_ptr().cast(), out.as_mut_ptr().cast(), PATH - 1) };
        (n > 0).then_some(n as usize)
    }
}

/// ntdll, a Unix-namespace name (`\??\unix\...`, the `unix` DOS device): 1 to refuse it.
///
/// # Safety
/// `name` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srvdir_refused(name: *const libc::c_char) -> i32 {
    if name.is_null() || dir().is_none() {
        return 0;
    }
    // SAFETY: the caller's NUL-terminated string.
    refused_path(unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes_with_nul()) as i32
}

/// ntdll, a name relative to the directory open as `root_fd`: 1 to refuse it.
///
/// # Safety
/// `name` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srvdir_refused_at(root_fd: i32, name: *const libc::c_char) -> i32 {
    if name.is_null() || dir().is_none() {
        return 0;
    }
    // SAFETY: the caller's NUL-terminated string.
    refused_at(
        root_fd,
        unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes_with_nul(),
    ) as i32
}

/// CON3: whether a name Wine resolved through a `dosdevices` entry is refused: `name` is
/// `<prefix>/dosdevices/<entry>[/...]`, `end` the offset just past `<entry>`. A drive letter's
/// root is resolved by path on every call (one `stat` of `<prefix>/dosdevices/x:`, as Wine's own
/// open resolves it), and its class is reused only while that root keeps the identity it was
/// decided for: a prefix, `drive_c` or drive target renamed away and replaced is a new
/// root and is classified afresh. Any other entry is checked per name. A name of another shape (a reparse point replaced it; the
/// call that resolved it checked it) is left alone.
pub fn drive_refused(name: &[u8], end: usize) -> bool {
    if dos().is_none() || end >= name.len() || !matches!(name[end], 0 | b'/') {
        return false;
    }
    let Some(cut) = name[..end].iter().rposition(|&b| b == b'/') else {
        return false;
    };
    if cut + 1 == end || !name[..cut].ends_with(b"/dosdevices") || end >= PATH {
        return false;
    }
    let entry = &name[cut + 1..end];
    let letter = match entry {
        [l, b':'] if l.is_ascii_alphabetic() => (l.to_ascii_lowercase() - b'a') as usize,
        _ => return refused_path(name),
    };
    let mut link = [0u8; PATH];
    link[..end].copy_from_slice(&name[..end]);
    let Some(root) = stat_path(&link[..=end]) else {
        return refused_path(name);
    };
    let class = match LETTERS[letter].get(root) {
        Some(c) => c,
        None => {
            let class = if refused(&link[..=end], false) {
                C_INSIDE
            } else if [dir(), dos()]
                .into_iter()
                .flatten()
                .any(|d| d.ids[1..d.n].contains(&root))
            {
                C_ANCESTOR
            } else {
                C_FREE
            };
            LETTERS[letter].set(root, class);
            class
        }
    };
    match class {
        C_FREE => false,
        C_INSIDE => true,
        _ => refused_path(name),
    }
}

/// ntdll, a name resolved through the `dosdevices` entry ending at `end` (a drive letter, `unc`,
/// ...): 1 to refuse it.
///
/// # Safety
/// `name` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srvdir_drive_refused(name: *const libc::c_char, end: u32) -> i32 {
    if name.is_null() || dos().is_none() {
        return 0;
    }
    // SAFETY: the caller's NUL-terminated string.
    drive_refused(
        unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes_with_nul(),
        end as usize,
    ) as i32
}

/// CON-rename (con4-srv-shm.md §8): whether a rename whose source is the open file
/// `fd` is refused: the source is the server directory, `dosdevices`, or an ancestor of either.
/// Moving such a directory (`.wine-<uid>` into `drive_c`) would put the server directory under a
/// drive whose root keeps its identity, so the letter's cached class (free) stays right about the
/// root and wrong about what is now below it. Identity is the descriptor's own (fstat): a name
/// can be respelled, the open directory cannot. On with the drive check.
pub fn rename_refused(fd: i32) -> bool {
    if fd < 0 || !rename_wanted() {
        return false;
    }
    // SAFETY: a zeroed stat buffer, then a plain fstat of the caller's descriptor.
    let id = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return false;
        }
        id_of(&st)
    };
    [dir(), dos()]
        .into_iter()
        .flatten()
        .any(|d| d.ids[..d.n].contains(&id))
}

/// The rename check has something to check: the drive check is on and the prefix is known.
fn rename_wanted() -> bool {
    dos().is_some() && dir().is_some()
}

/// ntdll's NtSetInformationFile (FileRenameInformation and its Ex form): 1 when renames need the
/// source's descriptor checked ([`vmm_srvdir_rename_refused`]). 0 without `VMMATE_SRV_SHM=1` (or
/// with `VMMATE_NT_OFF=srvdir_drives`): no descriptor is asked for, so nothing changes.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srvdir_rename_wanted() -> i32 {
    rename_wanted() as i32
}

/// ntdll, a rename whose source is the open file `fd` (the handle's Unix descriptor): 1 to
/// refuse it (STATUS_ACCESS_DENIED), see [`rename_refused`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srvdir_rename_refused(fd: i32) -> i32 {
    rename_refused(fd) as i32
}

#[cfg(test)]
mod tests;
