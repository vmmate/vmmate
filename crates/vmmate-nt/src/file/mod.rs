// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K4: file I/O in the process (docs/designs/k4-file-io.md), family FILE.
//!
//! K4.1 (engine patch 0070):
//! - `NtSetInformationFile(FileBasicInformation)` takes Windows' hidden attribute from the bit
//!   cached with the descriptor at the open (`obj::slots::ST_HIDDEN`) instead of asking the server
//!   for the Unix name;
//! - `NtQueryDirectoryFile` keeps the listing of a directory this process opened itself in a
//!   process-local cache keyed by handle generation (shared with the handle's in-process
//!   duplicates) instead of asking the server for a cache entry.
//!
//! K4.2 (same patch): a console write (`IOCTL_CONDRV_WRITE_CONSOLE`/`_WRITE_FILE`, NtWriteFile on
//! a screen buffer) with no event, APC or completion context asks the server to complete it at
//! once and hand the data to conhost behind it (`VMM_REQ_NOWAIT`): the writer does not wait for
//! conhost, and consecutive writes still waiting in conhost's queue travel as one.
//!
//! K4.3-wide (engine patch 0089, lane number; [`open`], [`share`]): plain files and directories
//! opened, renamed and linked in the process, registered with the server through the view queue.
//!
//! K4.6 (engine patch 0187; [`open`]): new plain files and directories created in the
//! process (`FILE_CREATE`, and `FILE_OPEN_IF` / `FILE_OVERWRITE_IF` / `FILE_SUPERSEDE` of a name that
//! does not exist), registered exactly as K4.3's opens.
//!
//! K4b slice 1 (engine patch 0207, lane number; [`pipeio`]): server I/O that finishes at once is
//! finished in its own request (no `select` for it), and console calls on a pipe handle are
//! answered from the handle mirror.
//!
//! K7a (engine patch `engine/patches-lane/0001`; [`pipeio`]): the same console codes on a
//! plain file or a Unix device (`NUL`) handle, answered from the mirror (opt-in `file_condrv`).
//!
//! INST1 part 1 (engine patch `engine/patches-arm64ec/0061`; [`inst`]): the per-file path of an
//! installer (`VMMATE_INSTALL_FAST`, unset = `files` since r2): `FileBasicInformation` with attributes 0 leaves
//! the attributes alone, no `fchmod` to the mode a file has, and the name lookup's `fstatat` of a new
//! file's directory spares K4.6 its parent `stat` and the lookup its volume query.
//!
//! Switches: `VMMATE_NT_FILE=0` (the family), `VMMATE_NT_ON=file_inproc` (explicit token,
//! wildcards ignored: turns on the [`crate::config::FILE_INPROC`] group — `local_open`,
//! `local_link`, `local_create`, `local_overwrite`, `dir_cache`, `hidden_bit`, `console_batch`,
//! `pipe_condrv`, and with `console_batch` also `console_mode` and the client's `conring` — all
//! off by default), `VMMATE_NT_OFF=file_inproc|<name>|create_keep|console_mode|io_done|io_vec`,
//! `VMMATE_NT_ON=file_condrv|io_skip|io_hints` (opt-in; `io_done` and `io_vec` are on by
//! default), `VMMATE_NT_VERIFY=FILE` (each answer is also asked of the server and compared).

pub mod conring;
pub mod console;
pub mod inst;
pub mod open;
pub mod pipeio;
pub mod share;
pub mod srvguard;
pub mod volspace;

pub mod alloc;
pub mod hostpipe;
pub mod lease;
pub mod npipe;

use crate::family::Family;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Features (`VMM_FILE_*` in vmmate_nt.h).
pub const FILE_HIDDEN_BIT: u32 = 1;
pub const FILE_DIR_CACHE: u32 = 2;
pub const FILE_CONSOLE_NOWAIT: u32 = 4;
/// K4.3-wide: opens in the process (needs the handle pool and the view queue at run time).
pub const FILE_LOCAL_OPEN: u32 = 8;
/// K4.3-wide: renames and links to new names in the process.
pub const FILE_LOCAL_LINK: u32 = 16;
/// K4.6: new files and directories created in the process (needs K4.3's local opens).
pub const FILE_LOCAL_CREATE: u32 = 32;
/// K4.5: a console screen buffer's GET_MODE answered from the server's published table.
pub const FILE_CONSOLE_MODE: u32 = 64;
pub const FILE_VERIFY: u32 = 0x100;
/// K4.6 test switch (`VMMATE_NT_OFF=create_keep`): every name made in the process is opened by
/// the request path afterwards (the fallback after a creation that is not kept).
pub const FILE_CREATE_FALLBACK: u32 = 0x200;
/// K4.6 step 3: overwrites of an existing plain file in the process (needs K4.3's local opens).
pub const FILE_LOCAL_OVERWRITE: u32 = 0x400;
/// K4b: server I/O finished in its own request (`VMM_REQ_IODONE`).
pub const FILE_IO_DONE: u32 = 0x800;
/// K4b: console codes on a pipe end answered from the handle mirror.
pub const FILE_PIPE_CONDRV: u32 = 0x1000;
/// K7a: console codes on a plain file or a Unix device (`NUL`) answered from the handle mirror.
pub const FILE_FILE_CONDRV: u32 = 0x2000;
/// CON1: console writes through the console's shared ring ([`conring`]; `VMMATE_CON_RING=1`,
/// needs K4.2's `console_batch` and K4.5's `console_mode`).
pub const FILE_CONSOLE_RING: u32 = 0x4000;
/// IO1 (OPT-PLAT-SYS, `VMMATE_NT_ON=io_skip`, default off): an overlapped read or write of a plain
/// file that Wine served synchronously returns STATUS_SUCCESS with no completion request when the
/// handle set FILE_SKIP_COMPLETION_PORT_ON_SUCCESS (`VMM_FD_SKIP_PORT` in the descriptor cache),
/// Windows' answer for a fast-I/O completion; without it Wine fakes STATUS_PENDING and posts the
/// packet through the server (`add_fd_completion`, one round trip).
pub const FILE_IO_SKIP: u32 = 0x8000;
/// OPT-PLAT-SYS (`VMMATE_NT_ON=io_hints`, default off): a plain file's FILE_NO_INTERMEDIATE_BUFFERING,
/// FILE_RANDOM_ACCESS and FILE_SEQUENTIAL_ONLY become F_NOCACHE / F_RDAHEAD on its descriptor
/// ([`crate::io::hints`]). Off by default: an unbuffered asset read misses the cache on a warm
/// relaunch, as on Windows but not in Wine, so it needs a cold and a warm launch A/B before a flip.
pub const FILE_IO_HINTS: u32 = 0x1_0000;
/// Engine patch arm64ec/0076 (on by default, `VMMATE_NT_OFF=io_vec`): NtReadFileScatter /
/// NtWriteFileGather with an explicit offset move up to 64 pages per `preadv` / `pwritev`
/// ([`crate::io::vec`]) instead of one system call per page.
pub const FILE_IO_VEC: u32 = 0x2_0000;
const DECIDED: u32 = 0x8000_0000;

static FEATURES: AtomicU32 = AtomicU32::new(0);

/// Counters (printed with the OBJ ones at exit).
pub mod ctr {
    pub const HIDDEN_LOCAL: usize = 0;
    pub const HIDDEN_SERVER: usize = 1;
    pub const DIR_LOCAL: usize = 2;
    pub const DIR_SERVER: usize = 3;
    pub const VERIFY: usize = 4;
    pub const VDIFF: usize = 5;
    pub const CONSOLE_NOWAIT: usize = 6;
    pub const CONSOLE_WAITED: usize = 7;
    /// K4.3's census: successful create_file opens by what a local open could take
    pub const OPEN_FILE_LOCAL: usize = 8;
    pub const OPEN_FILE_NODELSHARE: usize = 9;
    pub const OPEN_FILE_OTHER: usize = 10;
    pub const OPEN_DIR_LOCAL: usize = 11;
    pub const OPEN_DIR_OTHER: usize = 12;
    pub const OPEN_OTHER: usize = 13;
    /// K4.3-wide: opens done here, and why others took the request path
    pub const OPEN_LOCAL: usize = 14;
    pub const OPEN_LOCAL_ARGS: usize = 15;
    pub const OPEN_LOCAL_FILE: usize = 16;
    pub const OPEN_LOCAL_EARLY: usize = 17;
    pub const OPEN_LOCAL_NOPOOL: usize = 18;
    pub const OPEN_LOCAL_BUSY: usize = 19;
    pub const OPEN_LOCAL_FENCE: usize = 20;
    pub const OPEN_LOCAL_SHARING: usize = 21;
    pub const OPEN_LOCAL_UNLINK: usize = 22;
    pub const RENAME_LOCAL: usize = 23;
    pub const LINK_LOCAL: usize = 24;
    pub const RENAME_SERVER: usize = 25;
    /// a conflict that waited for the server to apply this process's queued closes
    pub const OPEN_LOCAL_DRAINED: usize = 26;
    /// verify mode: the server refused a predicted open for an open made after the prediction
    pub const VRACED: usize = 27;
    /// K4.5: GET_MODE answered here, and ones that went to the server (mode not published, the
    /// handle's options not learnt yet, another handle type)
    pub const CONSOLE_MODE_LOCAL: usize = 28;
    pub const CONSOLE_MODE_SERVER: usize = 29;
    /// K4.6: creations done here; ones that created the name and then took the request path
    /// (the request opens the new file); names that existed (the request path decides); creations
    /// refused before anything was made (the server's umask differs or is unknown, a file system
    /// the server does not cache descriptors of)
    pub const CREATE_LOCAL: usize = 30;
    pub const CREATE_LOCAL_FALLBACK: usize = 31;
    pub const CREATE_LOCAL_EXISTS: usize = 32;
    pub const CREATE_LOCAL_REFUSED: usize = 33;
    /// K4.6 step 3: overwrites of an existing file done here; ones left to the request path
    /// because a handle that could map the file exists (Wine's USER_MAPPED_FILE rule) or the
    /// truncate failed
    pub const OVERWRITE_LOCAL: usize = 34;
    pub const OVERWRITE_LOCAL_HELD: usize = 35;
    /// K4.6: creations whose slot went stale before their counts were added (request path)
    pub const CREATE_LOCAL_STALE: usize = 36;
    /// K4b: console codes answered here for a pipe end; flagged I/O the server finished in its
    /// request, that came back with a wait handle (still running, or an alertable handle), or with
    /// neither (an error, or overlapped I/O still pending)
    pub const PIPE_CONDRV_LOCAL: usize = 37;
    pub const IO_DONE: usize = 38;
    pub const IO_WAITED: usize = 39;
    pub const IO_OTHER: usize = 40;
    /// K7a: console codes answered here for a plain file / a Unix device (`NUL`)
    pub const FILE_CONDRV_LOCAL: usize = 41;
    pub const DEV_CONDRV_LOCAL: usize = 42;
    /// CON1 ([`super::conring`]): writes put in the ring; writes on a ring console that took the
    /// synchronous request path (ring full, too long, options not learnt, a barrier); doorbells
    /// sent; entries conhost took from the ring; server requests conhost held back behind
    /// committed entries; entries left uncommitted over a second; conhost waits with an empty ring
    pub const CONRING_WRITE: usize = 43;
    pub const CONRING_SYNC: usize = 44;
    pub const CONRING_BELL: usize = 45;
    pub const CONRING_SERVED: usize = 46;
    pub const CONRING_STASH: usize = 47;
    pub const CONRING_STUCK: usize = 48;
    pub const CONRING_SLEEP: usize = 49;
    pub const N: usize = 50;
    pub const NAMES: [&str; N] = [
        "hidden-local",
        "hidden-server",
        "dir-local",
        "dir-server",
        "file-verified",
        "file-vdiff",
        "console-nowait",
        "console-waited",
        "open-file-local",
        "open-file-nodelshare",
        "open-file-other",
        "open-dir-local",
        "open-dir-other",
        "open-other",
        "open-local",
        "open-local-args",
        "open-local-file",
        "open-local-early",
        "open-local-nopool",
        "open-local-busy",
        "open-local-fence",
        "open-local-sharing",
        "open-local-unlink",
        "rename-local",
        "link-local",
        "rename-server",
        "open-local-drained",
        "file-vraced",
        "console-mode-local",
        "console-mode-server",
        "create-local",
        "create-local-fallback",
        "create-local-exists",
        "create-local-refused",
        "overwrite-local",
        "overwrite-local-held",
        "create-local-stale",
        "pipe-condrv-local",
        "io-done",
        "io-waited",
        "io-other",
        "file-condrv-local",
        "dev-condrv-local",
        "conring-write",
        "conring-sync",
        "conring-bell",
        "conring-served",
        "conring-stash",
        "conring-stuck",
        "conring-sleep",
    ];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

pub(crate) fn bump(which: usize) {
    if which < ctr::N {
        COUNTERS[which].fetch_add(1, Ordering::Relaxed);
    }
}

/// Decides the features from the configuration and the OBJ features (pure; tested).
pub fn decide(cfg: &crate::config::Config, obj: u32) -> u32 {
    // the cached descriptor and its bits are K2's: nothing without the OBJ family's mirror
    let on = |name: &[u8]| cfg.routes_to_rust(name, Family::File);
    // K4b's finished-in-its-request I/O needs no mirror. On by default since NPIPE (the VSCodium
    // renderer crash is baseline, config.rs DEFAULT_ON); off with the NPIPE kill switch too
    let io_done = if cfg.npipe_inproc && cfg.opted_in(b"io_done", Family::File) {
        FILE_IO_DONE
    } else {
        0
    };
    // the hints need no mirror: they apply to a descriptor as it is cached
    let io_done = io_done
        | if cfg.opted_in(b"io_hints", Family::File) {
            FILE_IO_HINTS
        } else {
            0
        };
    if obj & crate::obj::OBJ_MIRROR == 0 {
        return io_done;
    }
    let mut f = io_done;
    // the skip bit lives in the descriptor cache, so it needs the mirror's cache
    if obj & crate::obj::OBJ_CACHE != 0 && cfg.opted_in(b"io_skip", Family::File) {
        f |= FILE_IO_SKIP;
    }
    if cfg.file_inproc(b"pipe_condrv") {
        f |= FILE_PIPE_CONDRV;
    }
    // K7a: opt-in until its Wine-test and verify A/B are on a board
    if cfg.opted_in(b"file_condrv", Family::File) {
        f |= FILE_FILE_CONDRV;
    }
    if cfg.file_inproc(b"hidden_bit") {
        f |= FILE_HIDDEN_BIT;
    }
    if cfg.file_inproc(b"dir_cache") {
        f |= FILE_DIR_CACHE;
    }
    if cfg.file_inproc(b"console_batch") {
        f |= FILE_CONSOLE_NOWAIT;
    }
    // K4.3-wide: the descriptor cache holds what is opened here
    if obj & crate::obj::OBJ_CACHE != 0 && cfg.file_inproc(b"local_open") {
        f |= FILE_LOCAL_OPEN;
    }
    if obj & crate::obj::OBJ_CACHE != 0 && cfg.file_inproc(b"local_link") {
        f |= FILE_LOCAL_LINK;
    }
    // K4.6: a creation is registered as a K4.3 open
    if f & FILE_LOCAL_OPEN != 0 && cfg.file_inproc(b"local_create") {
        f |= FILE_LOCAL_CREATE;
        if !on(b"create_keep") {
            f |= FILE_CREATE_FALLBACK;
        }
    }
    if f & FILE_LOCAL_OPEN != 0 && cfg.file_inproc(b"local_overwrite") {
        f |= FILE_LOCAL_OVERWRITE;
    }
    // the mode query is K4.2's flagged one, answered here instead of by the server
    if f & FILE_CONSOLE_NOWAIT != 0 && on(b"console_mode") {
        f |= FILE_CONSOLE_MODE;
    }
    // CON1: off by default with `console_batch` (`VMMATE_NT_ON=file_inproc`); a ring write's IOSB
    // takes K4.5's learnt options
    if f & FILE_CONSOLE_MODE != 0 && conring::server_wants(cfg) {
        f |= FILE_CONSOLE_RING;
    }
    if f & (FILE_HIDDEN_BIT
        | FILE_DIR_CACHE
        | FILE_LOCAL_OPEN
        | FILE_LOCAL_LINK
        | FILE_LOCAL_CREATE
        | FILE_LOCAL_OVERWRITE
        | FILE_CONSOLE_MODE
        | FILE_PIPE_CONDRV
        | FILE_FILE_CONDRV)
        != 0
        && cfg.verifies(b"NtSetInformationFile", Family::File)
    {
        f |= FILE_VERIFY;
    }
    f
}

/// [`FILE_IO_VEC`] unless `VMMATE_NT_OFF=io_vec` (or the File family, or vmmate-nt, is off). It
/// needs no mirror; kept out of [`decide`] so the K4 feature sets stay as they were.
pub fn io_vec(cfg: &crate::config::Config) -> u32 {
    if cfg.routes_to_rust(b"io_vec", Family::File) {
        FILE_IO_VEC
    } else {
        0
    }
}

/// The process's K4 features (decided on first use, after the OBJ features).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_file_features() -> u32 {
    let f = FEATURES.load(Ordering::Relaxed);
    if f & DECIDED != 0 {
        return f & !DECIDED;
    }
    let decided = crate::obj::decided();
    let f = decide(crate::config(), crate::obj::features()) | io_vec(crate::config());
    if decided {
        FEATURES.store(f | DECIDED, Ordering::Relaxed);
    }
    f
}

/// Access a local open could grant without the server: reading data, attributes, EAs and the
/// security descriptor, executing / traversing, waiting (generic read and execute included).
const READ_LIKE: u32 =
    0x0001 | 0x0008 | 0x0020 | 0x0080 | 0x0002_0000 | 0x0010_0000 | 0x8000_0000 | 0x2000_0000;
const FILE_OPEN: u32 = 1;
const FILE_DELETE_ON_CLOSE: u32 = 0x1000;
const SHARE_ALL: u32 = 7;

/// K4.3's census class of a successful open (`ty`: the server's fd type, 1 file, 2 directory).
pub fn open_class(ty: u32, access: u32, sharing: u32, disposition: u32, options: u32) -> usize {
    let plain =
        disposition == FILE_OPEN && options & FILE_DELETE_ON_CLOSE == 0 && access & !READ_LIKE == 0;
    match ty {
        1 if plain && sharing & SHARE_ALL == SHARE_ALL => ctr::OPEN_FILE_LOCAL,
        1 if plain && sharing & 3 == 3 => ctr::OPEN_FILE_NODELSHARE,
        1 => ctr::OPEN_FILE_OTHER,
        2 if plain && sharing & SHARE_ALL == SHARE_ALL => ctr::OPEN_DIR_LOCAL,
        2 => ctr::OPEN_DIR_OTHER,
        _ => ctr::OPEN_OTHER,
    }
}

/// Counts a successful create_file for K4.3's census (patch 0070 calls it after the open).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_file_open_seen(
    ty: u32,
    access: u32,
    sharing: u32,
    disposition: u32,
    options: u32,
) {
    COUNTERS[open_class(ty, access, sharing, disposition, options)].fetch_add(1, Ordering::Relaxed);
}

/// Counts a K4 event (`what`: `ctr::*`); for `ctr::VERIFY`, `same` 0 records a difference.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_file_count(what: u32, same: i32) {
    let w = what as usize;
    if w < ctr::N {
        COUNTERS[w].fetch_add(1, Ordering::Relaxed);
    }
    if w == ctr::VERIFY && same == 0 {
        COUNTERS[ctr::VDIFF].fetch_add(1, Ordering::Relaxed);
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            crate::log::line(format_args!("verify file: a difference"));
        }
    }
}

// ---------------------------------------------------------------- K4.3-wide, wineserver side

/// The wineserver formats the files area when local opens or links may be used (the server's
/// environment carries the same switches as the processes').
pub fn server_wants_area() -> bool {
    let c = crate::config();
    c.routes_to_rust(b"local_open", Family::File)
        || c.routes_to_rust(b"local_link", Family::File)
        || c.routes_to_rust(b"console_mode", Family::File)
}

pub fn server_attach(p: *mut u8) {
    open::attach_server(p);
}

pub fn server_record_dropped(region: usize, rec: &crate::section::views::Rec) {
    open::record_dropped(region, rec);
}

pub fn server_region_gone(region: usize) {
    open::region_gone(region);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn open_classes() {
        // FindFirstFile's directory open, a read-only file open, a writer, a create
        let list = 0x0010_0001;
        assert_eq!(
            open_class(2, list, 7, FILE_OPEN, 0x4021),
            ctr::OPEN_DIR_LOCAL
        );
        assert_eq!(
            open_class(1, 0x8010_0080, 7, FILE_OPEN, 0x20),
            ctr::OPEN_FILE_LOCAL
        );
        assert_eq!(
            open_class(1, 0x8010_0080, 3, FILE_OPEN, 0x20),
            ctr::OPEN_FILE_NODELSHARE
        );
        assert_eq!(
            open_class(1, 0x4000_0000, 7, FILE_OPEN, 0x20),
            ctr::OPEN_FILE_OTHER
        );
        assert_eq!(open_class(1, 0x8000_0000, 7, 2, 0), ctr::OPEN_FILE_OTHER);
        assert_eq!(
            open_class(1, 0x8000_0000, 7, FILE_OPEN, FILE_DELETE_ON_CLOSE),
            ctr::OPEN_FILE_OTHER
        );
        assert_eq!(
            open_class(2, 0x0001_0000, 7, FILE_OPEN, 0),
            ctr::OPEN_DIR_OTHER
        );
        assert_eq!(open_class(5, 0x8000_0000, 7, FILE_OPEN, 0), ctr::OPEN_OTHER);
    }

    #[test]
    fn io_vec_is_on_with_a_kill_switch() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            Config::from_env(&|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes()))
        };
        assert_eq!(io_vec(&cfg(&[])), FILE_IO_VEC);
        assert_eq!(io_vec(&cfg(&[("VMMATE_NT_OFF", "io_vec")])), 0);
        assert_eq!(io_vec(&cfg(&[("VMMATE_NT_FILE", "0")])), 0);
        assert_eq!(io_vec(&cfg(&[("VMMATE_NT", "0")])), 0);
        assert_eq!(
            decide(&cfg(&[]), 0) & FILE_IO_VEC,
            0,
            "decide's sets are unchanged"
        );
    }

    #[test]
    fn features_from_switches() {
        use crate::config::FILE_INPROC_SWITCH;
        // the console ring and NPIPE (io_done) are on by default, and the in-process file group
        // is switched on here so every individual switch case is exercised; these cases name
        // VMMATE_CON_RING / VMMATE_NPIPE_INPROC when they are about them, and run with them off
        // otherwise
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            Config::from_env(&|k| {
                vars.iter()
                    .find(|v| v.0 == k)
                    .map(|v| v.1.as_bytes())
                    .or_else(|| {
                        (k == "VMMATE_CON_RING" && !vars.iter().any(|v| v.0.ends_with("_CON_RING")))
                            .then_some(&b"0"[..])
                    })
                    .or_else(|| {
                        (k == "VMMATE_NPIPE_INPROC"
                            && !vars.iter().any(|v| v.0.ends_with("_NPIPE_INPROC")))
                        .then_some(&b"0"[..])
                    })
            })
            .with_on(FILE_INPROC_SWITCH)
        };
        assert_ne!(
            decide(
                &Config::from_env(&|_| None).with_on(FILE_INPROC_SWITCH),
                crate::obj::OBJ_MIRROR
            ) & FILE_IO_DONE,
            0,
            "io_done is on by default since NPIPE"
        );
        let m = crate::obj::OBJ_MIRROR | crate::obj::OBJ_CACHE;
        assert_ne!(
            decide(&Config::from_env(&|_| None).with_on(FILE_INPROC_SWITCH), m) & FILE_CONSOLE_RING,
            0,
            "the console ring is on with file_inproc"
        );
        let all = FILE_HIDDEN_BIT
            | FILE_DIR_CACHE
            | FILE_CONSOLE_NOWAIT
            | FILE_LOCAL_OPEN
            | FILE_LOCAL_LINK
            | FILE_LOCAL_CREATE
            | FILE_LOCAL_OVERWRITE
            | FILE_CONSOLE_MODE
            | FILE_PIPE_CONDRV;
        let k4b = FILE_PIPE_CONDRV;
        let default_on = Config::default().with_on(FILE_INPROC_SWITCH);
        assert_eq!(
            decide(&default_on, m),
            all,
            "no io_done without NPIPE (Config::default() has the kill switch's value off)"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NPIPE_INPROC", "1")]), m),
            all | FILE_IO_DONE,
            "io_done is on by default since NPIPE"
        );
        assert_eq!(decide(&cfg(&[]), m), all, "the NPIPE kill switch");
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_NPIPE_INPROC", "1"), ("VMMATE_NT_OFF", "io_done")]),
                m
            ),
            all
        );
        assert_eq!(
            decide(&default_on, crate::obj::OBJ_CACHE),
            0,
            "no mirror, no K4.1"
        );
        let io = cfg(&[("VMMATE_NT_ON", "io_done"), ("VMMATE_NPIPE_INPROC", "1")]);
        assert_eq!(decide(&io, m), all | FILE_IO_DONE);
        let opt = cfg(&[("VMMATE_NT_ON", "io_skip,io_hints")]);
        assert_eq!(decide(&opt, m), all | FILE_IO_SKIP | FILE_IO_HINTS);
        assert_eq!(
            decide(&opt, 0),
            FILE_IO_HINTS,
            "the hints need no mirror, the skip bit needs its cache"
        );
        assert_eq!(
            decide(&io, crate::obj::OBJ_CACHE),
            FILE_IO_DONE,
            "K4b's io_done needs no mirror"
        );
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_NT_ON", "io_done"), ("VMMATE_NT_OFF", "io_done")]),
                m
            ),
            all
        );
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_NT_ON", "io_done"), ("VMMATE_NT_FILE", "0")]),
                m
            ),
            0
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "pipe_condrv")]), m),
            all & !FILE_PIPE_CONDRV
        );
        let fc = cfg(&[("VMMATE_NT_ON", "file_condrv")]);
        assert_eq!(
            decide(&fc, m),
            all | FILE_FILE_CONDRV,
            "file_condrv is opt-in"
        );
        assert_eq!(
            decide(&fc, crate::obj::OBJ_CACHE),
            0,
            "file_condrv needs the mirror"
        );
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_NT_ON", "file_condrv"), ("VMMATE_NT_FILE", "0")]),
                m
            ),
            0
        );
        assert_eq!(
            decide(
                &cfg(&[
                    ("VMMATE_NT_ON", "file_condrv"),
                    ("VMMATE_NT_VERIFY", "FILE")
                ]),
                m
            ) & (FILE_FILE_CONDRV | FILE_VERIFY),
            FILE_FILE_CONDRV | FILE_VERIFY
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_CON_RING", "1")]), m),
            all | FILE_CONSOLE_RING
        );
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_CON_RING", "1"), ("VMMATE_NT_OFF", "console_ring")]),
                m
            ),
            all
        );
        assert_eq!(
            decide(
                &cfg(&[("VMMATE_CON_RING", "1"), ("VMMATE_NT_OFF", "console_mode")]),
                m
            ),
            all & !FILE_CONSOLE_MODE,
            "a ring write's IOSB needs K4.5's learnt options"
        );
        assert_eq!(decide(&cfg(&[("VMMATE_NT_FILE", "0")]), m), 0);
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "dir_cache")]), m),
            all & !FILE_DIR_CACHE
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "create_keep")]), m),
            all | FILE_CREATE_FALLBACK
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "console_batch")]), m),
            all & !(FILE_CONSOLE_NOWAIT | FILE_CONSOLE_MODE),
            "the mode query is a flagged one"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "console_mode")]), m),
            all & !FILE_CONSOLE_MODE
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "local_open,local_link")]), m),
            FILE_HIDDEN_BIT | FILE_DIR_CACHE | FILE_CONSOLE_NOWAIT | FILE_CONSOLE_MODE | k4b,
            "no local opens, no local creations"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "local_create")]), m),
            all & !FILE_LOCAL_CREATE
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "local_overwrite")]), m),
            all & !FILE_LOCAL_OVERWRITE
        );
        assert_eq!(
            decide(&default_on, crate::obj::OBJ_MIRROR),
            FILE_HIDDEN_BIT | FILE_DIR_CACHE | FILE_CONSOLE_NOWAIT | FILE_CONSOLE_MODE | k4b,
            "no descriptor cache, no local opens"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_VERIFY", "FILE")]), m),
            all | FILE_VERIFY
        );
    }

    #[test]
    fn in_process_files_are_off_by_default() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            Config::from_env(&|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes()))
        };
        let m = crate::obj::OBJ_MIRROR | crate::obj::OBJ_CACHE;
        let def = cfg(&[]);
        assert_eq!(decide(&def, m), FILE_IO_DONE);
        assert_eq!(io_vec(&def), FILE_IO_VEC);

        let names: &[&[u8]] = &[
            b"local_open",
            b"local_link",
            b"local_create",
            b"local_overwrite",
            b"dir_cache",
            b"hidden_bit",
            b"console_batch",
            b"pipe_condrv",
        ];
        assert_eq!(names, crate::config::FILE_INPROC);
        for &name in names {
            assert!(!def.file_inproc(name), "default off: {name:?}");
        }

        let group = FILE_HIDDEN_BIT
            | FILE_DIR_CACHE
            | FILE_CONSOLE_NOWAIT
            | FILE_LOCAL_OPEN
            | FILE_LOCAL_LINK
            | FILE_LOCAL_CREATE
            | FILE_LOCAL_OVERWRITE
            | FILE_CONSOLE_MODE
            | FILE_PIPE_CONDRV
            | FILE_CONSOLE_RING;
        let single = cfg(&[("VMMATE_NT_ON", "local_open,dir_cache")]);
        assert_eq!(decide(&single, m), FILE_IO_DONE);
        for &name in names {
            assert!(!single.file_inproc(name), "single names do not enable");
        }
        // Wildcards turn on ordinary opt-ins (file_condrv, io_skip, io_hints) but never the
        // file_inproc group.
        for vars in [
            &[("VMMATE_NT_ON", "all")][..],
            &[("VMMATE_NT_ON", "1")],
            &[("VMMATE_NT_ON", "*")],
        ] {
            let w = cfg(vars);
            let wild = vars[0].1;
            assert_eq!(
                decide(&w, m) & group,
                0,
                "wildcard {wild} must leave group off"
            );
            assert_eq!(
                decide(&w, m),
                FILE_IO_DONE | FILE_IO_HINTS | FILE_IO_SKIP | FILE_FILE_CONDRV,
                "wildcard {wild}"
            );
            for &name in names {
                assert!(!w.file_inproc(name), "wildcard {wild}: {name:?}");
            }
        }

        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_ON", "file_inproc")]), m),
            FILE_IO_DONE | group
        );
        assert_eq!(
            decide(
                &cfg(&[
                    ("VMMATE_NT_ON", "file_inproc"),
                    ("VMMATE_NT_OFF", "file_inproc")
                ]),
                m
            ),
            FILE_IO_DONE
        );
        let only = cfg(&[
            ("VMMATE_NT_ON", "file_inproc"),
            ("VMMATE_NT_ONLY", "local_open"),
        ]);
        assert!(only.file_inproc(b"local_open"));
        assert!(!only.file_inproc(b"dir_cache"));

        // What works on main stays on with no variables.
        assert!(conring::server_wants(&def));
        for name in [
            &b"alloc_info"[..],
            b"host_pipes",
            b"pipe_ring",
            b"srvdir_guard",
            b"srvdir_drives",
        ] {
            assert!(def.routes_to_rust(name, Family::File), "{name:?}");
        }
        assert!(crate::io::pool::wanted(&def));
        assert!(def.opted_in(b"io_post", Family::File));
        assert!(def.opted_in(b"io_done", Family::File));
        assert!(def.npipe_inproc);
        assert!(def.srv_shm);
    }
}
