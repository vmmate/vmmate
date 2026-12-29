// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The registry tree, its key handles and change notifications: a port of Wine's
//! `server/registry.c` (keys, values, WoW64 redirection, symbolic links, predefined and
//! volatile keys, notifications, the VMMate patches 0021/0023: strictly increasing write
//! times, the tree-hash class, clean branches after load) and of the parts of
//! `server/handle.c`, `server/object.c` and `server/directory.c` that key objects go through.
//!
//! The port keeps Wine's structure on purpose, including its "current error" model (`self.err`
//! plays `set_error`/`get_error`), so that every function can be checked against its C
//! original line by line. Differences, all deliberate:
//! - key handles are `proto::HANDLE_BASE + (index + 1) * 4` (a range Wine never produces);
//! - symbolic links resolve only to `\REGISTRY\...` targets (Wine's namespace lookup could
//!   reach other object types, which then fail the key type check anyway);
//! - access checks and descriptor defaults use the token the bridge describes (only keys with
//!   an explicit security descriptor and privileged requests need it).

use super::sec::{self, GenericMap, Token};
use crate::layout::{self, RECORD_MAX};
use crate::local::LOCAL_BASE;
use crate::proto::native_handle;
use crate::writer::{ChildExt, ChildIn, KeyExt, KeyIn, ValueIn, Writer};
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;

mod arena;
pub mod hivefile;
pub mod snap;
pub use arena::Arena;
pub use snap::{Sh, Snap};

pub type KeyId = u32;

/// Make room for one more element without Vec's doubling while a list is short: most keys
/// have 0-2 values and 0-2 subkeys, and Vec's first allocation already holds four (a key
/// with one value kept room for four 56-byte values: 2.7 MB of a loaded system.reg).
/// Short lists grow by one, longer ones by half, so inserts stay amortised.
#[inline]
fn grow_snug<T>(v: &mut Vec<T>) {
    if v.len() == v.capacity() {
        v.reserve_exact(if v.len() < 8 { 1 } else { v.len() / 2 });
    }
}

/// A whole file read into its own anonymous mapping, unmapped when dropped. The hive text
/// (3.5 MB for a full base's system.reg) is needed only while it is parsed; read into a heap
/// buffer, its pages stayed in the process's footprint after the free (libmalloc's deferred
/// reclaim of large blocks). Derefs to the bytes like the `Vec` it replaces.
pub struct FileText {
    ptr: *mut u8,
    len: usize,
    map: usize,
}

impl std::ops::Deref for FileText {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: ptr maps `map >= len` readable bytes for the life of self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for FileText {
    fn drop(&mut self) {
        if self.map != 0 {
            // SAFETY: the mapping made in read_unmappable, unmapped once.
            unsafe { libc::munmap(self.ptr.cast(), self.map) };
        }
    }
}

/// `std::fs::read` into a [`FileText`].
pub fn read_unmappable(path: &std::path::Path) -> std::io::Result<FileText> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        // not a regular file (its size says nothing): read it the ordinary way
        drop(f);
        return read_into_map(&std::fs::read(path)?);
    }
    let size = meta.len() as usize;
    if size == 0 {
        return Ok(FileText {
            ptr: std::ptr::null_mut(),
            len: 0,
            map: 0,
        });
    }
    // one spare byte so a file that grew meanwhile is seen as such (read again below)
    let map = size + 1;
    // SAFETY: a fresh private anonymous mapping; checked below.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    let mut text = FileText {
        ptr: p.cast(),
        len: 0,
        map,
    };
    // SAFETY: the mapping is `map` writable bytes owned by `text`.
    let buf = unsafe { std::slice::from_raw_parts_mut(text.ptr, map) };
    while text.len < map {
        match f.read(&mut buf[text.len..]) {
            Ok(0) => break,
            Ok(n) => text.len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if text.len == map {
        // the file grew while it was read: read it whole the ordinary way
        drop(text);
        return read_into_map(&std::fs::read(path)?);
    }
    Ok(text)
}

/// Where the hive texts come from.
pub enum HiveSource<'a> {
    /// the files in a prefix directory
    Dir(&'a std::path::Path),
    /// the texts themselves, in [`snap::HIVES`] order (None: absent): the snapshot builder
    Texts([Option<&'a [u8]>; 3]),
}

impl HiveSource<'_> {
    /// The hive key of these texts ([`snap::hive_key`]); None when they cannot be read or
    /// their lengths are not `lens` (a key to compare with need not be computed then).
    pub fn hive_key(&self, lens: Option<[u64; 3]>) -> Option<[u8; 32]> {
        match self {
            HiveSource::Dir(d) => snap::hive_key_of_dir(d, lens),
            HiveSource::Texts(t) => {
                let l = t.map(|t| t.map_or(snap::ABSENT, |t| t.len() as u64));
                lens.is_none_or(|lens| lens == l)
                    .then(|| snap::hive_key(*t))
            }
        }
    }
}

enum Text<'a> {
    Map(FileText),
    Slice(&'a [u8]),
}

impl std::ops::Deref for Text<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Text::Map(m) => m,
            Text::Slice(s) => s,
        }
    }
}

fn read_into_map(bytes: &[u8]) -> std::io::Result<FileText> {
    let map = bytes.len().max(1);
    // SAFETY: as in read_unmappable.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the mapping holds `map >= bytes.len()` writable bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.cast::<u8>(), bytes.len()) };
    Ok(FileText {
        ptr: p.cast(),
        len: bytes.len(),
        map,
    })
}

// NT status codes
pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_PENDING: u32 = 0x0000_0103;
pub const STATUS_OBJECT_NAME_EXISTS: u32 = 0x4000_0000;
pub const STATUS_PREDEFINED_HANDLE: u32 = 0x4000_0016;
pub const STATUS_NO_MORE_ENTRIES: u32 = 0x8000_001a;
pub const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;
pub const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xc000_0023;
pub const STATUS_OBJECT_TYPE_MISMATCH: u32 = 0xc000_0024;
pub const STATUS_OBJECT_NAME_INVALID: u32 = 0xc000_0033;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xc000_0034;
pub const STATUS_OBJECT_NAME_COLLISION: u32 = 0xc000_0035;
pub const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xc000_003a;
pub const STATUS_OBJECT_PATH_SYNTAX_BAD: u32 = 0xc000_003b;
pub const STATUS_NO_MEMORY: u32 = 0xc000_0017;
pub const STATUS_NAME_TOO_LONG: u32 = 0xc000_0106;
pub const STATUS_CANNOT_DELETE: u32 = 0xc000_0121;
pub const STATUS_KEY_DELETED: u32 = 0xc000_017c;
pub const STATUS_CHILD_MUST_BE_VOLATILE: u32 = 0xc000_0181;
pub const STATUS_NOT_REGISTRY_FILE: u32 = 0xc000_015c;
pub const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xc000_0004;
pub const STATUS_HANDLE_NOT_CLOSABLE: u32 = 0xc000_0235;
pub const STATUS_NOT_SAME_OBJECT: u32 = 0xc000_01ac;
pub const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;

// key flags (registry.c)
pub const KEY_VOLATILE: u32 = 0x0001;
pub const KEY_DELETED: u32 = 0x0002;
pub const KEY_DIRTY: u32 = 0x0004;
/// A save epoch ([`Reg::is_dirty`]).
pub type Epoch = u16;
pub const KEY_SYMLINK: u32 = 0x0008;
pub const KEY_WOWSHARE: u32 = 0x0010;
pub const KEY_PREDEF: u32 = 0x0020;

// object attributes
pub const OBJ_INHERIT: u32 = 0x0002;
pub const OBJ_PERMANENT: u32 = 0x0010;
pub const OBJ_OPENIF: u32 = 0x0080;
pub const OBJ_OPENLINK: u32 = 0x0100;
pub const OBJ_CASE_INSENSITIVE: u32 = 0x0040;
pub const OBJ_KEY_WOW64: u32 = 0x10_0000;

// key access
pub const KEY_QUERY_VALUE: u32 = 0x0001;
pub const KEY_SET_VALUE: u32 = 0x0002;
pub const KEY_CREATE_SUB_KEY: u32 = 0x0004;
pub const KEY_ENUMERATE_SUB_KEYS: u32 = 0x0008;
pub const KEY_NOTIFY: u32 = 0x0010;
pub const KEY_CREATE_LINK: u32 = 0x0020;
pub const KEY_WOW64_64KEY: u32 = 0x0100;
pub const KEY_WOW64_32KEY: u32 = 0x0200;
pub const KEY_ALL_ACCESS: u32 = 0xf003f;
pub const KEY_WRITE: u32 = 0x20006;

pub const REG_OPTION_VOLATILE: u32 = 0x1;
pub const REG_OPTION_CREATE_LINK: u32 = 0x2;
pub const REG_NOTIFY_CHANGE_NAME: u32 = 0x1;
pub const REG_NOTIFY_CHANGE_LAST_SET: u32 = 0x4;

pub const REG_NONE: u32 = 0;
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_BINARY: u32 = 3;
pub const REG_DWORD: u32 = 4;
pub const REG_LINK: u32 = 6;
pub const REG_MULTI_SZ: u32 = 7;

// KEY_INFORMATION_CLASS
pub const KEY_BASIC: i32 = 0;
pub const KEY_NODE: i32 = 1;
pub const KEY_FULL: i32 = 2;
pub const KEY_NAME: i32 = 3;
pub const KEY_CACHED: i32 = 4;
/// VMMate's private class (patch 0023): the subtree content hash in `modif`.
pub const VMMATE_KEY_TREE_HASH: i32 = 0x4d56;
pub const VALUE_BASIC: i32 = 0;
pub const VALUE_FULL: i32 = 1;
pub const VALUE_PARTIAL: i32 = 2;

// handle table (handle.c)
pub const RESERVED_SHIFT: u32 = 26;
pub const HANDLE_FLAG_INHERIT: u32 = 1;
pub const HANDLE_FLAG_PROTECT_FROM_CLOSE: u32 = 2;
pub const RESERVED_INHERIT: u32 = HANDLE_FLAG_INHERIT << RESERVED_SHIFT;
pub const RESERVED_CLOSE_PROTECT: u32 = HANDLE_FLAG_PROTECT_FROM_CLOSE << RESERVED_SHIFT;
pub const RESERVED_ALL: u32 = RESERVED_INHERIT | RESERVED_CLOSE_PROTECT;
pub const MAX_HANDLE_ENTRIES: usize = 0x00ff_ffff;

pub const DUPLICATE_CLOSE_SOURCE: u32 = 1;
pub const DUPLICATE_SAME_ACCESS: u32 = 2;
pub const DUPLICATE_SAME_ATTRIBUTES: u32 = 4;

pub const MAX_NAME_LEN: usize = 256;
pub const MAX_VALUE_LEN: usize = 16383;

pub const TICKS_PER_SEC: i64 = 10_000_000;
pub const TICKS_1601_TO_1970: i64 = 86400 * (369 * 365 + 89) * TICKS_PER_SEC;

/// The key type's generic mapping (registry.c `key_type`).
pub const KEY_MAPPING: GenericMap = GenericMap {
    read: 0x0002_0000 | KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE,
    write: 0x0002_0000 | KEY_CREATE_SUB_KEY | KEY_SET_VALUE,
    exec: 0x0002_0000 | KEY_CREATE_LINK | KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE,
    all: KEY_ALL_ACCESS,
};
pub const KEY_VALID_ACCESS: u32 = KEY_ALL_ACCESS | sec::SYNCHRONIZE;

const W_WOW6432NODE: &[u16] = &[
    b'W' as u16,
    b'o' as u16,
    b'w' as u16,
    b'6' as u16,
    b'4' as u16,
    b'3' as u16,
    b'2' as u16,
    b'N' as u16,
    b'o' as u16,
    b'd' as u16,
    b'e' as u16,
];

pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[derive(Clone, Debug)]
pub struct Value {
    /// boxed slices, not vectors: no capacity word, 56 -> 40 bytes a value;
    /// in a hive snapshot's mapping until written ([`Sh`])
    pub name: Sh<u16>,
    pub ty: u32,
    /// `None` exactly when the length is 0 (Wine keeps NULL data then)
    pub data: Option<Sh<u8>>,
}

impl Value {
    pub fn len(&self) -> usize {
        self.data.as_ref().map_or(0, |d| d.len())
    }
}

/// An event to set when a notification fires (an msync object of the registering process,
/// kept alive by a duplicate handle the bridge made; the handle goes back to that process to
/// be closed once the notification fired).
#[derive(Clone, Copy, Debug)]
pub struct EventRef {
    pub shm_idx: u32,
    pub owner: u32,
    pub dup: u32,
}

#[derive(Clone, Debug)]
pub struct Notify {
    pub events: Vec<EventRef>,
    pub subtree: bool,
    pub filter: u32,
    pub hkey: u32,
    pub pid: u32,
}

#[derive(Clone, Debug)]
pub struct Key {
    /// `obj.name->name`; `None` once unlinked (deleted); in a hive snapshot's mapping until
    /// renamed
    pub name: Option<Sh<u16>>,
    /// `obj.name->parent` when it is a key
    pub parent: Option<KeyId>,
    /// (subkeys and values behind their own `Arc`: copying a key for a write during a
    /// background save, also one to a runtime field such as `handle_count`, copies two
    /// reference counts, not a big key's lists; written through `subkeys_mut`/`values_mut`)
    pub subkeys: Arc<Vec<KeyId>>,
    pub wow6432node: Option<KeyId>,
    pub values: Arc<Vec<Value>>,
    /// (never holds KEY_DIRTY: dirtiness is `dgen`, [`Reg::is_dirty`])
    pub flags: u32,
    /// the save epoch ([`Reg::dgen`]) in which the key last became dirty: the key is dirty
    /// while it equals the current epoch, so a save cleans every key by one increment
    /// (registry.md section 5.2); 0 = clean. 16 bits: it fits beside `permanent` in the
    /// padding (the key stays 88 bytes); the wrap costs one walk per 65,535 saves
    dgen: Epoch,
    pub modif: i64,
    pub serial: u64,
    /// class, notifications and security descriptor: few keys have any, so they live in one
    /// box that only those keys allocate (192 -> 120 bytes a key; 18,600 keys in a base's
    /// hives)
    extra: Option<Box<KeyExtra>>,
    pub handle_count: u32,
    /// references other than the parent link and handles (permanent objects, save branches)
    pub extra_refs: u32,
    pub permanent: bool,
}

/// A key's rarely set parts (`Key::extra`).
#[derive(Clone, Debug, Default)]
struct KeyExtra {
    class: Option<Vec<u16>>,
    notify: Vec<Notify>,
    sd: Option<Vec<u8>>,
}

impl Key {
    /// The subkey list for writing (copied first if a save's snapshot shares it).
    pub fn subkeys_mut(&mut self) -> &mut Vec<KeyId> {
        Arc::make_mut(&mut self.subkeys)
    }
    /// The value list for writing (copied first if a save's snapshot shares it).
    pub fn values_mut(&mut self) -> &mut Vec<Value> {
        Arc::make_mut(&mut self.values)
    }
    pub fn class(&self) -> Option<&Vec<u16>> {
        self.extra.as_ref()?.class.as_ref()
    }
    pub fn set_class(&mut self, class: Option<Vec<u16>>) {
        if class.is_some() || self.extra.is_some() {
            self.extra_mut().class = class;
            self.trim_extra();
        }
    }
    pub fn notify(&self) -> &[Notify] {
        self.extra.as_ref().map_or(&[], |e| &e.notify)
    }
    pub fn notify_mut(&mut self) -> &mut Vec<Notify> {
        &mut self.extra_mut().notify
    }
    pub fn take_notify(&mut self) -> Vec<Notify> {
        let n = self
            .extra
            .as_mut()
            .map(|e| std::mem::take(&mut e.notify))
            .unwrap_or_default();
        self.trim_extra();
        n
    }
    pub fn remove_notify(&mut self, i: usize) -> Notify {
        let n = self.notify_mut().remove(i);
        self.trim_extra();
        n
    }
    pub fn sd(&self) -> Option<&Vec<u8>> {
        self.extra.as_ref()?.sd.as_ref()
    }
    pub fn set_sd(&mut self, sd: Option<Vec<u8>>) {
        if sd.is_some() || self.extra.is_some() {
            self.extra_mut().sd = sd;
            self.trim_extra();
        }
    }
    fn extra_mut(&mut self) -> &mut KeyExtra {
        self.extra.get_or_insert_with(Default::default)
    }
    /// Drop the box once it holds nothing.
    fn trim_extra(&mut self) {
        if self
            .extra
            .as_ref()
            .is_some_and(|e| e.class.is_none() && e.notify.is_empty() && e.sd.is_none())
        {
            self.extra = None;
        }
    }
    fn new(name: Sh<u16>, modif: i64, serial: u64) -> Key {
        Key {
            name: Some(name),
            parent: None,
            subkeys: Arc::new(Vec::new()),
            wow6432node: None,
            values: Arc::new(Vec::new()),
            flags: 0,
            dgen: 0,
            modif,
            serial,
            extra: None,
            handle_count: 0,
            extra_refs: 0,
            permanent: false,
        }
    }
    fn namelen(&self) -> usize {
        self.name.as_ref().map_or(0, |n| n.len() * 2)
    }
    fn classlen(&self) -> usize {
        self.class().map_or(0, |c| c.len() * 2)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HEntry {
    pub key: KeyId,
    pub access: u32,
}

#[derive(Debug, Default)]
pub struct Proc {
    pub unix_pid: u32,
    pub wow64: bool,
    pub handles: Vec<Option<HEntry>>,
    /// adopted local handles (local.rs): index `LOCAL_BASE + i` at `local[i]`
    pub local: Vec<Option<HEntry>>,
    pub free: usize,
    /// duplicated event handles to give back to the bridge for closing
    pub pending_close: Vec<u32>,
}

/// The per-request context: who is calling, with what.
pub struct Ctx<'a> {
    pub pid: u32,
    pub wow64: bool,
    pub token: Option<&'a Token>,
    pub reply_max: usize,
}

/// What a request handler produced besides the error: reply data and extra output.
#[derive(Default)]
pub struct Reply {
    pub data: Vec<u8>,
    pub extra: Vec<u8>,
    /// the token is needed (no state was changed)
    pub need_token: bool,
}

/// A save branch (`struct save_branch_info`).
#[derive(Clone, Debug)]
pub struct Branch {
    pub key: KeyId,
    pub filename: String,
    pub loaded: bool,
    pub has_hash: bool,
    pub hash: u64,
    /// the length of the text last written: the next save's buffer size (no reallocation
    /// of a multi-megabyte buffer, each of which is a VM operation, on the saver thread)
    pub text_len: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PrefixType {
    Unknown,
    B32,
    B64,
}

pub struct Reg {
    /// the arena; each key behind an `Arc` so that a background save can hold a snapshot of
    /// the whole tree for the price of one reference count per key (writes copy on write,
    /// docs/designs/registry.md section 5)
    /// (in chunks of 64 behind their own `Arc`: the snapshot is one count per chunk, section 5.2)
    pub keys: Arena,
    free_ids: Vec<KeyId>,
    /// the current save epoch: a key is dirty while its `dgen` equals it; never 0
    dgen: Epoch,
    pub root: KeyId,
    pub casemap: Vec<u16>,
    pub err: u32,
    /// `current_time`: ticks since 1601, set per request
    pub now: i64,
    next_serial: u64,
    pub procs: HashMap<u32, Proc>,
    pub branches: Vec<Branch>,
    pub prefix_type: PrefixType,
    pub mirror: Option<Writer>,
    /// msync events to set after the request (shm index)
    pub signals: Vec<u32>,
    /// msync events to reset (a notification was registered on them)
    pub resets: Vec<u32>,
    /// (objects, handles) maxima of the key type (`get_object_type`)
    pub type_max: (u32, u32),
    /// symlink recursion depth (`lookup_named_object`'s recursion_count)
    recursion: u32,
    pub stats: Stats,
    name_registry: Vec<u16>,
    name_symlink: Vec<u16>,
    /// the flattened lower-case table
    lower: Vec<u16>,
    /// while the hives load: the base's snapshot whose strings a parse shares
    /// ([`Snap::find_u16`]; equal bytes only)
    intern: Option<&'static Snap>,
    /// keys whose published records a change dropped, published again from the live key once
    /// the request is done (reg-v1 increment 3: a write does not cost the next reads and opens
    /// of the key and its siblings a round trip each)
    repub: Vec<KeyId>,
    /// INST1 deferred closes (dq.rs): slots whose process another process's request changed the
    /// table of; the server takes nothing from them again (its own memory, not the ring's)
    pub dq_dead: u32,
    /// slots [`Self::dq_dead`] took in the current request: its own `apply_all` still takes them
    pub dq_fresh: u32,
    /// slots a request has named: their closes are done when the server goes idle (dq.rs `sweep`)
    pub dq_seen: u32,
    /// per slot, the owner (Unix pid) the idle sweep has looked at, 0 none (dq.rs `sweep`): a slot
    /// counts as watched only while that pid still owns it, so a slot a client gave back and
    /// another process claimed is looked at again
    pub dq_watched: [u32; crate::proto::DQ_SLOTS],
}

#[derive(Debug, Clone)]
pub struct Stats {
    pub requests: [u64; 64],
    pub published: u64,
    pub saves: u64,
    pub notifications: u64,
    /// hive files rebuilt from a snapshot instead of parsed
    pub snapshot_files: u32,
    /// names and data a parse found in the snapshot (shared instead of copied)
    pub interned: u64,
}

impl Default for Stats {
    fn default() -> Stats {
        Stats {
            requests: [0; 64],
            published: 0,
            saves: 0,
            notifications: 0,
            snapshot_files: 0,
            interned: 0,
        }
    }
}

impl Reg {
    pub fn new(casemap: Vec<u16>, now: i64) -> Reg {
        let mut r = Reg {
            keys: Arena::new(),
            free_ids: Vec::new(),
            dgen: 1,
            root: 0,
            casemap,
            err: 0,
            now,
            next_serial: 0,
            procs: HashMap::new(),
            branches: Vec::new(),
            prefix_type: PrefixType::Unknown,
            mirror: None,
            signals: Vec::new(),
            resets: Vec::new(),
            type_max: (0, 0),
            recursion: 0,
            stats: Stats::default(),
            name_registry: w("REGISTRY"),
            name_symlink: w("SymbolicLinkValue"),
            lower: Vec::new(),
            intern: None,
            repub: Vec::new(),
            dq_dead: 0,
            dq_fresh: 0,
            dq_seen: 0,
            dq_watched: [0; crate::proto::DQ_SLOTS],
        };
        r.lower = Self::build_lower(&r.casemap);
        // the root key `\REGISTRY`, linked in the root directory, permanent
        let root = r.alloc_key(w("REGISTRY").into(), now);
        r.km(root).permanent = true;
        r.km(root).extra_refs = 1;
        r.set_key_dirty(root);
        r.root = root;
        r
    }

    // ---- arena ----

    /// A name: the snapshot's copy while the hives load and it has one, else an owned one.
    fn sh16(&mut self, s: &[u16]) -> Sh<u16> {
        if let Some(f) = self.intern.and_then(|i| i.find_u16(s)) {
            self.stats.interned += 1;
            return Sh::shared(f);
        }
        s.into()
    }

    /// Value data, as [`Reg::sh16`].
    fn sh8(&mut self, d: &[u8]) -> Sh<u8> {
        if let Some(f) = self.intern.and_then(|i| i.find_u8(d)) {
            self.stats.interned += 1;
            return Sh::shared(f);
        }
        d.into()
    }

    fn alloc_key(&mut self, name: Sh<u16>, modif: i64) -> KeyId {
        self.next_serial += 1;
        let k = Key::new(name, modif, self.next_serial);
        match self.free_ids.pop() {
            Some(id) => {
                *self.keys.slot_mut(id as usize) = Some(Arc::new(k));
                id
            }
            None => {
                self.keys.push(Some(Arc::new(k)));
                (self.keys.len() - 1) as KeyId
            }
        }
    }

    #[inline]
    pub fn k(&self, id: KeyId) -> &Key {
        self.keys[id as usize].as_deref().expect("live key")
    }
    #[inline]
    pub fn km(&mut self, id: KeyId) -> &mut Key {
        // copy on write: a key a background save still holds is copied once (registry.md 4)
        Arc::make_mut(self.keys.slot_mut(id as usize).as_mut().expect("live key"))
    }

    pub fn key_count(&self) -> usize {
        self.keys.len() - self.free_ids.len()
    }

    #[inline]
    pub fn set_error(&mut self, e: u32) {
        self.err = e;
    }
    #[inline]
    pub fn clear_error(&mut self) {
        self.err = 0;
    }

    // ---- names ----

    /// Wine's `to_lower` (server/unicode.c: a three-level table from l_intl.nls), flattened.
    fn build_lower(m: &[u16]) -> Vec<u16> {
        let g = |i: usize| m.get(i).copied().unwrap_or(0) as usize;
        (0..=0xffffu32)
            .map(|c| {
                let ch = c as u16;
                let a = g((ch >> 8) as usize);
                let b = g(a + ((ch >> 4) & 0xf) as usize);
                ch.wrapping_add(g(b + (ch & 0xf) as usize) as u16)
            })
            .collect()
    }

    /// `memicmp_strW` over `len` characters.
    fn memicmp(&self, a: &[u16], b: &[u16], len: usize) -> i32 {
        let l = &self.lower;
        for (x, y) in a[..len].iter().zip(&b[..len]) {
            if x != y {
                let r = l[*x as usize] as i32 - l[*y as usize] as i32;
                if r != 0 {
                    return r;
                }
            }
        }
        0
    }

    fn name_cmp(&self, a: &[u16], b: &[u16]) -> i32 {
        let len = a.len().min(b.len());
        let r = self.memicmp(a, b, len);
        if r != 0 {
            r
        } else {
            a.len() as i32 - b.len() as i32
        }
    }

    pub fn names_equal(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && self.memicmp(a, b, a.len()) == 0
    }

    /// `get_path_element`: chars up to the first backslash.
    fn path_element(name: &[u16]) -> usize {
        name.iter()
            .position(|&c| c == b'\\' as u16)
            .unwrap_or(name.len())
    }

    fn is_wow6432node(&self, name: &[u16]) -> bool {
        let len = Self::path_element(name);
        len == W_WOW6432NODE.len() && self.memicmp(name, W_WOW6432NODE, len) == 0
    }

    /// `find_subkey`: (found, index)
    fn find_subkey(&self, key: KeyId, name: &[u16]) -> (Option<KeyId>, usize) {
        let subs = &self.k(key).subkeys;
        let (mut min, mut max) = (0i64, subs.len() as i64 - 1);
        while min <= max {
            let i = ((min + max) / 2) as usize;
            let sub = self.k(subs[i]);
            let res = self.name_cmp(sub.name.as_deref().unwrap_or(&[]), name);
            if res == 0 {
                return (Some(subs[i]), i);
            }
            if res > 0 {
                max = i as i64 - 1;
            } else {
                min = i as i64 + 1;
            }
        }
        (None, min as usize)
    }

    /// `find_value`: (found index, insert index)
    fn find_value(&self, key: KeyId, name: &[u16]) -> (Option<usize>, usize) {
        let vals = &self.k(key).values;
        let (mut min, mut max) = (0i64, vals.len() as i64 - 1);
        while min <= max {
            let i = ((min + max) / 2) as usize;
            let res = self.name_cmp(&vals[i].name, name);
            if res == 0 {
                return (Some(i), i);
            }
            if res > 0 {
                max = i as i64 - 1;
            } else {
                min = i as i64 + 1;
            }
        }
        (None, min as usize)
    }

    pub fn get_parent(&self, key: KeyId) -> Option<KeyId> {
        let k = self.k(key);
        if k.name.is_some() { k.parent } else { None }
    }

    /// `default_get_full_name` (backslash-separated names up to the root directory).
    pub fn full_name(&self, key: KeyId) -> Vec<u16> {
        let mut parts: Vec<&[u16]> = Vec::new();
        let mut cur = Some(key);
        while let Some(id) = cur {
            let k = self.k(id);
            let Some(n) = k.name.as_deref() else { break };
            parts.push(n);
            cur = k.parent;
        }
        let mut out = Vec::new();
        for p in parts.iter().rev() {
            out.push(b'\\' as u16);
            out.extend_from_slice(p);
        }
        out
    }

    /// `key_get_full_name`: `None` (and an error) for a deleted key.
    fn key_full_name(&mut self, key: KeyId) -> Option<Vec<u16>> {
        if self.k(key).flags & KEY_DELETED != 0 {
            self.set_error(STATUS_KEY_DELETED);
            return None;
        }
        Some(self.full_name(key))
    }

    // ---- mirror (patch 0040's rules, now in the registry's owner) ----

    /// A key changed: drop its record and its parent's.
    fn vmm_changed(&mut self, key: KeyId) {
        let Some(mut m) = self.mirror.take() else {
            return;
        };
        let serial = self.k(key).serial;
        if m.has(serial, true) && !self.repub.contains(&key) {
            self.repub.push(key);
        }
        m.invalidate(serial);
        if self.k(key).name.is_some()
            && let Some(p) = self.get_parent(key)
        {
            let ps = self.k(p).serial;
            if m.has(ps, true) && !self.repub.contains(&p) {
                self.repub.push(p);
            }
            m.invalidate(ps);
        }
        self.mirror = Some(m);
    }

    /// Publish again the records the request's changes dropped (`repub`), from the live keys,
    /// before its reply. Keys gone or deleted meanwhile are skipped, and so are big ones (a
    /// writer of thousands of values would copy the key at every write).
    pub fn vmm_republish(&mut self) {
        const REPUB_MAX: usize = 16 << 10;
        for key in std::mem::take(&mut self.repub) {
            let Some(Some(k)) = self.keys.get(key as usize) else {
                continue;
            };
            if k.name.is_none() || k.flags & (KEY_DELETED | KEY_PREDEF) != 0 {
                continue;
            }
            let size: usize = k
                .values
                .iter()
                .map(|v| v.name.len() * 2 + v.len() + 20)
                .sum::<usize>()
                + k.subkeys.len() * 48;
            if size <= REPUB_MAX {
                self.vmm_publish(key, true);
            }
        }
    }

    fn vmm_invalidate(&mut self, key: KeyId) {
        if let Some(m) = self.mirror.as_mut() {
            m.invalidate(self.keys[key as usize].as_ref().map_or(0, |k| k.serial));
        }
    }

    fn vmm_reset(&mut self) {
        if let Some(m) = self.mirror.as_mut() {
            m.reset();
        }
    }

    /// Publish a key read by a client (with its values and subkeys when `content`).
    pub fn vmm_publish(&mut self, key: KeyId, content: bool) {
        let Some(mut m) = self.mirror.take() else {
            return;
        };
        self.publish_into(&mut m, key, content, true);
        self.mirror = Some(m);
    }

    fn publish_into(&mut self, m: &mut Writer, key: KeyId, content: bool, recurse: bool) {
        let k = self.k(key);
        if k.name.is_none() || k.flags & (KEY_DELETED | KEY_PREDEF) != 0 {
            return;
        }
        if content && k.sd().is_some() {
            // The values and subkey names of a key with a descriptor are for the callers it
            // admits; the image is shared by every process of the environment. (Its own
            // information, what enumerating its parent shows, is published without content.)
            return;
        }
        if m.has(k.serial, content) {
            return;
        }
        let path = self.full_name(key);
        let k = self.k(key);
        let subs: Vec<ChildIn> = k
            .subkeys
            .iter()
            .map(|&s| {
                let sk = self.k(s);
                ChildIn {
                    serial: sk.serial,
                    namelen: sk.namelen() as u32,
                    classlen: sk.classlen() as u32,
                }
            })
            .collect();
        // local opens (layout RF_NAMES): ids, flags and names of the subkeys
        let subx: Vec<ChildExt> = if content {
            k.subkeys
                .iter()
                .map(|&s| {
                    let sk = self.k(s);
                    let nm = sk.name.as_deref().unwrap_or(&[]);
                    ChildExt {
                        keyid: s,
                        kflags: self.kflags(s),
                        name: nm.as_ptr() as *const u8,
                        namelen: (nm.len() * 2) as u32,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let ext = KeyExt {
            keyid: key,
            kflags: self.kflags(key),
            subs: subx.as_ptr(),
        };
        // a cheap size check first (the writer drops records over RECORD_MAX itself)
        let approx: usize = k.values.iter().map(|v| v.name.len() * 2 + v.len()).sum();
        if content && approx > RECORD_MAX {
            m.invalidate(k.serial);
            return;
        }
        let empty: [u8; 0] = [];
        let vals: Vec<ValueIn> = k
            .values
            .iter()
            .map(|v| ValueIn {
                name: v.name.as_ptr() as *const u8,
                data: v.data.as_ref().map_or(empty.as_ptr(), |d| d.as_ptr()),
                namelen: (v.name.len() * 2) as u32,
                type_: v.ty,
                len: v.len() as u32,
                pad: 0,
            })
            .collect();
        let name = k.name.as_deref().unwrap_or(&[]);
        let ki = KeyIn {
            serial: k.serial,
            modif: k.modif,
            name: name.as_ptr() as *const u8,
            class: k
                .class()
                .map_or(core::ptr::null(), |c| c.as_ptr() as *const u8),
            subs: subs.as_ptr(),
            vals: vals.as_ptr(),
            namelen: (name.len() * 2) as u32,
            classlen: k.classlen() as u32,
            nsub: subs.len() as u32,
            nval: vals.len() as u32,
            content: content as u32,
            pathlen: (path.len() * 2) as u32,
            path: path.as_ptr() as *const u8,
        };
        // SAFETY: every pointer refers to data alive for this call, with the stated lengths
        // (`subx` has nsub entries whenever `content`).
        if unsafe { m.publish_ext(&ki, Some(&ext)) } {
            self.stats.published += 1;
        }
        if content && recurse && subs.len() <= 64 {
            let list = self.k(key).subkeys.clone();
            for &s in list.iter() {
                self.publish_into(m, s, false, false);
            }
        }
    }

    /// The RK_* flags (layout.rs) a local open needs about `key`.
    fn kflags(&self, key: KeyId) -> u32 {
        let k = self.k(key);
        let mut f = 0;
        if k.flags & KEY_SYMLINK != 0 {
            f |= layout::RK_SYMLINK;
        }
        if k.sd().is_some() {
            f |= layout::RK_SD;
        }
        if k.flags & (KEY_PREDEF | KEY_DELETED) != 0 {
            f |= layout::RK_PREDEF;
        }
        if k.flags & KEY_WOWSHARE != 0 {
            f |= layout::RK_WOWSHARE;
        }
        if k.wow6432node.is_some() {
            f |= layout::RK_WOW;
        }
        if self.wow_self(key) {
            f |= layout::RK_W64SELF;
        }
        f
    }

    /// `get_wow6432node(key) == key`: the key has no `Wow6432Node` child and either is one
    /// (linked to its parent) or has a parent for which this holds (the root: none above it).
    fn wow_self(&self, key: KeyId) -> bool {
        let mut k = key;
        loop {
            if self.k(k).wow6432node.is_some() {
                return false;
            }
            match self.k(k).parent {
                None => return k == self.root,
                Some(p) if self.k(p).wow6432node == Some(k) => return true,
                Some(p) => k = p,
            }
        }
    }

    /// Advertise the root key and whether clients may open keys locally; publish the root
    /// and its subkeys (where every absolute name starts).
    pub fn vmm_root(&mut self, local_opens: bool) {
        let (root, serial) = (self.root, self.k(self.root).serial);
        if let Some(m) = self.mirror.as_mut() {
            m.set_root(serial, root, local_opens);
        }
        self.vmm_publish(root, true);
        let subs = self.k(root).subkeys.clone();
        for &s in subs.iter() {
            self.vmm_publish(s, true);
        }
    }

    /// After an open from the server (a mirror miss): publish, with their content, the keys a
    /// walk of `name` from `parent` (or the root, for an absolute name) passes through, so that
    /// the next open of the same path, or of a missing key under it, is local. `wow32` (a
    /// WoW64 process's open without KEY_WOW64_64KEY; `Some(KEY_WOW64_32KEY given)`) walks the
    /// 32-bit view as `open_key` does: the parent's redirect, each step into a `Wow6432Node`
    /// child, the 64-bit parent of a shared key, the final `grab_wow6432node`. Stops at a
    /// symbolic link, a key with a security descriptor, or a key that is not found.
    fn publish_walk(&mut self, parent: Option<KeyId>, name: &[u16], wow32: Option<bool>) {
        if self.mirror.is_none() {
            return;
        }
        let bs = b'\\' as u16;
        let (mut cur, mut s) = match parent {
            Some(p) => (p, name),
            None => {
                // "\REGISTRY\..." (the bridge routes only those here)
                let rest: &[u16] = name.get(1..).unwrap_or(&[]);
                let e = Self::path_element(rest);
                let reg = self.name_registry.clone();
                if !self.names_equal(&rest[..e], &reg) {
                    return;
                }
                (self.root, &rest[e..])
            }
        };
        if let (Some(p), Some(w32)) = (parent, wow32)
            && !self.is_wow6432node(name)
            && let Some(k) = self.get_wow6432node(Some(p))
            && (w32 || self.k(k).flags & KEY_WOWSHARE != 0)
            && k != p
        {
            // (the reader redirects from the parent's record)
            if !self.publish_step(p) {
                return;
            }
            cur = k;
        }
        for _ in 0..64 {
            if !self.publish_step(cur) {
                return;
            }
            while s.first() == Some(&bs) {
                s = &s[1..];
            }
            if s.is_empty() {
                if wow32.is_some()
                    && let Some(w) = self.k(cur).wow6432node
                    && self.k(w).flags & KEY_WOWSHARE == 0
                {
                    self.publish_step(w);
                }
                return;
            }
            let e = Self::path_element(s);
            if e > MAX_NAME_LEN {
                return;
            }
            let mut found = self.find_subkey(cur, &s[..e]).0;
            if found.is_none()
                && wow32.is_some()
                && self.k(cur).flags & KEY_WOWSHARE != 0
                && let Some(p) = self.get_parent(cur)
            {
                if !self.publish_step(p) {
                    return;
                }
                found = self.find_subkey(p, &s[..e]).0;
            }
            let Some(mut f) = found else { return };
            s = &s[e..];
            let mut rest = s;
            while rest.first() == Some(&bs) {
                rest = &rest[1..];
            }
            if wow32.is_some()
                && !rest.is_empty()
                && let Some(w) = self.k(f).wow6432node
                && !self.is_wow6432node(rest)
            {
                if !self.publish_step(f) {
                    return;
                }
                f = w;
            }
            cur = f;
        }
    }

    /// One key of a walk: published with its content, unless no local open may pass it
    /// (deleted, a link, predefined, or with a security descriptor: its content and subkey
    /// names are for the callers its descriptor admits, while a walk publishes for whoever
    /// opens a path through it). False: the walk stops here.
    fn publish_step(&mut self, key: KeyId) -> bool {
        let k = self.k(key);
        if k.flags & (KEY_DELETED | KEY_SYMLINK | KEY_PREDEF) != 0 || k.sd().is_some() {
            return false;
        }
        self.vmm_publish(key, true);
        true
    }

    fn vmm_shadow(&mut self, pid: u32, index: usize, entry: Option<HEntry>) {
        let Some(mut m) = self.mirror.take() else {
            return;
        };
        match entry {
            Some(e) => {
                let serial = self.keys[e.key as usize].as_ref().map_or(0, |k| k.serial);
                m.shadow(pid, index as u32, serial, e.access & !RESERVED_ALL)
            }
            None => m.shadow(pid, index as u32, 0, 0),
        }
        self.mirror = Some(m);
    }

    // ---- key object life ----

    /// Is the key still referenced (linked, handles, permanent)? If not, destroy it.
    fn maybe_destroy(&mut self, key: KeyId) {
        let k = self.k(key);
        let linked = k.name.is_some() && (k.parent.is_some() || key == self.root);
        // (a deferred close only delays this: an unlinked key is reachable by no name, so no
        // request but the counting ones of dq.rs looks_at_others can tell)
        if linked || k.handle_count > 0 || k.extra_refs > 0 {
            return;
        }
        self.key_destroy(key);
    }

    /// `key_destroy`
    fn key_destroy(&mut self, key: KeyId) {
        self.vmm_invalidate(key);
        let subs = std::mem::take(&mut self.km(key).subkeys);
        for &s in subs.iter() {
            self.km(s).parent = None;
            self.maybe_destroy(s);
        }
        // unconditionally notify everything waiting on this key
        let notes = self.km(key).take_notify();
        for n in notes {
            self.fire(n);
        }
        *self.keys.slot_mut(key as usize) = None;
        self.free_ids.push(key);
    }

    /// `do_notification`: set the events (they go back to their owners for closing).
    fn fire(&mut self, n: Notify) {
        for e in n.events {
            self.signals.push(e.shm_idx);
            self.stats.notifications += 1;
            if let Some(p) = self.procs.get_mut(&e.owner) {
                p.pending_close.push(e.dup);
            }
        }
    }

    fn do_notification_keep(&mut self, key: KeyId, i: usize) {
        let events = std::mem::take(&mut self.km(key).notify_mut()[i].events);
        let n = Notify {
            events,
            subtree: false,
            filter: 0,
            hkey: 0,
            pid: 0,
        };
        self.fire(n);
    }

    fn check_notify(&mut self, key: KeyId, change: u32, not_subtree: bool) {
        for i in 0..self.k(key).notify().len() {
            let n = &self.k(key).notify()[i];
            if (not_subtree || n.subtree) && change & n.filter != 0 {
                self.do_notification_keep(key, i);
            }
        }
    }

    /// `key_link_name` (parent is a key).
    fn key_link_name(&mut self, key: KeyId, parent: KeyId) {
        let name = self.k(key).name.clone().unwrap_or_default();
        let (_, index) = self.find_subkey(parent, &name);
        grow_snug(self.km(parent).subkeys_mut());
        self.km(parent).subkeys_mut().insert(index, key);
        if self.is_wow6432node(&name) {
            let pname = self.k(parent).name.clone().unwrap_or_default();
            if !self.is_wow6432node(&pname) {
                self.km(parent).wow6432node = Some(key);
                // every record's RK_W64SELF below the parent may change (layout)
                self.vmm_reset();
            }
        }
        self.km(key).parent = Some(parent);
        self.vmm_changed(parent);
    }

    /// `unlink_named_object` + `key_unlink_name`.
    fn unlink(&mut self, key: KeyId) {
        if self.k(key).name.is_none() {
            return;
        }
        let parent = self.k(key).parent;
        self.km(key).name = None;
        self.km(key).parent = None;
        let Some(parent) = parent else {
            return;
        };
        if let Some(i) = self.k(parent).subkeys.iter().position(|&s| s == key) {
            self.km(parent).subkeys_mut().remove(i);
        }
        self.vmm_changed(parent);
        self.vmm_invalidate(key);
        if self.k(parent).wow6432node == Some(key) {
            self.km(parent).wow6432node = None;
            self.vmm_reset(); // (RK_W64SELF, as in key_link_name)
        }
        self.maybe_destroy(key);
    }

    /// `delete_key` without a handle (host tests).
    #[cfg(test)]
    pub fn unlink_for_test(&mut self, key: KeyId) -> bool {
        self.delete_key(key, false)
    }

    /// A branch must be saved again (its last save may not have reached the disk).
    pub fn mark_dirty(&mut self, key: KeyId) {
        self.make_dirty(key);
    }

    fn make_dirty(&mut self, key: KeyId) {
        let mut cur = Some(key);
        while let Some(id) = cur {
            if self.is_dirty(id) || self.k(id).flags & KEY_VOLATILE != 0 {
                return;
            }
            self.set_key_dirty(id);
            cur = self.get_parent(id);
        }
    }

    /// Mark one key dirty (its ancestors untouched: [`Reg::make_dirty`] walks them).
    fn set_key_dirty(&mut self, key: KeyId) {
        let g = self.dgen;
        self.km(key).dgen = g;
    }

    /// Clean one branch (the load: a branch read without error starts clean, one whose file
    /// failed stays dirty). A save cleans by [`Reg::begin_save`]'s epoch bump instead.
    pub fn make_clean(&mut self, key: KeyId) {
        if !self.is_dirty(key) || self.k(key).flags & KEY_VOLATILE != 0 {
            return;
        }
        let mut stack = vec![key];
        while let Some(id) = stack.pop() {
            if !self.is_dirty(id) || self.k(id).flags & KEY_VOLATILE != 0 {
                continue;
            }
            stack.extend_from_slice(&self.k(id).subkeys);
            self.km(id).dgen = 0;
        }
    }

    /// Start a new save epoch: every key dirty so far is clean (O(1); registry.md section
    /// 5.2). Correct as "clean every saved branch" because [`Reg::begin_save`] saves every
    /// branch whose root is dirty, and a dirty key always has a dirty chain up to its branch
    /// root (make_dirty walks to the root and stops only at a dirty or volatile key; a
    /// volatile key has only volatile children, which are never saved). Keys outside every
    /// branch (the root, `\REGISTRY\User`) are never saved, so cleaning them is moot.
    fn bump_epoch(&mut self) {
        self.dgen = self.dgen.wrapping_add(1);
        if self.dgen == 0 {
            // (every 65,535 saves: ~23 days at one save per 30 s) a key of an old epoch must
            // not read as dirty when its number comes round again: reset every key. Runs
            // before this save's snapshot is taken; the previous one is normally gone (the
            // saver drops it before it reports), else make_mut copies (correct, slower).
            for i in 0..self.keys.len() {
                if self.keys[i].as_ref().is_some_and(|k| k.dgen != 0) {
                    let k = self.keys.slot_mut(i).as_mut().expect("live key");
                    Arc::make_mut(k).dgen = 0;
                }
            }
            self.dgen = 1;
        }
    }

    /// The epoch counter (host tests: the wrap).
    #[cfg(test)]
    pub fn set_epoch_for_test(&mut self, g: Epoch) {
        assert!(
            !self.any_dirty_key(),
            "set the epoch only on a clean registry"
        );
        self.dgen = g;
    }

    #[cfg(test)]
    fn any_dirty_key(&self) -> bool {
        self.keys.iter().flatten().any(|k| k.dgen == self.dgen)
    }

    /// The key's flags with KEY_DIRTY as Wine keeps it (the hive snapshot format).
    pub fn flags_of(&self, key: KeyId) -> u32 {
        self.k(key).flags | if self.is_dirty(key) { KEY_DIRTY } else { 0 }
    }

    /// `set_key_modif` (patch 0021): the time always moves forward.
    fn set_key_modif(&mut self, key: KeyId) {
        let now = self.now;
        let k = self.km(key);
        k.modif = if now > k.modif {
            now
        } else {
            k.modif.wrapping_add(1)
        };
        self.vmm_changed(key);
        let w = self.watch_class(key);
        self.note_change(w);
    }

    // ---- the change counter (layout.rs W_CHG_*, docs/designs/controller-warm-session.md) ----

    /// Count one registry change in the mirror's header (`watch`: its watched classes).
    pub fn note_change(&mut self, watch: u64) {
        if let Some(m) = self.mirror.as_mut() {
            m.note_change(watch);
        }
    }

    /// The watched classes `key` is in, by the names of the real key and its parents
    /// (`CurrentControlSet` is a link: writes land under `ControlSetNNN`).
    pub fn watch_class(&self, key: KeyId) -> u64 {
        watch_class_of(&self.names_of(key))
    }

    /// The names of `key` and its parents, from the root (`REGISTRY`) down.
    fn names_of(&self, key: KeyId) -> Vec<&[u16]> {
        let mut c: Vec<&[u16]> = Vec::new();
        let mut cur = Some(key);
        while let Some(id) = cur {
            let k = self.k(id);
            let Some(n) = k.name.as_deref() else { break };
            c.push(n);
            cur = k.parent;
        }
        c.reverse();
        c
    }

    /// `CHG_LINKED` when a link key lies on a watched path (at or above a watched key), else 0.
    /// `CurrentControlSet` is the one expected link (its writes land in `ControlSetNNN`).
    pub fn watched_links(&self) -> u64 {
        let linked = self.keys.iter().enumerate().any(|(id, k)| {
            k.as_ref()
                .is_some_and(|k| k.flags & KEY_SYMLINK != 0 && k.name.is_some())
                && self.link_on_watched_path(id as KeyId)
        });
        if linked { layout::CHG_LINKED } else { 0 }
    }

    /// A link key on a watched path. `System\CurrentControlSet` counts only when its target is
    /// not `\Registry\Machine\System\ControlSetNNN` (a retargeted one would hide Services).
    fn link_on_watched_path(&self, key: KeyId) -> bool {
        let names = self.names_of(key);
        if on_watched_path(&names) {
            return true;
        }
        let ccs = names.len() == 4 && name_is(names[3], "CurrentControlSet");
        if !ccs {
            return false;
        }
        let target = self
            .k(key)
            .values
            .iter()
            .find(|v| self.names_equal(&v.name, &self.name_symlink))
            .and_then(|v| v.data.as_deref())
            .map(|d| {
                let mut t = bytes_u16s(d);
                while t.last() == Some(&0) {
                    t.pop();
                }
                t
            });
        !target.is_some_and(|t| is_control_set_target(&t))
    }

    fn touch_key(&mut self, key: KeyId, change: u32) {
        self.set_key_modif(key);
        self.make_dirty(key);
        self.check_notify(key, change, true);
        let mut cur = self.get_parent(key);
        while let Some(p) = cur {
            self.check_notify(p, change, false);
            cur = self.get_parent(p);
        }
    }

    /// `touch_key_child_volatile`.
    fn touch_key_child_volatile(&mut self, key: KeyId, child: KeyId) {
        if self.k(child).flags & KEY_VOLATILE == 0 {
            self.touch_key(key, REG_NOTIFY_CHANGE_NAME);
            return;
        }
        self.set_key_modif(key);
        self.check_notify(key, REG_NOTIFY_CHANGE_NAME, true);
        let mut cur = self.get_parent(key);
        while let Some(p) = cur {
            self.check_notify(p, REG_NOTIFY_CHANGE_NAME, false);
            cur = self.get_parent(p);
        }
    }

    /// The view an open with `access` walks (`publish_walk`): `None` the 64-bit one (64-bit
    /// processes always: the request handler adds KEY_WOW64_64KEY), else whether
    /// KEY_WOW64_32KEY was given.
    fn wow_view(access: u32) -> Option<bool> {
        (access & KEY_WOW64_64KEY == 0).then_some(access & KEY_WOW64_32KEY != 0)
    }

    fn grab_wow6432node(&self, key: KeyId) -> KeyId {
        match self.k(key).wow6432node {
            Some(w) if self.k(w).flags & KEY_WOWSHARE == 0 => w,
            _ => key,
        }
    }

    fn get_wow6432node(&self, key: Option<KeyId>) -> Option<KeyId> {
        let key = key?;
        if let Some(w) = self.k(key).wow6432node {
            return Some(w);
        }
        let parent = self.get_parent(key);
        if let Some(p) = parent
            && self.k(p).wow6432node == Some(key)
        {
            return Some(key);
        }
        let Some(ret) = self.get_wow6432node(parent) else {
            return Some(key);
        };
        let name = self.k(key).name.clone().unwrap_or_default();
        self.find_subkey(ret, &name).0
    }

    // ---- name lookup (object.c lookup_named_object, directory.c directory_lookup_name,
    // registry.c key_lookup_name) ----

    /// `lookup_named_object(root, name, attr, &name_left)`: the deepest object found and what
    /// is left of the name, or `None` with an error.
    fn lookup_named_object(
        &mut self,
        root: Option<KeyId>,
        name: &[u16],
        attr: u32,
    ) -> Option<(Obj, Walk)> {
        let mut walk = Walk {
            buf: name.to_vec(),
            off: 0,
            len: name.len(),
            has_str: true,
        };
        let mut parent = match root {
            Some(r) => {
                if walk.len > 0 && walk.buf[0] == b'\\' as u16 {
                    self.set_error(STATUS_OBJECT_PATH_SYNTAX_BAD);
                    return None;
                }
                Obj::Key(r)
            }
            None => {
                if walk.len == 0 || walk.buf[0] != b'\\' as u16 {
                    self.set_error(STATUS_OBJECT_PATH_SYNTAX_BAD);
                    return None;
                }
                walk.off = 1;
                walk.len -= 1;
                Obj::Dir
            }
        };
        let ptr_null = walk.len == 0; // special case for empty path
        if self.recursion > 32 {
            self.set_error(STATUS_INVALID_PARAMETER);
            return None;
        }
        self.recursion += 1;
        self.clear_error();
        loop {
            let next = if ptr_null {
                None
            } else {
                match parent {
                    Obj::Dir => self.dir_lookup_name(&mut walk, attr),
                    Obj::Key(k) => self.key_lookup_name(k, &mut walk, attr),
                }
            };
            match next {
                Some(o) => parent = o,
                None => break,
            }
        }
        self.recursion -= 1;
        if self.err != 0 {
            return None;
        }
        Some((parent, walk))
    }

    /// `directory_lookup_name` on the root directory, of which only `REGISTRY` is known here.
    fn dir_lookup_name(&mut self, walk: &mut Walk, attr: u32) -> Option<Obj> {
        if !walk.has_str {
            return None; // (Wine would look up a NULL str; never reached with keys)
        }
        let s: &[u16] = &walk.buf[walk.off..walk.off + walk.len];
        let elem = Self::path_element(s);
        let regname: &[u16] = &self.name_registry;
        let found = if attr & OBJ_CASE_INSENSITIVE != 0 {
            self.names_equal(&s[..elem], regname)
        } else {
            s[..elem] == regname[..]
        };
        if found {
            if elem < s.len() {
                walk.off += elem + 1;
                walk.len -= elem + 1;
            } else {
                walk.has_str = false;
                walk.len = 0;
            }
            return Some(Obj::Key(self.root));
        }
        if elem == 0 {
            self.set_error(STATUS_OBJECT_NAME_INVALID);
        } else if elem < s.len() {
            self.set_error(STATUS_OBJECT_PATH_NOT_FOUND);
        }
        None
    }

    /// `key_lookup_name`.
    fn key_lookup_name(&mut self, key: KeyId, walk: &mut Walk, attr: u32) -> Option<Obj> {
        if self.k(key).flags & KEY_DELETED != 0 {
            self.set_error(STATUS_KEY_DELETED);
            return None;
        }
        if self.k(key).flags & KEY_SYMLINK != 0 {
            if walk.len == 0 && attr & OBJ_OPENLINK != 0 {
                return None;
            }
            let target = {
                let (vi, _) = self.find_value(key, &self.name_symlink);
                vi.and_then(|i| {
                    let d = self.k(key).values[i].data.as_deref()?;
                    if d.len() < 2 || u16::from_le_bytes([d[0], d[1]]) != b'\\' as u16 {
                        return None;
                    }
                    Some(bytes_u16s(d))
                })
            };
            let Some(target) = target else {
                self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
                return None;
            };
            let mut obj = None;
            if let Some((o, left)) = self.lookup_named_object(None, &target, OBJ_CASE_INSENSITIVE) {
                obj = Some(o);
                if walk.len == 0 {
                    *walk = left; // symlink destination can be created if missing
                } else if left.len > 0 {
                    obj = None;
                    self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
                }
            }
            if let Some(Obj::Key(k)) = obj
                && self.k(k).flags & KEY_WOWSHARE != 0
                && attr & OBJ_KEY_WOW64 != 0
                && !walk.has_str
            {
                return self.get_parent(k).map(Obj::Key);
            }
            return obj;
        }
        if !walk.has_str {
            return None;
        }
        let s: &[u16] = &walk.buf[walk.off..walk.off + walk.len];
        let elem = Self::path_element(s);
        if elem > MAX_NAME_LEN {
            self.set_error(STATUS_INVALID_PARAMETER);
            return None;
        }
        // skip trailing backslashes
        let mut next = elem;
        while next < s.len() && s[next] == b'\\' as u16 {
            next += 1;
        }
        let mut cur = key;
        let mut found = self.find_subkey(cur, &s[..elem]).0;
        if found.is_none() && self.k(cur).flags & KEY_WOWSHARE != 0 && attr & OBJ_KEY_WOW64 != 0 {
            // try in the 64-bit parent
            let p = self.get_parent(cur)?;
            cur = p;
            found = self.find_subkey(cur, &s[..elem]).0;
            if found.is_none() {
                return Some(Obj::Key(cur));
            }
        }
        let Some(mut f) = found else {
            if next < s.len() {
                self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
            } else {
                walk.len = elem; // only trailing backslashes
            }
            return None;
        };
        if next < s.len() {
            walk.off += next;
            walk.len -= next;
            if attr & OBJ_KEY_WOW64 != 0
                && let Some(wn) = self.k(f).wow6432node
                && !self.is_wow6432node(walk.cur())
            {
                f = wn;
            }
        } else {
            walk.has_str = false;
            walk.len = 0;
        }
        Some(Obj::Key(f))
    }

    /// `open_named_object(parent, &key_ops, name, attributes)`.
    fn open_named_object(
        &mut self,
        parent: Option<KeyId>,
        name: &[u16],
        attr: u32,
    ) -> Option<KeyId> {
        let (obj, left) = self.lookup_named_object(parent, name, attr)?;
        if left.len > 0 {
            self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
            return None;
        }
        match obj {
            Obj::Key(k) => Some(k),
            Obj::Dir => {
                self.set_error(STATUS_OBJECT_TYPE_MISMATCH);
                None
            }
        }
    }

    /// `create_named_object` + `create_object` for keys. The descriptor (if any) is set with
    /// the process token's defaults (`default_set_sd`).
    fn create_named_object(
        &mut self,
        parent: Option<KeyId>,
        name: &[u16],
        attr: u32,
        sd: Option<&[u8]>,
        token: Option<&Token>,
    ) -> Option<KeyId> {
        self.clear_error();
        let (obj, left) = self.lookup_named_object(parent, name, attr)?;
        if left.len == 0 {
            if attr & OBJ_OPENIF != 0
                && let Obj::Key(k) = obj
            {
                self.set_error(STATUS_OBJECT_NAME_EXISTS);
                return Some(k);
            }
            self.set_error(if attr & OBJ_OPENIF != 0 {
                STATUS_OBJECT_TYPE_MISMATCH
            } else {
                STATUS_OBJECT_NAME_COLLISION
            });
            return None;
        }
        let Obj::Key(pk) = obj else {
            // only the root key lives in a normal directory, and it exists
            self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
            return None;
        };
        let newsd = match sd {
            Some(sd) => match sec::set_sd_defaults(
                None,
                sd,
                sec::OWNER_SECURITY_INFORMATION
                    | sec::GROUP_SECURITY_INFORMATION
                    | sec::DACL_SECURITY_INFORMATION
                    | sec::SACL_SECURITY_INFORMATION,
                token,
            ) {
                Ok(s) => s,
                Err(e) => {
                    self.set_error(e);
                    return None;
                }
            },
            None => None,
        };
        let name = self.sh16(left.cur());
        let id = self.alloc_key(name, 0);
        self.km(id).set_sd(newsd);
        self.key_link_name(id, pk);
        if attr & OBJ_PERMANENT != 0 {
            self.km(id).permanent = true;
            self.km(id).extra_refs += 1;
        }
        Some(id)
    }

    /// `create_key_object`.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wineserver function of the same name and its arguments"
    )]
    fn create_key_object(
        &mut self,
        parent: Option<KeyId>,
        name: &[u16],
        attr: u32,
        options: u32,
        modif: i64,
        sd: Option<&[u8]>,
        token: Option<&Token>,
    ) -> Option<KeyId> {
        if name.is_empty() {
            return self.open_named_object(parent, name, attr);
        }
        let key = self.create_named_object(parent, name, attr, sd, token)?;
        if self.err != STATUS_OBJECT_NAME_EXISTS {
            // initialize it if it didn't already exist
            let k = self.km(key);
            k.set_class(None);
            k.flags = 0;
            k.modif = modif;
            if options & REG_OPTION_CREATE_LINK != 0 {
                k.flags |= KEY_SYMLINK;
            }
            if options & REG_OPTION_VOLATILE != 0 {
                k.flags |= KEY_VOLATILE;
            } else if parent.is_some()
                && let Some(p) = self.get_parent(key)
                && self.k(p).flags & KEY_VOLATILE != 0
            {
                self.set_error(STATUS_CHILD_MUST_BE_VOLATILE);
                self.unlink(key);
                return None;
            } else {
                self.set_key_dirty(key);
            }
        }
        Some(key)
    }

    /// `open_key`
    fn open_key(
        &mut self,
        parent: Option<KeyId>,
        name: &[u16],
        access: u32,
        mut attr: u32,
    ) -> Option<KeyId> {
        if name.len() * 2 >= 65534 {
            self.set_error(STATUS_OBJECT_NAME_INVALID);
            return None;
        }
        let mut parent = parent;
        if let Some(p) = parent
            && access & KEY_WOW64_64KEY == 0
            && !self.is_wow6432node(name)
            && let Some(k) = self.get_wow6432node(Some(p))
            && (access & KEY_WOW64_32KEY != 0 || self.k(k).flags & KEY_WOWSHARE != 0)
        {
            parent = Some(k);
        }
        if access & KEY_WOW64_64KEY == 0 {
            attr |= OBJ_KEY_WOW64;
        }
        let mut key = self.open_named_object(parent, name, attr)?;
        if access & KEY_WOW64_64KEY == 0 {
            key = self.grab_wow6432node(key);
        }
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_PREDEFINED_HANDLE);
        }
        Some(key)
    }

    /// `create_key`
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wineserver function of the same name and its arguments"
    )]
    fn create_key(
        &mut self,
        parent: Option<KeyId>,
        name: &[u16],
        options: u32,
        access: u32,
        mut attr: u32,
        sd: Option<&[u8]>,
        token: Option<&Token>,
    ) -> Option<KeyId> {
        if options & REG_OPTION_CREATE_LINK != 0 {
            attr = (attr & !OBJ_OPENIF) | OBJ_OPENLINK;
        }
        let mut parent = parent;
        if let Some(p) = parent
            && access & KEY_WOW64_64KEY == 0
            && !self.is_wow6432node(name)
            && let Some(k) = self.get_wow6432node(Some(p))
            && (access & KEY_WOW64_32KEY != 0 || self.k(k).flags & KEY_WOWSHARE != 0)
        {
            parent = Some(k);
        }
        if access & KEY_WOW64_64KEY == 0 {
            attr |= OBJ_KEY_WOW64;
        }
        let now = self.now;
        let mut key = self.create_key_object(parent, name, attr, options, now, sd, token)?;
        if self.err == STATUS_OBJECT_NAME_EXISTS {
            if self.k(key).flags & KEY_PREDEF != 0 {
                self.set_error(STATUS_PREDEFINED_HANDLE);
            }
            if access & KEY_WOW64_64KEY == 0 {
                key = self.grab_wow6432node(key);
            }
        } else {
            if parent.is_some()
                && let Some(p) = self.get_parent(key)
            {
                self.touch_key_child_volatile(p, key);
            }
            // a new key is a change even when Wine touches nothing (an absolute path: no root)
            let w = self.watch_class(key);
            self.note_change(w);
        }
        Some(key)
    }

    /// `create_key_recursive` (internal use).
    pub fn create_key_recursive(&mut self, root: KeyId, name: &[u16], modif: i64) -> Option<KeyId> {
        let mut parent = root;
        let mut rest = name;
        while !rest.is_empty() {
            let elem = Self::path_element(rest);
            let key = self.create_key_object(
                Some(parent),
                &rest[..elem],
                OBJ_OPENIF,
                0,
                modif,
                None,
                None,
            )?;
            parent = key;
            if elem < rest.len() {
                rest = &rest[elem + 1..];
            } else {
                break;
            }
        }
        Some(parent)
    }

    /// `enum_key` into the reply struct (`fixed`, reply offsets 8..48) and data.
    fn enum_key(
        &mut self,
        key: KeyId,
        index: i32,
        info_class: i32,
        reply_max: usize,
        fixed: &mut [u8; 64],
        data: &mut Vec<u8>,
    ) {
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return;
        }
        let mut key = key;
        if index != -1 {
            if index < 0 || index as usize >= self.k(key).subkeys.len() {
                self.set_error(STATUS_NO_MORE_ENTRIES);
                return;
            }
            key = self.k(key).subkeys[index as usize];
        }
        let put = |f: &mut [u8; 64], off: usize, v: u32| {
            f[off..off + 4].copy_from_slice(&v.to_le_bytes())
        };
        if info_class == VMMATE_KEY_TREE_HASH {
            let h = self.tree_hash(key, 0x747a);
            fixed[32..40].copy_from_slice(&h.to_le_bytes());
            put(fixed, 8, self.k(key).subkeys.len() as u32);
            put(fixed, 20, self.k(key).values.len() as u32);
            return;
        }
        let mut namelen = self.k(key).namelen();
        let mut classlen = self.k(key).classlen();
        let mut fullname: Option<Vec<u16>> = None;
        match info_class {
            KEY_NAME | KEY_BASIC | KEY_NODE => {
                if info_class == KEY_NAME {
                    let Some(f) = self.key_full_name(key) else {
                        return;
                    };
                    namelen = f.len() * 2;
                    fullname = Some(f);
                }
                if info_class != KEY_NODE {
                    classlen = 0; // only return the name
                }
                for off in [12, 16, 24, 28] {
                    put(fixed, off, 0);
                }
            }
            KEY_FULL | KEY_CACHED => {
                let k = self.k(key);
                let (mut ms, mut mc, mut mv, mut md) = (0usize, 0usize, 0usize, 0usize);
                for &s in k.subkeys.iter() {
                    let sk = self.k(s);
                    ms = ms.max(sk.namelen());
                    mc = mc.max(sk.classlen());
                }
                for v in k.values.iter() {
                    mv = mv.max(v.name.len() * 2);
                    md = md.max(v.len());
                }
                put(fixed, 12, ms as u32);
                put(fixed, 16, mc as u32);
                put(fixed, 24, mv as u32);
                put(fixed, 28, md as u32);
                put(fixed, 44, namelen as u32);
                if info_class == KEY_CACHED {
                    classlen = 0; // don't return any data, only its size
                }
                namelen = 0; // don't return name
            }
            _ => {
                self.set_error(STATUS_INVALID_PARAMETER);
                return;
            }
        }
        let k = self.k(key);
        put(fixed, 8, k.subkeys.len() as u32);
        put(fixed, 20, k.values.len() as u32);
        fixed[32..40].copy_from_slice(&k.modif.to_le_bytes());
        let total = namelen + classlen;
        put(fixed, 40, total as u32);
        let len = total.min(reply_max);
        if len > 0 {
            let name_b = u16s_bytes(k.name.as_deref().unwrap_or(&[]));
            if len > namelen {
                put(fixed, 44, namelen as u32);
                data.extend_from_slice(&name_b[..namelen]);
                let class_b = u16s_bytes(k.class().map_or(&[][..], |c| c));
                data.extend_from_slice(&class_b[..len - namelen]);
            } else if info_class == KEY_NAME {
                put(fixed, 44, namelen as u32);
                let f = u16s_bytes(fullname.as_deref().unwrap_or(&[]));
                data.extend_from_slice(&f[..len]);
            } else {
                put(fixed, 44, len as u32);
                data.extend_from_slice(&name_b[..len]);
            }
        }
    }

    /// `rename_key`
    fn rename_key(&mut self, key: KeyId, new_name: &[u16]) {
        let parent = self.get_parent(key);
        let len = Self::path_element(new_name);
        if len == 0 || len != new_name.len() || len > MAX_NAME_LEN {
            self.set_error(STATUS_INVALID_PARAMETER);
            return;
        }
        let Some(parent) = parent else {
            self.set_error(STATUS_CANNOT_DELETE);
            return;
        };
        let (exists, mut index) = self.find_subkey(parent, new_name);
        if exists.is_some() {
            self.set_error(STATUS_CANNOT_DELETE);
            return;
        }
        if self.k(parent).wow6432node == Some(key) || self.is_wow6432node(new_name) {
            self.set_error(STATUS_INVALID_PARAMETER);
            return;
        }
        let cur = self
            .k(parent)
            .subkeys
            .iter()
            .position(|&s| s == key)
            .unwrap_or(0);
        let subs = self.km(parent).subkeys_mut();
        if cur < index {
            index -= 1;
            subs.remove(cur);
            subs.insert(index, key);
        } else if cur > index {
            subs.remove(cur);
            subs.insert(index, key);
        }
        self.km(key).name = Some(new_name.into());
        self.vmm_reset(); // every descendant's full name changed
        // a watched path (or a link onto one) may appear under the new name
        let linked = self.watched_links();
        self.note_change(layout::CHG_ALL | linked);
        self.touch_key(key, REG_NOTIFY_CHANGE_NAME);
    }

    /// `delete_key`
    fn delete_key(&mut self, key: KeyId, recurse: bool) -> bool {
        if self.k(key).flags & KEY_DELETED != 0 {
            return true;
        }
        let Some(parent) = self.get_parent(key) else {
            self.set_error(STATUS_ACCESS_DENIED);
            return false;
        };
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return false;
        }
        if recurse {
            while let Some(&last) = self.k(key).subkeys.last() {
                if !self.delete_key(last, true) {
                    return false;
                }
            }
        } else if !self.k(key).subkeys.is_empty() {
            self.set_error(STATUS_ACCESS_DENIED);
            return false;
        }
        let w = self.watch_class(key);
        if w != 0 {
            self.note_change(w);
        }
        self.km(key).flags |= KEY_DELETED;
        self.vmm_invalidate(key);
        // (touch the parent before the key may be destroyed: Wine's key stays alive until
        // touch_key_child_volatile returns, which reads its flags)
        let volatile = self.k(key).flags & KEY_VOLATILE != 0;
        self.unlink_keep(key);
        if volatile {
            self.set_key_modif(parent);
            self.check_notify(parent, REG_NOTIFY_CHANGE_NAME, true);
            let mut cur = self.get_parent(parent);
            while let Some(p) = cur {
                self.check_notify(p, REG_NOTIFY_CHANGE_NAME, false);
                cur = self.get_parent(p);
            }
        } else {
            self.touch_key(parent, REG_NOTIFY_CHANGE_NAME);
        }
        self.maybe_destroy(key);
        true
    }

    /// Unlink without destroying (the caller destroys when unreferenced).
    fn unlink_keep(&mut self, key: KeyId) {
        let parent = self.k(key).parent;
        self.km(key).name = None;
        self.km(key).parent = None;
        if let Some(parent) = parent {
            if let Some(i) = self.k(parent).subkeys.iter().position(|&s| s == key) {
                self.km(parent).subkeys_mut().remove(i);
            }
            self.vmm_changed(parent);
            self.vmm_invalidate(key);
            if self.k(parent).wow6432node == Some(key) {
                self.km(parent).wow6432node = None;
                self.vmm_reset(); // (RK_W64SELF, as in key_link_name)
            }
        }
    }

    /// `set_value`
    pub fn set_value(&mut self, key: KeyId, name: &[u16], ty: u32, data: &[u8]) {
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return;
        }
        let (found, index) = self.find_value(key, name);
        if let Some(i) = found {
            let v = &self.k(key).values[i];
            if v.ty == ty && v.len() == data.len() && v.data.as_deref().is_some_and(|d| d == data) {
                return; // identical
            }
        }
        if self.k(key).flags & KEY_SYMLINK != 0 {
            let sl = &self.name_symlink;
            if ty != REG_LINK || name.len() != sl.len() || self.memicmp(name, sl, sl.len()) != 0 {
                self.set_error(STATUS_ACCESS_DENIED);
                return;
            }
        }
        let i = match found {
            Some(i) => i,
            None => {
                if name.len() > MAX_VALUE_LEN {
                    self.set_error(STATUS_NAME_TOO_LONG);
                    return;
                }
                grow_snug(self.km(key).values_mut());
                self.km(key).values_mut().insert(
                    index,
                    Value {
                        name: name.into(),
                        ty: REG_NONE,
                        data: None,
                    },
                );
                index
            }
        };
        let v = &mut self.km(key).values_mut()[i];
        v.ty = ty;
        v.data = if data.is_empty() {
            None
        } else {
            Some(data.into())
        };
        self.touch_key(key, REG_NOTIFY_CHANGE_LAST_SET);
        if ty == REG_LINK && self.link_on_watched_path(key) {
            // a link on a watched path (or on the way to one) can make it lead anywhere: every
            // class, and the mask. A link elsewhere is a plain change: writes through it land on
            // its target's real path, which is matched as any write (explorer's display setup
            // links `Control\Video` keys on every desktop start).
            self.note_change(layout::CHG_ALL | layout::CHG_LINKED);
        }
    }

    /// `get_value` (the reply's type and total; data up to `reply_max`).
    fn get_value(
        &mut self,
        key: KeyId,
        name: &[u16],
        reply_max: usize,
        data: &mut Vec<u8>,
    ) -> (i32, u32) {
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return (0, 0);
        }
        match self.find_value(key, name).0 {
            Some(i) => {
                let v = &self.k(key).values[i];
                if let Some(d) = v.data.as_deref() {
                    data.extend_from_slice(&d[..d.len().min(reply_max)]);
                }
                (v.ty as i32, v.len() as u32)
            }
            None => {
                self.set_error(STATUS_OBJECT_NAME_NOT_FOUND);
                (-1, 0)
            }
        }
    }

    /// `enum_value` into the reply (type @8, total @12, namelen @16).
    fn enum_value(
        &mut self,
        key: KeyId,
        i: i32,
        info_class: i32,
        reply_max: usize,
        fixed: &mut [u8; 64],
        data: &mut Vec<u8>,
    ) {
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return;
        }
        let k = self.k(key);
        if i < 0 || i as usize >= k.values.len() {
            self.set_error(STATUS_NO_MORE_ENTRIES);
            return;
        }
        let v = &k.values[i as usize];
        fixed[8..12].copy_from_slice(&v.ty.to_le_bytes());
        let mut namelen = v.name.len() * 2;
        let total = match info_class {
            VALUE_BASIC => namelen,
            VALUE_FULL => namelen + v.len(),
            VALUE_PARTIAL => {
                let t = v.len();
                namelen = 0;
                t
            }
            _ => {
                self.set_error(STATUS_INVALID_PARAMETER);
                return;
            }
        };
        fixed[12..16].copy_from_slice(&(total as u32).to_le_bytes());
        let maxlen = total.min(reply_max);
        if maxlen > 0 {
            let nb = u16s_bytes(&v.name);
            if maxlen > namelen {
                fixed[16..20].copy_from_slice(&(namelen as u32).to_le_bytes());
                data.extend_from_slice(&nb[..namelen]);
                data.extend_from_slice(&v.data.as_deref().unwrap_or(&[])[..maxlen - namelen]);
            } else {
                fixed[16..20].copy_from_slice(&(maxlen as u32).to_le_bytes());
                data.extend_from_slice(&nb[..maxlen]);
            }
        }
    }

    /// `delete_value`
    fn delete_value(&mut self, key: KeyId, name: &[u16]) {
        if self.k(key).flags & KEY_PREDEF != 0 {
            self.set_error(STATUS_INVALID_HANDLE);
            return;
        }
        match self.find_value(key, name).0 {
            None => self.set_error(STATUS_OBJECT_NAME_NOT_FOUND),
            Some(i) => {
                self.km(key).values_mut().remove(i);
                self.touch_key(key, REG_NOTIFY_CHANGE_LAST_SET);
            }
        }
    }

    // ---- handles (handle.c) ----

    pub fn proc_mut(&mut self, pid: u32) -> &mut Proc {
        self.procs.entry(pid).or_default()
    }

    fn get_entry(&self, pid: u32, handle: u32) -> Option<HEntry> {
        let idx = crate::proto::native_index(handle)?;
        let p = self.procs.get(&pid)?;
        match idx.checked_sub(LOCAL_BASE) {
            Some(l) => p.local.get(l as usize).copied().flatten(),
            None => p.handles.get(idx as usize).copied().flatten(),
        }
    }

    /// The table slot of handle index `idx` of `pid` (either range).
    fn slot_mut(&mut self, pid: u32, idx: usize) -> Option<&mut Option<HEntry>> {
        let p = self.procs.get_mut(&pid)?;
        match idx.checked_sub(LOCAL_BASE as usize) {
            Some(l) => p.local.get_mut(l),
            None => p.handles.get_mut(idx),
        }
    }

    /// Adopt a local handle (local.rs): an entry for `key` at exactly the handle value
    /// `handle`, as `open_key` + `alloc_handle` would have made it; `Err(())` needs the token.
    #[allow(
        clippy::too_many_arguments,
        reason = "the adoption request's fields, as the bridge sends them"
    )]
    fn adopt(
        &mut self,
        pid: u32,
        handle: u32,
        keyid: u32,
        serial: u64,
        access: u32,
        attr: u32,
        token: Option<&Token>,
    ) -> Result<(), ()> {
        let Some(l) = crate::proto::native_index(handle)
            .and_then(|i| i.checked_sub(LOCAL_BASE))
            .filter(|&l| l < crate::local::LOCAL_MAX)
        else {
            self.set_error(STATUS_INVALID_HANDLE);
            return Ok(());
        };
        // Every check comes before anything is allocated: a refused adoption leaves no trace
        // (a guest looping on refused adoptions must not grow the key table).
        let live = match self.keys.get(keyid as usize) {
            // (deleted but still held by another handle: Wine's handle to it, as for any open)
            Some(Some(k)) if k.serial == serial => Some(keyid),
            _ => None,
        };
        if live.is_some_and(|key| self.k(key).flags & KEY_PREDEF != 0) {
            self.set_error(STATUS_PREDEFINED_HANDLE);
            return Ok(());
        }
        if self
            .procs
            .get(&pid)
            .and_then(|p| p.local.get(l as usize))
            .is_some_and(|e| e.is_some())
        {
            self.set_error(STATUS_OBJECT_NAME_COLLISION);
            return Ok(());
        }
        let mut access = Self::key_map_access(access) & !RESERVED_ALL;
        if access == 0 {
            self.set_error(STATUS_ACCESS_DENIED);
            return Ok(());
        }
        let key = match live {
            Some(key) => {
                if !self.check_object_access(key, &mut access, token)? {
                    return Ok(());
                }
                key
            }
            None => {
                // The key was deleted (and freed) after the local open. Wine's handle would keep
                // the deleted key alive and every request on it would check the handle's access
                // first and then answer STATUS_KEY_DELETED (or succeed: a second delete, a
                // close, a duplicate): a detached key marked deleted gives exactly those answers
                // and goes with its last handle. It has no security descriptor, so the access
                // check passes (MAXIMUM_ALLOWED is all access), as `check_object_access` does.
                if access & sec::MAXIMUM_ALLOWED != 0 {
                    access = KEY_ALL_ACCESS;
                }
                let id = self.alloc_key((&[][..] as &[u16]).into(), self.now);
                let k = self.km(id);
                k.name = None;
                k.flags = KEY_DELETED;
                id
            }
        };
        if attr & OBJ_INHERIT != 0 {
            access |= RESERVED_INHERIT;
        }
        let p = self.proc_mut(pid);
        if p.local.len() <= l as usize {
            p.local.resize(l as usize + 1, None);
        }
        p.local[l as usize] = Some(HEntry { key, access });
        self.km(key).handle_count += 1;
        self.publish_opened(pid, key, handle);
        Ok(())
    }

    /// `alloc_handle_entry`: `access` already mapped.
    fn alloc_handle_entry(&mut self, pid: u32, key: KeyId, access: u32, attr: u32) -> u32 {
        let mut access = access;
        if attr & OBJ_INHERIT != 0 {
            access |= RESERVED_INHERIT;
        }
        let entry = HEntry { key, access };
        let p = self.proc_mut(pid);
        let mut i = p.free.min(p.handles.len());
        while i < p.handles.len() && p.handles[i].is_some() {
            i += 1;
        }
        if i >= MAX_HANDLE_ENTRIES.min(LOCAL_BASE as usize) {
            self.set_error(STATUS_NO_MEMORY);
            return 0;
        }
        if i == p.handles.len() {
            p.handles.push(Some(entry));
        } else {
            p.handles[i] = Some(entry);
        }
        p.free = i + 1;
        self.km(key).handle_count += 1;
        self.vmm_shadow(pid, i, Some(entry));
        native_handle(i as u32)
    }

    fn key_map_access(access: u32) -> u32 {
        sec::map_access(access, &KEY_MAPPING) & !(KEY_WOW64_64KEY | KEY_WOW64_32KEY)
    }

    /// `check_object_access(current token, key, &access)`; `Err(())` needs the token.
    fn check_object_access(
        &mut self,
        key: KeyId,
        access: &mut u32,
        token: Option<&Token>,
    ) -> Result<bool, ()> {
        let Some(sd) = self.k(key).sd().cloned() else {
            if *access & sec::MAXIMUM_ALLOWED != 0 {
                *access = KEY_ALL_ACCESS;
            }
            return Ok(true);
        };
        let Some(t) = token else { return Err(()) };
        let (st, status, granted) = sec::token_access_check(t, &sd, *access, &KEY_MAPPING);
        *access = granted;
        let ok = st == STATUS_SUCCESS && status == STATUS_SUCCESS;
        if !ok {
            self.set_error(STATUS_ACCESS_DENIED);
        }
        Ok(ok)
    }

    /// `alloc_handle` (with the access check); `Err(())` needs the token.
    fn alloc_handle(
        &mut self,
        pid: u32,
        key: KeyId,
        access: u32,
        attr: u32,
        token: Option<&Token>,
    ) -> Result<u32, ()> {
        let mut access = Self::key_map_access(access) & !RESERVED_ALL;
        if access == 0 {
            self.set_error(STATUS_ACCESS_DENIED);
            return Ok(0);
        }
        if !self.check_object_access(key, &mut access, token)? {
            return Ok(0);
        }
        Ok(self.alloc_handle_entry(pid, key, access, attr))
    }

    /// `alloc_handle_no_access_check`
    fn alloc_handle_no_check(&mut self, pid: u32, key: KeyId, mut access: u32, attr: u32) -> u32 {
        if access & sec::MAXIMUM_ALLOWED != 0 {
            access = sec::GENERIC_ALL;
        }
        let access = Self::key_map_access(access) & !RESERVED_ALL;
        self.alloc_handle_entry(pid, key, access, attr)
    }

    /// `get_handle_obj(process, handle, access, &key_ops)`
    fn get_handle_obj(&mut self, pid: u32, handle: u32, access: u32) -> Option<KeyId> {
        let Some(e) = self.get_entry(pid, handle) else {
            self.set_error(STATUS_INVALID_HANDLE);
            return None;
        };
        if e.access & access != access {
            self.set_error(STATUS_ACCESS_DENIED);
            return None;
        }
        Some(e.key)
    }

    /// `get_hkey_obj`
    fn get_hkey_obj(&mut self, pid: u32, hkey: u32, access: u32) -> Option<KeyId> {
        let key = self.get_handle_obj(pid, hkey, access)?;
        if self.k(key).flags & KEY_DELETED != 0 {
            self.set_error(STATUS_KEY_DELETED);
            return None;
        }
        Some(key)
    }

    /// `key_close_handle`: the notification of this handle fires and goes.
    fn key_close_handle(&mut self, key: KeyId, pid: u32, handle: u32) {
        if let Some(i) = self
            .k(key)
            .notify()
            .iter()
            .position(|n| n.pid == pid && n.hkey == handle)
        {
            let n = self.km(key).remove_notify(i);
            self.fire(n);
        }
    }

    /// `close_handle`
    pub fn close_handle(&mut self, pid: u32, handle: u32) -> u32 {
        let Some(e) = self.get_entry(pid, handle) else {
            return STATUS_INVALID_HANDLE;
        };
        if e.access & RESERVED_CLOSE_PROTECT != 0 {
            return STATUS_HANDLE_NOT_CLOSABLE;
        }
        self.key_close_handle(e.key, pid, handle);
        let idx = crate::proto::native_index(handle).unwrap_or(0) as usize;
        if let Some(l) = idx.checked_sub(LOCAL_BASE as usize) {
            if let Some(p) = self.procs.get_mut(&pid) {
                p.local[l] = None;
                while p.local.last().is_some_and(|h| h.is_none()) {
                    p.local.pop();
                }
            }
            self.km(e.key).handle_count -= 1;
            self.maybe_destroy(e.key);
            return STATUS_SUCCESS;
        }
        self.vmm_shadow(pid, idx, None);
        if let Some(p) = self.procs.get_mut(&pid) {
            p.handles[idx] = None;
            if idx < p.free {
                p.free = idx;
            }
            while p.handles.last().is_some_and(|h| h.is_none()) {
                p.handles.pop();
            }
            p.free = p.free.min(p.handles.len());
        }
        self.km(e.key).handle_count -= 1;
        self.maybe_destroy(e.key);
        STATUS_SUCCESS
    }

    /// `set_handle_flags`; -1 on error.
    fn set_handle_flags(&mut self, pid: u32, handle: u32, mask: u32, flags: u32) -> i32 {
        let Some(idx) = crate::proto::native_index(handle).map(|i| i as usize) else {
            self.set_error(STATUS_INVALID_HANDLE);
            return -1;
        };
        let Some(e) = self.get_entry(pid, handle) else {
            self.set_error(STATUS_INVALID_HANDLE);
            return -1;
        };
        let old = e.access;
        let mask = (mask << RESERVED_SHIFT) & RESERVED_ALL;
        let flags = (flags << RESERVED_SHIFT) & mask;
        let ne = HEntry {
            key: e.key,
            access: (e.access & !mask) | flags,
        };
        if let Some(slot) = self.slot_mut(pid, idx) {
            *slot = Some(ne);
        }
        ((old & RESERVED_ALL) >> RESERVED_SHIFT) as i32
    }

    /// `duplicate_handle` between processes known here; `Err(())` needs the token.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the wineserver function of the same name and its arguments"
    )]
    fn duplicate_handle(
        &mut self,
        src: u32,
        src_handle: u32,
        dst: u32,
        access: u32,
        attr: u32,
        options: u32,
        token: Option<&Token>,
    ) -> Result<u32, ()> {
        let Some(key) = self.get_handle_obj(src, src_handle, 0) else {
            return Ok(0);
        };
        let entry = self.get_entry(src, src_handle).expect("checked");
        let src_flags = (entry.access & RESERVED_ALL) >> RESERVED_SHIFT;
        let src_access = entry.access & !RESERVED_ALL;
        let mut access = if options & DUPLICATE_SAME_ACCESS != 0 {
            src_access
        } else {
            Self::key_map_access(access) & !RESERVED_ALL
        };
        let res = if access & !src_access != 0 {
            if !self.check_object_access(key, &mut access, token)? {
                return Ok(0);
            }
            self.alloc_handle_no_check(dst, key, access, attr)
        } else if options & DUPLICATE_CLOSE_SOURCE != 0
            && src == dst
            && entry.access & RESERVED_CLOSE_PROTECT == 0
        {
            let mut a = access;
            if attr & OBJ_INHERIT != 0 {
                a |= RESERVED_INHERIT;
            }
            let idx = crate::proto::native_index(src_handle).unwrap_or(0) as usize;
            let ne = HEntry { key, access: a };
            if let Some(slot) = self.slot_mut(src, idx) {
                *slot = Some(ne);
            }
            self.vmm_shadow(src, idx, Some(ne));
            src_handle
        } else {
            self.alloc_handle_entry(dst, key, access, attr)
        };
        if res != 0 && options & DUPLICATE_SAME_ATTRIBUTES != 0 {
            self.set_handle_flags(dst, res, !0u32, src_flags);
        }
        Ok(res)
    }

    /// A process's handle table is gone: close every handle (notifications fire).
    pub fn process_gone(&mut self, pid: u32) {
        let Some(p) = self.procs.get(&pid) else {
            return;
        };
        let handles: Vec<(usize, HEntry)> = p
            .handles
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|e| (i, e)))
            .chain(
                p.local
                    .iter()
                    .enumerate()
                    .filter_map(|(i, e)| e.map(|e| (LOCAL_BASE as usize + i, e))),
            )
            .collect();
        for (i, e) in handles {
            let h = native_handle(i as u32);
            self.key_close_handle(e.key, pid, h);
            self.km(e.key).handle_count -= 1;
            self.maybe_destroy(e.key);
        }
        self.procs.remove(&pid);
        if let Some(m) = self.mirror.as_mut() {
            m.proc_gone(pid);
        }
    }

    /// Copy the inheritable handles of `parent` into the new process `child` (`copy_handle_table`
    /// for this family): every inheritable one, or those in `list` that are.
    pub fn inherit(&mut self, parent: u32, child: u32, list: Option<&[u32]>) {
        let Some(pp) = self.procs.get(&parent) else {
            return;
        };
        let src: Vec<(usize, HEntry)> = match list {
            None => pp
                .handles
                .iter()
                .enumerate()
                .filter_map(|(i, e)| e.map(|e| (i, e)))
                .chain(
                    pp.local
                        .iter()
                        .enumerate()
                        .filter_map(|(i, e)| e.map(|e| (LOCAL_BASE as usize + i, e))),
                )
                .collect(),
            Some(l) => l
                .iter()
                .filter_map(|&h| {
                    let i = crate::proto::native_index(h)? as usize;
                    self.get_entry(parent, h).map(|e| (i, e))
                })
                .collect(),
        };
        let src: Vec<(usize, HEntry)> = src
            .into_iter()
            .filter(|(_, e)| e.access & RESERVED_INHERIT != 0)
            .collect();
        if src.is_empty() {
            return;
        }
        // a stale table of a previous process with the same id goes first
        if self.procs.get(&child).is_some_and(|c| c.unix_pid != 0) {
            self.process_gone(child);
        }
        let mut floor = 0u32;
        for (i, e) in src {
            if let Some(l) = i.checked_sub(LOCAL_BASE as usize) {
                // an adopted local handle: the same value in the child, whose own local
                // handles must then start above it (layout D_FLOOR)
                let c = self.proc_mut(child);
                if c.local.len() <= l {
                    c.local.resize(l + 1, None);
                }
                if c.local[l].is_some() {
                    continue;
                }
                c.local[l] = Some(e);
                self.km(e.key).handle_count += 1;
                floor = floor.max(l as u32 + 1);
                continue;
            }
            let c = self.proc_mut(child);
            if c.handles.len() <= i {
                c.handles.resize(i + 1, None);
            }
            if c.handles[i].is_some() {
                continue;
            }
            c.handles[i] = Some(e);
            self.km(e.key).handle_count += 1;
            self.vmm_shadow(child, i, Some(e));
        }
        let c = self.proc_mut(child);
        c.free = c
            .handles
            .iter()
            .position(|h| h.is_none())
            .unwrap_or(c.handles.len());
        if floor > 0
            && let Some(m) = self.mirror.as_mut()
        {
            // (false: no directory slot; the child then makes no local opens, H_FLOOR_LOST)
            let _ = m.set_local_floor(child, floor);
        }
    }
}

/// The object a lookup ended on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obj {
    /// the root directory of the object namespace
    Dir,
    Key(KeyId),
}

/// A name being walked (Wine's `struct unicode_str` cursor, `has_str` false for a NULL str).
#[derive(Clone, Debug)]
pub struct Walk {
    buf: Vec<u16>,
    off: usize,
    len: usize,
    has_str: bool,
}

impl Walk {
    fn cur(&self) -> &[u16] {
        &self.buf[self.off..self.off + self.len]
    }
}

pub fn u16s_bytes(s: &[u16]) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() * 2);
    for c in s {
        v.extend_from_slice(&c.to_le_bytes());
    }
    v
}

pub fn bytes_u16s(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect()
}

// ---- the registry text format (registry.c load_keys/save_subkeys, unicode.c) ----

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}
fn is_xdigit(c: u8) -> bool {
    c.is_ascii_hexdigit()
}
fn to_hex(c: u8) -> u16 {
    if c.is_ascii_digit() {
        (c - b'0') as u16
    } else {
        (c.to_ascii_lowercase() - b'a' + 10) as u16
    }
}

const UTF8_LENGTH: [u8; 128] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, //
    0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    1, //
    2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
const UTF8_MASK: [u32; 4] = [0x7f, 0x1f, 0x0f, 0x07];
const UTF8_MINVAL: [u32; 4] = [0x0, 0x80, 0x800, 0x10000];

/// `parse_strW(buffer, &len, src, endchar)`: the string (with Wine's terminating 0 included,
/// as `*len` counts it) and the number of source bytes read including the delimiter; `None`
/// when the delimiter is missing (Wine returns -1). `src` ends at its first NUL (C string).
pub fn parse_strw(src: &[u8], endchar: u8) -> Option<(Vec<u16>, usize)> {
    let at = |i: usize| -> u8 { src.get(i).copied().unwrap_or(0) };
    let mut dest: Vec<u16> = Vec::with_capacity(
        src.iter()
            .position(|&c| c == endchar || c == 0)
            .unwrap_or(src.len())
            + 1,
    );
    let mut p = 0usize;
    while at(p) != 0 && at(p) != endchar {
        // a run of plain ASCII
        let c = at(p);
        if c != b'\\' && c < 0x80 {
            dest.push(c as u16);
            p += 1;
            continue;
        }
        if at(p) == b'\\' {
            p += 1;
            if at(p) == 0 {
                break;
            }
            let esc = match at(p) {
                b'a' => Some(7u16),
                b'b' => Some(8),
                b'e' => Some(27),
                b'f' => Some(12),
                b'n' => Some(10),
                b'r' => Some(13),
                b't' => Some(9),
                b'v' => Some(11),
                _ => None,
            };
            if let Some(c) = esc {
                dest.push(c);
                p += 1;
                continue;
            }
            match at(p) {
                b'x' => {
                    p += 1;
                    if !is_xdigit(at(p)) {
                        dest.push(b'x' as u16);
                    } else {
                        let mut v = to_hex(at(p));
                        p += 1;
                        for _ in 0..3 {
                            if is_xdigit(at(p)) {
                                v = v.wrapping_mul(16).wrapping_add(to_hex(at(p)));
                                p += 1;
                            }
                        }
                        dest.push(v);
                    }
                    continue;
                }
                b'0'..=b'7' => {
                    let mut v = (at(p) - b'0') as u16;
                    p += 1;
                    for _ in 0..2 {
                        if (b'0'..=b'7').contains(&at(p)) {
                            v = v * 8 + (at(p) - b'0') as u16;
                            p += 1;
                        }
                    }
                    dest.push(v);
                    continue;
                }
                _ => {} // unrecognized escape: fall through to normal char handling
            }
        }
        let ch = at(p);
        p += 1;
        if ch < 0x80 {
            dest.push(ch as u16);
            continue;
        }
        let charlen = UTF8_LENGTH[(ch - 0x80) as usize] as usize;
        let mut res = ch as u32 & UTF8_MASK[charlen];
        let mut ok = charlen > 0;
        let mut k = charlen;
        while ok && k > 0 {
            let c = at(p) ^ 0x80;
            if c >= 0x40 {
                ok = false;
                break;
            }
            res = (res << 6) | c as u32;
            p += 1;
            k -= 1;
        }
        if !ok || res < UTF8_MINVAL[charlen] || res > 0x10ffff {
            continue; // ignore invalid char
        }
        if res <= 0xffff {
            dest.push(res as u16);
        } else {
            let r = res - 0x10000;
            dest.push(0xd800 | (r >> 10) as u16);
            dest.push(0xdc00 | (r & 0x3ff) as u16);
        }
    }
    dest.push(0);
    if at(p) == 0 {
        return None; // delimiter not found
    }
    Some((dest, p + 1))
}

/// `dump_strW(str, len, f, escape)`: append, return the number of bytes written.
pub fn dump_strw(out: &mut Vec<u8>, s: &[u16], escape: [u8; 2]) -> usize {
    const ESCAPES: &[u8; 32] = b".......abtnvfr.............e....";
    let start = out.len();
    for (i, &c) in s.iter().enumerate() {
        let next = s.get(i + 1).copied();
        if c > 127 {
            if next.is_some_and(|n| n < 128 && is_xdigit(n as u8)) {
                out.extend_from_slice(format!("\\x{c:04x}").as_bytes());
            } else {
                out.extend_from_slice(format!("\\x{c:x}").as_bytes());
            }
            continue;
        }
        if c < 32 {
            let e = ESCAPES[c as usize];
            if e != b'.' {
                out.push(b'\\');
                out.push(e);
            } else if next.is_some_and(|n| (b'0' as u16..=b'7' as u16).contains(&n)) {
                out.extend_from_slice(format!("\\{c:03o}").as_bytes());
            } else {
                out.extend_from_slice(format!("\\{c:o}").as_bytes());
            }
            continue;
        }
        let b = c as u8;
        if b == b'\\' || b == escape[0] || b == escape[1] {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.len() - start
}

/// `strtoul(s, &end, 16)`: (value as C's unsigned long, bytes consumed; 0 when no digits).
fn strtoul16(s: &[u8]) -> (u64, usize) {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut p = 0;
    while is_space(at(p)) {
        p += 1;
    }
    let mut neg = false;
    if at(p) == b'+' || at(p) == b'-' {
        neg = at(p) == b'-';
        p += 1;
    }
    if at(p) == b'0' && (at(p + 1) | 0x20) == b'x' && is_xdigit(at(p + 2)) {
        p += 2;
    }
    let start = p;
    let mut v: u64 = 0;
    let mut overflow = false;
    while is_xdigit(at(p)) {
        match v
            .checked_mul(16)
            .and_then(|x| x.checked_add(to_hex(at(p)) as u64))
        {
            Some(x) => v = x,
            None => overflow = true,
        }
        p += 1;
    }
    if p == start {
        return (0, 0);
    }
    if overflow {
        return (u64::MAX, p);
    }
    (if neg { v.wrapping_neg() } else { v }, p)
}

/// `sscanf(s, " %u", &v) == 1`
fn scan_u32(s: &[u8]) -> Option<u32> {
    let at = |i: usize| s.get(i).copied().unwrap_or(0);
    let mut p = 0;
    while is_space(at(p)) {
        p += 1;
    }
    let mut neg = false;
    if at(p) == b'+' || at(p) == b'-' {
        neg = at(p) == b'-';
        p += 1;
    }
    let start = p;
    let mut v: u64 = 0;
    let mut overflow = false;
    while at(p).is_ascii_digit() {
        match v
            .checked_mul(10)
            .and_then(|x| x.checked_add((at(p) - b'0') as u64))
        {
            Some(x) => v = x,
            None => overflow = true,
        }
        p += 1;
    }
    if p == start {
        return None;
    }
    let v = if overflow {
        u64::MAX
    } else if neg {
        v.wrapping_neg()
    } else {
        v
    };
    Some(v as u32)
}

/// Lines as Wine's `read_next_line` returns them.
struct Lines<'a> {
    data: &'a [u8],
    pos: usize,
    line: u32,
}

impl<'a> Lines<'a> {
    fn next_line(&mut self) -> Option<&'a [u8]> {
        self.line += 1;
        if self.pos >= self.data.len() {
            return None;
        }
        let rest = &self.data[self.pos..];
        let (mut l, adv, full) = match rest.iter().position(|&c| c == b'\n') {
            Some(i) => (&rest[..i], i + 1, true),
            None => (rest, rest.len(), false),
        };
        self.pos += adv;
        if full && l.last() == Some(&b'\r') {
            l = &l[..l.len() - 1];
        }
        // a C string: stops at the first NUL
        if let Some(z) = l.iter().position(|&c| c == 0) {
            l = &l[..z];
        }
        Some(l)
    }
}

// Malformed lines met by loads on this thread (the snapshot builder refuses a load
// that met one).
thread_local! { static READ_ERRORS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }

fn file_read_error(err: &str, filename: Option<&str>, line: u32, buf: &[u8]) {
    READ_ERRORS.with(|c| c.set(c.get().wrapping_add(1)));
    eprintln!(
        "{}:{}: {} '{}'",
        filename.unwrap_or("<fd>"),
        line,
        err,
        String::from_utf8_lossy(buf)
    );
}

/// `parse_hex`: (bytes, consumed) or None.
fn parse_hex(buf: &[u8], out: &mut Vec<u8>) -> Option<usize> {
    let at = |i: usize| buf.get(i).copied().unwrap_or(0);
    let mut p = 0;
    // fast path: "xx," as Wine writes it (anything else takes strtoul's path below)
    while p + 2 < buf.len() && is_xdigit(buf[p]) && is_xdigit(buf[p + 1]) && buf[p + 2] == b',' {
        out.push((to_hex(buf[p]) * 16 + to_hex(buf[p + 1])) as u8);
        p += 3;
    }
    while is_xdigit(at(p)) {
        let (val, n) = strtoul16(&buf[p..]);
        if n == 0 || val > 0xff {
            return None;
        }
        out.push(val as u8);
        p += n;
        while is_space(at(p)) {
            p += 1;
        }
        if at(p) == b',' {
            p += 1;
        }
        while is_space(at(p)) {
            p += 1;
        }
    }
    Some(p)
}

fn hash_mix(mut h: u64, v: u64) -> u64 {
    h ^= v
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(h << 6)
        .wrapping_add(h >> 2);
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

/// `hash_data` of UTF-16 text (its little-endian bytes, without copying them).
fn hash_u16(h: u64, s: &[u16]) -> u64 {
    // SAFETY: a u16 slice viewed as its bytes (this is a little-endian host, like the format).
    hash_data(h, unsafe {
        core::slice::from_raw_parts(s.as_ptr() as *const u8, s.len() * 2)
    })
}

fn hash_data(mut h: u64, data: &[u8]) -> u64 {
    h = hash_mix(h, data.len() as u64);
    let (chunks, rem) = data.as_chunks::<8>();
    for c in chunks {
        h = hash_mix(h, u64::from_le_bytes(*c));
    }
    let mut w = [0u8; 8];
    w[..rem.len()].copy_from_slice(rem);
    hash_mix(h, u64::from_le_bytes(w))
}

/// A read-only view of a key arena: the live one ([`Reg::tree`]) or a background save's
/// snapshot ([`SaveJob`]). Hashing and the `.reg` text are computed from it.
pub struct Tree<'a> {
    pub keys: &'a Arena,
    pub prefix_type: PrefixType,
}

impl Tree<'_> {
    #[inline]
    pub fn k(&self, id: KeyId) -> &Key {
        self.keys[id as usize].as_deref().expect("live key")
    }

    pub fn get_parent(&self, key: KeyId) -> Option<KeyId> {
        let k = self.k(key);
        if k.name.is_some() { k.parent } else { None }
    }

    fn prefix_type_num(&self) -> u64 {
        match self.prefix_type {
            PrefixType::Unknown => 0,
            PrefixType::B32 => 1,
            PrefixType::B64 => 2,
        }
    }

    /// `tree_hash` (patch 0023's class).
    pub fn tree_hash(&self, key: KeyId, mut h: u64) -> u64 {
        let k = self.k(key);
        h = hash_mix(h, 0x6b6579);
        h = hash_mix(h, (k.flags & (KEY_VOLATILE | KEY_SYMLINK)) as u64);
        h = hash_u16(h, k.class().map_or(&[][..], |c| c));
        for v in k.values.iter() {
            h = hash_u16(h, &v.name);
            h = hash_mix(h, v.ty as u64);
            h = hash_data(h, v.data.as_deref().unwrap_or(&[]));
        }
        for &s in k.subkeys.iter() {
            h = hash_u16(h, self.k(s).name.as_deref().unwrap_or(&[]));
            h = self.tree_hash(s, h);
        }
        h = hash_mix(h, 0x656e64);
        if h != 0 { h } else { 1 }
    }

    fn hash_subkeys(&self, key: KeyId, base: KeyId, mut h: u64) -> u64 {
        let k = self.k(key);
        if k.flags & KEY_VOLATILE != 0 {
            return h;
        }
        h = hash_mix(h, 0x6b6579);
        if key != base {
            h = hash_u16(h, k.name.as_deref().unwrap_or(&[]));
        }
        if !k.values.is_empty()
            || k.subkeys.is_empty()
            || k.class().is_some()
            || k.flags & KEY_SYMLINK != 0
        {
            h = hash_mix(h, if k.flags & KEY_SYMLINK != 0 { 2 } else { 1 });
            if let Some(c) = k.class() {
                h = hash_u16(h, c);
            }
            for v in k.values.iter() {
                h = hash_u16(h, &v.name);
                h = hash_mix(h, v.ty as u64);
                h = hash_data(h, v.data.as_deref().unwrap_or(&[]));
            }
        }
        for &s in k.subkeys.iter() {
            h = self.hash_subkeys(s, base, h);
        }
        hash_mix(h, 0x656e64)
    }

    pub fn hash_branch(&self, key: KeyId) -> u64 {
        self.hash_subkeys(key, key, hash_mix(0x6d76, self.prefix_type_num()))
    }

    // ---- saving ----

    fn dump_path(&self, key: KeyId, base: Option<KeyId>, out: &mut Vec<u8>) {
        if let Some(p) = self.get_parent(key)
            && Some(p) != base
        {
            self.dump_path(p, base, out);
            out.extend_from_slice(b"\\\\");
        }
        dump_strw(out, self.k(key).name.as_deref().unwrap_or(&[]), *b"[]");
    }

    fn dump_value(v: &Value, out: &mut Vec<u8>) {
        let mut count;
        if !v.name.is_empty() {
            out.push(b'"');
            count = 1 + dump_strw(out, &v.name, *b"\"\"");
            out.extend_from_slice(b"\"=");
            count += 2;
        } else {
            out.extend_from_slice(b"@=");
            count = 2;
        }
        let data = v.data.as_deref().unwrap_or(&[]);
        match v.ty {
            REG_SZ | REG_EXPAND_SZ | REG_MULTI_SZ
                if data.len() >= 2
                    && data.len().is_multiple_of(2)
                    && data[data.len() - 2..] == [0, 0] =>
            {
                if v.ty != REG_SZ {
                    let _ = write!(out, "str({:x}):", v.ty);
                }
                out.push(b'"');
                dump_strw(out, &bytes_u16s(&data[..data.len() - 2]), *b"\"\"");
                out.extend_from_slice(b"\"\n");
                return;
            }
            REG_DWORD if data.len() == 4 => {
                let dw = u32::from_le_bytes(data.try_into().unwrap());
                let _ = writeln!(out, "dword:{dw:08x}");
                return;
            }
            _ => {}
        }
        let start = out.len();
        if v.ty == REG_BINARY {
            out.extend_from_slice(b"hex:");
        } else {
            let _ = write!(out, "hex({:x}):", v.ty);
        }
        count += out.len() - start;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for (i, &b) in data.iter().enumerate() {
            out.extend_from_slice(&[HEX[(b >> 4) as usize], HEX[(b & 15) as usize]]);
            count += 2;
            if i + 1 < data.len() {
                out.push(b',');
                count += 1;
                if count > 76 {
                    out.extend_from_slice(b"\\\n  ");
                    count = 2;
                }
            }
        }
        out.push(b'\n');
    }

    fn save_subkeys(&self, key: KeyId, base: KeyId, out: &mut Vec<u8>) {
        let k = self.k(key);
        if k.flags & KEY_VOLATILE != 0 {
            return;
        }
        if !k.values.is_empty()
            || k.subkeys.is_empty()
            || k.class().is_some()
            || k.flags & KEY_SYMLINK != 0
        {
            out.extend_from_slice(b"\n[");
            if key != base {
                self.dump_path(key, Some(base), out);
            }
            // (wrapping, as Wine's C does: #time comes from guest-writable hive text; fuzz_tests)
            let secs = (k.modif.wrapping_sub(TICKS_1601_TO_1970) / TICKS_PER_SEC) as u32;
            let _ = write!(
                out,
                "] {secs}\n#time={:x}{:08x}\n",
                (k.modif >> 32) as u32,
                k.modif as u32
            );
            if let Some(c) = k.class() {
                out.extend_from_slice(b"#class=\"");
                dump_strw(out, c, *b"\"\"");
                out.extend_from_slice(b"\"\n");
            }
            if k.flags & KEY_SYMLINK != 0 {
                out.extend_from_slice(b"#link\n");
            }
            for v in k.values.iter() {
                Self::dump_value(v, out);
            }
        }
        for &s in k.subkeys.iter() {
            self.save_subkeys(s, base, out);
        }
    }

    /// `save_all_subkeys`: the whole text of a branch file.
    pub fn save_all_subkeys(&self, key: KeyId) -> Vec<u8> {
        self.save_all_subkeys_sized(key, 0)
    }

    /// [`Tree::save_all_subkeys`] into a buffer of at least `size` bytes.
    pub fn save_all_subkeys_sized(&self, key: KeyId, size: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(size.max(1 << 16));
        out.extend_from_slice(b"WINE REGISTRY Version 2\n;; All keys relative to ");
        self.dump_path(key, None, &mut out);
        out.push(b'\n');
        match self.prefix_type {
            PrefixType::B32 => out.extend_from_slice(b"\n#arch=win32\n"),
            PrefixType::B64 => out.extend_from_slice(b"\n#arch=win64\n"),
            PrefixType::Unknown => {}
        }
        self.save_subkeys(key, key, &mut out);
        out
    }
}

impl Reg {
    pub fn tree(&self) -> Tree<'_> {
        Tree {
            keys: &self.keys,
            prefix_type: self.prefix_type,
        }
    }

    pub fn tree_hash(&self, key: KeyId, h: u64) -> u64 {
        self.tree().tree_hash(key, h)
    }

    pub fn hash_branch(&self, key: KeyId) -> u64 {
        self.tree().hash_branch(key)
    }

    /// `save_all_subkeys`: the whole text of a branch file.
    pub fn save_all_subkeys(&self, key: KeyId) -> Vec<u8> {
        self.tree().save_all_subkeys(key)
    }

    // ---- loading ----

    fn update_key_time(&mut self, key: KeyId, modif: i64) {
        let mut cur = Some(key);
        while let Some(k) = cur {
            if self.k(k).modif != 0 {
                break;
            }
            self.km(k).modif = modif;
            cur = self.get_parent(k);
        }
    }

    fn load_global_option(&mut self, buf: &[u8], filename: Option<&str>, line: u32) -> bool {
        if let Some(p) = buf.strip_prefix(b"#arch=") {
            let ty = match p {
                b"win32" => PrefixType::B32,
                b"win64" => PrefixType::B64,
                _ => {
                    file_read_error("Unknown architecture", filename, line, buf);
                    self.set_error(STATUS_NOT_REGISTRY_FILE);
                    return false;
                }
            };
            if self.prefix_type == PrefixType::Unknown {
                self.prefix_type = ty;
            } else if ty != self.prefix_type {
                file_read_error("Mismatched architecture", filename, line, buf);
                self.set_error(STATUS_NOT_REGISTRY_FILE);
                return false;
            }
        }
        true
    }

    fn load_key_option(&mut self, key: KeyId, buf: &[u8]) -> bool {
        if let Some(p) = buf.strip_prefix(b"#time=") {
            let mut modif: i64 = 0;
            for &c in p {
                if !is_xdigit(c) {
                    break;
                }
                modif = (modif << 4) | to_hex(c) as i64;
            }
            self.update_key_time(key, modif);
        }
        if let Some(p) = buf.strip_prefix(b"#class=") {
            let Some(p) = p.strip_prefix(b"\"") else {
                return false;
            };
            let Some((s, _)) = parse_strw(p, b'"') else {
                return false;
            };
            // (Wine keeps the terminating 0 that parse_strW counts)
            self.km(key).set_class(Some(s));
        }
        if buf.starts_with(b"#link") {
            self.km(key).flags |= KEY_SYMLINK;
        }
        true
    }

    fn get_prefix_len(&self, key: KeyId, name: &[u8], filename: Option<&str>, line: u32) -> i32 {
        let Some((s, _)) = parse_strw(name, b']') else {
            file_read_error("Malformed key", filename, line, name);
            return 0;
        };
        let end = s
            .iter()
            .position(|&c| c == 0 || c == b'\\' as u16)
            .unwrap_or(s.len());
        let first = &s[..end];
        let mut k = key;
        let mut res = 1;
        while k != self.root {
            if self.names_equal(first, self.k(k).name.as_deref().unwrap_or(&[])) {
                break;
            }
            match self.get_parent(k) {
                Some(p) => k = p,
                None => break,
            }
            res += 1;
        }
        if k == self.root { 0 } else { res }
    }

    fn load_key(
        &mut self,
        base: KeyId,
        buf: &[u8],
        prefix_len: i32,
        modif: &mut i64,
        filename: Option<&str>,
        line: u32,
    ) -> Option<KeyId> {
        let Some((s, res)) = parse_strw(buf, b']') else {
            file_read_error("Malformed key", filename, line, buf);
            return None;
        };
        *modif = match scan_u32(&buf[res..]) {
            Some(m) => m as i64 * TICKS_PER_SEC + TICKS_1601_TO_1970,
            None => self.now,
        };
        let mut p = 0usize;
        let mut prefix_len = prefix_len;
        while prefix_len != 0 && s[p] != 0 {
            let c = s[p];
            p += 1;
            if c == b'\\' as u16 {
                prefix_len -= 1;
            }
        }
        if s[p] == 0 {
            if prefix_len > 1 {
                file_read_error("Malformed key", filename, line, buf);
                return None;
            }
            return Some(base); // empty key name, return base key
        }
        let name = &s[p..s.len() - 1];
        self.create_key_recursive(base, name, 0)
    }

    fn parse_value_name(
        &mut self,
        key: KeyId,
        buf: &[u8],
        filename: Option<&str>,
        line: u32,
    ) -> Option<(usize, usize)> {
        let at = |i: usize| buf.get(i).copied().unwrap_or(0);
        let (name, mut len) = if buf.first() == Some(&b'@') {
            (Vec::new(), 1usize)
        } else {
            match parse_strw(&buf[1..], b'"') {
                Some((mut s, r)) => {
                    s.pop(); // terminating null
                    (s, r + 1)
                }
                None => {
                    file_read_error("Malformed value name", filename, line, buf);
                    return None;
                }
            }
        };
        while is_space(at(len)) {
            len += 1;
        }
        if at(len) != b'=' {
            file_read_error("Malformed value name", filename, line, buf);
            return None;
        }
        len += 1;
        while is_space(at(len)) {
            len += 1;
        }
        let (found, index) = self.find_value(key, &name);
        let i = match found {
            Some(i) => i,
            None => {
                if name.len() > MAX_VALUE_LEN {
                    self.set_error(STATUS_NAME_TOO_LONG);
                    return None;
                }
                let name = self.sh16(&name);
                grow_snug(self.km(key).values_mut());
                self.km(key).values_mut().insert(
                    index,
                    Value {
                        name,
                        ty: REG_NONE,
                        data: None,
                    },
                );
                index
            }
        };
        Some((i, len))
    }

    fn load_value(
        &mut self,
        key: KeyId,
        buf: &[u8],
        lines: &mut Lines,
        filename: Option<&str>,
    ) -> bool {
        let line = lines.line;
        let Some((vi, len)) = self.parse_value_name(key, buf, filename, line) else {
            return false;
        };
        let rest = &buf[len..];
        // get_data_type
        const TYPES: [(&[u8], i64, u32); 7] = [
            (b"\"", REG_SZ as i64, REG_SZ),
            (b"str:\"", REG_SZ as i64, REG_SZ),
            (b"str(2):\"", REG_EXPAND_SZ as i64, REG_SZ),
            (b"str(7):\"", REG_MULTI_SZ as i64, REG_SZ),
            (b"hex:", REG_BINARY as i64, REG_BINARY),
            (b"dword:", REG_DWORD as i64, REG_DWORD),
            (b"hex(", -1, REG_BINARY),
        ];
        let mut parsed: Option<(u32, u32, usize)> = None;
        for (tag, ty, pty) in TYPES {
            if !rest.starts_with(tag) {
                continue;
            }
            if ty != -1 {
                parsed = Some((ty as u32, pty, tag.len()));
            } else {
                let (v, n) = strtoul16(&rest[4..]);
                let end = 4 + n;
                if rest.get(end..end + 2) == Some(b"):") {
                    parsed = Some((v as u32, pty, end + 2));
                }
            }
            break;
        }
        let ok = 'parse: {
            let Some((ty, pty, n)) = parsed else {
                break 'parse None;
            };
            let mut b = &rest[n..];
            let data: Vec<u8> = match pty {
                REG_SZ => match parse_strw(b, b'"') {
                    Some((s, _)) => u16s_bytes(&s),
                    None => break 'parse None,
                },
                REG_DWORD => (strtoul16(b).0 as u32).to_le_bytes().to_vec(),
                _ => {
                    let mut out = Vec::new();
                    loop {
                        let Some(r) = parse_hex(b, &mut out) else {
                            break 'parse None;
                        };
                        b = &b[r..];
                        while b.first().is_some_and(|&c| is_space(c)) {
                            b = &b[1..];
                        }
                        if b.is_empty() {
                            break;
                        }
                        if b[0] != b'\\' {
                            break 'parse None;
                        }
                        match lines.next_line() {
                            Some(l) => b = l,
                            None => break 'parse None,
                        }
                        while b.first().is_some_and(|&c| is_space(c)) {
                            b = &b[1..];
                        }
                    }
                    out
                }
            };
            Some((ty, data))
        };
        let ok = ok.map(|(ty, data)| (ty, (!data.is_empty()).then(|| self.sh8(&data))));
        let v = &mut self.km(key).values_mut()[vi];
        match ok {
            Some((ty, data)) => {
                v.data = data;
                v.ty = ty;
                true
            }
            None => {
                file_read_error("Malformed value", filename, lines.line, buf);
                v.data = None;
                v.ty = REG_NONE;
                false
            }
        }
    }

    /// `load_keys(key, filename, f, prefix_len)`.
    pub fn load_keys(
        &mut self,
        key: KeyId,
        filename: Option<&str>,
        text: &[u8],
        mut prefix_len: i32,
    ) {
        let mut lines = Lines {
            data: text,
            pos: 0,
            line: 0,
        };
        let mut modif = self.now;
        let mut subkey: Option<KeyId> = None;
        match lines.next_line() {
            Some(l) if l == b"WINE REGISTRY Version 2" => {}
            _ => {
                self.set_error(STATUS_NOT_REGISTRY_FILE);
                return;
            }
        }
        while let Some(l) = lines.next_line() {
            let mut p = l;
            while p.first().is_some_and(|&c| is_space(c)) {
                p = &p[1..];
            }
            match p.first().copied().unwrap_or(0) {
                b'[' => {
                    if let Some(s) = subkey {
                        self.update_key_time(s, modif);
                    }
                    if prefix_len == -1 {
                        prefix_len = self.get_prefix_len(key, &p[1..], filename, lines.line);
                    }
                    let line = lines.line;
                    subkey = self.load_key(key, &p[1..], prefix_len, &mut modif, filename, line);
                    if subkey.is_none() {
                        file_read_error("Error creating key", filename, line, l);
                    }
                }
                b'@' | b'"' => match subkey {
                    Some(s) => {
                        self.load_value(s, p, &mut lines, filename);
                    }
                    None => file_read_error("Value without key", filename, lines.line, l),
                },
                b'#' => match subkey {
                    Some(s) => {
                        self.load_key_option(s, p);
                    }
                    None => {
                        if !self.load_global_option(p, filename, lines.line) {
                            break;
                        }
                    }
                },
                b';' | 0 => {}
                _ => file_read_error("Unrecognized input", filename, lines.line, l),
            }
        }
        if let Some(s) = subkey {
            self.update_key_time(s, modif);
        }
    }

    /// `load_init_registry_from_file`: true when the file exists. File `f` of [`snap::HIVES`]
    /// comes from `snap` when given (and its keys fit), else from `src`; `cap` records what
    /// the load produced (the snapshot builder).
    fn load_init_file(
        &mut self,
        src: &HiveSource,
        f: usize,
        key: KeyId,
        snap: Option<&'static Snap>,
        cap: Option<&mut snap::Builder>,
    ) -> bool {
        let filename = snap::HIVES[f];
        let flags_before = self.flags_of(key);
        let first = self.keys.len() as KeyId;
        let errors = READ_ERRORS.with(std::cell::Cell::get);
        let (exists, loaded) = if let Some(s) = snap
            && self.load_snapshot_file(s, f, key)
        {
            self.stats.snapshot_files += 1;
            if f == 0 && self.prefix_type == PrefixType::Unknown {
                self.prefix_type = s.prefix_type;
            }
            (true, true)
        } else {
            let text = match src {
                HiveSource::Dir(dir) => read_unmappable(&dir.join(filename)).map(Text::Map),
                HiveSource::Texts(t) => t[f]
                    .map(Text::Slice)
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into()),
            };
            let mut loaded = false;
            if let Ok(text) = &text {
                let text: &[u8] = text;
                self.clear_error();
                // one key per "[" line, and a margin for the parent keys a path creates: the
                // table is sized once instead of doubling (each earlier copy stayed dirty in
                // the allocator)
                let n = text
                    .split(|&c| c == b'\n')
                    .filter(|l| l.first() == Some(&b'['))
                    .count();
                self.keys.reserve_exact(n + n / 4);
                self.load_keys(key, Some(filename), text, 0);
                if self.err == STATUS_NOT_REGISTRY_FILE {
                    eprintln!("{filename} is not a valid registry file");
                    if let Some(c) = cap {
                        c.refuse(format!("{filename} is not a registry file"));
                    }
                    return true;
                }
                loaded = self.err == 0;
            }
            (text.is_ok(), loaded)
        };
        if let Some(c) = cap {
            if !exists || !loaded || READ_ERRORS.with(std::cell::Cell::get) != errors {
                c.refuse(format!("{filename}: missing or not loaded without errors"));
            } else if f == 0 {
                c.set_prefix(self.prefix_type);
            }
            let end = self.keys.len() as KeyId;
            if let Err(e) = c.add_file(self, f, key, flags_before, first..end) {
                c.refuse(e);
            }
        }
        self.branches.push(Branch {
            key,
            filename: filename.to_string(),
            loaded,
            has_hash: false,
            hash: 0,
            // (the file's size: a first save formats into one buffer of about that size)
            text_len: match src {
                HiveSource::Dir(dir) => {
                    std::fs::metadata(dir.join(filename)).map_or(0, |m| m.len() as usize)
                }
                HiveSource::Texts(t) => t[f].map_or(0, <[u8]>::len),
            },
        });
        self.km(key).extra_refs += 1;
        self.km(key).permanent = true;
        exists
    }

    /// `init_registry`'s registry part. `user_path` is `User\S-1-5-...`, `machines` Wine's
    /// supported machines (the first is native), `default_type` the prefix type to use when
    /// there is no system.reg.
    pub fn init_registry(
        &mut self,
        dir: &std::path::Path,
        user_path: &[u16],
        machines: &[u16],
        default_type: PrefixType,
    ) {
        self.init_registry_from(
            &HiveSource::Dir(dir),
            user_path,
            machines,
            default_type,
            None,
            None,
        );
    }

    /// [`Reg::init_registry`] from `src`, rebuilding the hives from `snap` instead of parsing
    /// them when its hive key and casemap match (true then). `cap` records the loads for a
    /// snapshot ([`snap::Builder`]).
    pub fn init_registry_from(
        &mut self,
        src: &HiveSource,
        user_path: &[u16],
        machines: &[u16],
        default_type: PrefixType,
        snap: Option<&'static Snap>,
        mut cap: Option<&mut snap::Builder>,
    ) -> bool {
        // a parse shares the snapshot's strings whatever hives it reads (only equal bytes);
        // the snapshot rebuilds the hives itself only when it was made from these very texts
        self.intern = snap;
        let snap = snap.filter(|s| {
            s.casemap_sha == snap::casemap_sha(&self.casemap)
                && Some(s.hive_key) == src.hive_key(Some(s.lens))
        });
        let hklm = self
            .create_key_recursive(self.root, &w("Machine"), self.now)
            .expect("Machine");
        if !self.load_init_file(src, 0, hklm, snap, cap.as_deref_mut()) {
            self.prefix_type = default_type;
            let now = self.now;
            if let Some(key) = self.create_key_recursive(hklm, &w("System\\CurrentControlSet"), now)
            {
                self.km(key).flags |= KEY_SYMLINK;
                let target = u16s_bytes(&w("\\Registry\\Machine\\System\\ControlSet001"));
                self.set_value(key, &w("SymbolicLinkValue"), REG_LINK, &target);
            }
        } else if self.prefix_type == PrefixType::Unknown {
            self.prefix_type = PrefixType::B32;
        }
        let now = self.now;
        let def = self
            .create_key_recursive(self.root, &w("User\\.Default"), now)
            .expect("User\\.Default");
        self.load_init_file(src, 1, def, snap, cap.as_deref_mut());
        let hkcu = self
            .create_key_recursive(self.root, user_path, now)
            .expect("HKCU");
        self.load_init_file(src, 2, hkcu, snap, cap);
        for &m in machines.iter().skip(1) {
            let name = match m {
                0x14c => "Software\\Classes\\Wow6432Node",
                0x1c4 => "Software\\Classes\\WowAA32Node",
                _ => continue,
            };
            if let Some(k) = self.create_key_recursive(hklm, &w(name), now) {
                self.km(k).flags |= KEY_WOWSHARE;
            }
        }
        if let Some(k) = self.create_key_recursive(
            hklm,
            &w("Software\\Microsoft\\Windows NT\\CurrentVersion\\Perflib\\009"),
            now,
        ) {
            self.km(k).flags |= KEY_PREDEF;
        }
        self.intern = None;
        // A branch read without error from its file starts clean
        for i in 0..self.branches.len() {
            if !self.branches[i].loaded {
                continue;
            }
            let k = self.branches[i].key;
            self.make_clean(k);
            self.branches[i].hash = self.hash_branch(k);
            self.branches[i].has_hash = true;
        }
        self.clear_error();
        self.stats.snapshot_files == 3
    }

    /// The first half of `periodic_save` / `flush_registry`, on the request thread: snapshot
    /// the arena (one reference count per key; writes from here on copy the keys they touch)
    /// and mark every dirty branch clean, so that a change during the save dirties it again.
    /// None when no branch is dirty. [`SaveJob::run`] does the rest anywhere, then
    /// [`Reg::finish_save`] takes its result back (registry.md section 5).
    pub fn begin_save(&mut self, dir: &std::path::Path) -> Option<SaveJob> {
        let mut items = Vec::new();
        for (i, b) in self.branches.iter().enumerate() {
            if self.is_dirty(b.key) {
                items.push(SaveItem {
                    branch: i,
                    key: b.key,
                    filename: b.filename.clone(),
                    prev_hash: b.has_hash.then_some(b.hash),
                    size: b.text_len + b.text_len / 8,
                });
            }
        }
        if items.is_empty() {
            return None;
        }
        // clean = one increment, snapshot = one count per 64 keys: the request thread's whole
        // share of a save is O(branches + keys / 64) (registry.md section 5.2)
        self.bump_epoch();
        Some(SaveJob {
            keys: self.keys.clone(),
            prefix_type: self.prefix_type,
            dir: dir.to_path_buf(),
            items,
        })
    }

    /// The last half of a save, on the request thread: record what was written; a branch whose
    /// write failed is dirty again (the next save retries it, as Wine's `save_branch` leaves it
    /// dirty).
    pub fn finish_save(&mut self, done: SaveDone) {
        for r in done.results {
            match r.result {
                Ok(written) => {
                    let b = &mut self.branches[r.branch];
                    b.hash = r.hash;
                    b.has_hash = true;
                    if let Some(len) = written {
                        b.text_len = len;
                        self.stats.saves += 1;
                    }
                }
                Err(e) => {
                    eprintln!(
                        "vmmate-server: could not save registry branch to {}: {e}",
                        self.branches[r.branch].filename
                    );
                    let key = self.branches[r.branch].key;
                    if self.keys.get(key as usize).is_some_and(Option::is_some) {
                        self.make_dirty(key);
                    }
                }
            }
        }
    }

    /// Save every dirty branch now, on this thread (`periodic_save` / `flush_registry`).
    pub fn flush(&mut self, dir: &std::path::Path) {
        if let Some(job) = self.begin_save(dir) {
            let done = job.run();
            self.finish_save(done);
        }
    }

    /// Whether a key changed since the save that last covered it.
    pub fn is_dirty(&self, key: KeyId) -> bool {
        self.k(key).dgen == self.dgen
    }

    pub fn any_dirty(&self) -> bool {
        self.branches.iter().any(|b| self.is_dirty(b.key))
    }

    /// Key names, value names and value data that still point into a hive snapshot.
    pub fn shared_slices(&self) -> usize {
        self.keys
            .iter()
            .flatten()
            .map(|k| {
                k.name.as_ref().is_some_and(|n| n.is_shared()) as usize
                    + k.values
                        .iter()
                        .map(|v| {
                            v.name.is_shared() as usize
                                + v.data.as_ref().is_some_and(|d| d.is_shared()) as usize
                        })
                        .sum::<usize>()
            })
            .sum()
    }

    /// Whether two registries hold the same state, key by key (ids, serials, names, values,
    /// links, flags, times, classes, references) and branch by branch: the snapshot builder's
    /// check of a snapshot against the parse it records, and the `--roundtrip` gate's.
    pub fn same_as(&self, o: &Reg) -> Result<(), String> {
        if self.keys.len() != o.keys.len()
            || self.free_ids != o.free_ids
            || self.next_serial != o.next_serial
            || self.root != o.root
            || self.prefix_type != o.prefix_type
        {
            return Err(format!(
                "tables: {} / {} keys, prefix {:?} / {:?}",
                self.keys.len(),
                o.keys.len(),
                self.prefix_type,
                o.prefix_type
            ));
        }
        for (i, (a, b)) in self.keys.iter().zip(o.keys.iter()).enumerate() {
            let (a, b) = match (a, b) {
                (None, None) => continue,
                (Some(a), Some(b)) => (a, b),
                _ => return Err(format!("key {i}: live in one only")),
            };
            let same = a.name == b.name
                && a.parent == b.parent
                && a.subkeys == b.subkeys
                && a.wow6432node == b.wow6432node
                && a.values.len() == b.values.len()
                && a.values
                    .iter()
                    .zip(b.values.iter())
                    .all(|(x, y)| x.name == y.name && x.ty == y.ty && x.data == y.data)
                && a.flags == b.flags
                && (a.dgen == self.dgen) == (b.dgen == o.dgen)
                && a.modif == b.modif
                && a.serial == b.serial
                && a.class() == b.class()
                && a.sd() == b.sd()
                && a.notify().len() == b.notify().len()
                && a.handle_count == b.handle_count
                && a.extra_refs == b.extra_refs
                && a.permanent == b.permanent;
            if !same {
                return Err(format!(
                    "key {i} ({}) differs",
                    String::from_utf16_lossy(&self.full_name(i as KeyId))
                ));
            }
        }
        let br = |r: &Reg| -> Vec<(KeyId, String, bool, bool, u64)> {
            r.branches
                .iter()
                .map(|b| (b.key, b.filename.clone(), b.loaded, b.has_hash, b.hash))
                .collect()
        };
        if br(self) != br(o) {
            return Err("branches differ".into());
        }
        Ok(())
    }
}

/// One dirty branch of a [`SaveJob`].
struct SaveItem {
    branch: usize,
    key: KeyId,
    filename: String,
    /// the hash of the text last written (or loaded), if known
    prev_hash: Option<u64>,
    /// buffer size for the text
    size: usize,
}

/// A save of the dirty branches from a snapshot of the arena ([`Reg::begin_save`]): runs on
/// the saver thread (or inline for a flush), never touches the live registry.
pub struct SaveJob {
    keys: Arena,
    prefix_type: PrefixType,
    dir: std::path::PathBuf,
    items: Vec<SaveItem>,
}

/// What a [`SaveJob`] did, for [`Reg::finish_save`].
pub struct SaveDone {
    results: Vec<SaveResult>,
}

struct SaveResult {
    branch: usize,
    hash: u64,
    /// Ok(Some(text length)) written, Ok(None) unchanged, Err the write failed
    result: std::io::Result<Option<usize>>,
}

impl SaveJob {
    /// The snapshot (host tests).
    #[cfg(test)]
    pub fn keys_for_test(&self) -> &Arena {
        &self.keys
    }

    /// Hash each branch, and format and write (crash-safe) the ones whose text changed.
    pub fn run(self) -> SaveDone {
        let tree = Tree {
            keys: &self.keys,
            prefix_type: self.prefix_type,
        };
        let results = self
            .items
            .iter()
            .map(|it| {
                let hash = tree.hash_branch(it.key);
                let result = if it.prev_hash == Some(hash) {
                    Ok(None)
                } else {
                    let text = tree.save_all_subkeys_sized(it.key, it.size);
                    write_branch_file(&self.dir, &it.filename, &text).map(|()| Some(text.len()))
                };
                SaveResult {
                    branch: it.branch,
                    hash,
                    result,
                }
            })
            .collect();
        SaveDone { results }
    }
}

/// `fsync(2)` (std's `sync_all` is F_FULLFSYNC on macOS: a drive cache flush, ~10x slower).
fn fsync(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid open descriptor.
    if unsafe { libc::fsync(f.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Remove the temporary files a killed save left in the hive directory (`reg<pid>-<n>.tmp` in
/// hex, [`write_branch_file`]'s names; regular files only). A save killed between create and
/// rename leaves its temporary file (up to the hive's size, 12 MB); the hive itself is the old
/// one or the new one. Run once at the server's start, before any save of this process: a
/// file carrying our own pid is then a dead process's (the pid was reused) and goes too. A
/// file whose writer is another live process is left alone (the previous session's server may
/// still be writing its exit save while this one starts). Wine's own `reg<pid><n>.tmp` names
/// (no separator: the pid cannot be told from the count) are left alone. Returns the count
/// removed.
pub fn remove_stale_temps(dir: &std::path::Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let me = std::process::id();
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((pid, count)) = name
            .strip_prefix("reg")
            .and_then(|r| r.strip_suffix(".tmp"))
            .and_then(|r| r.split_once('-'))
        else {
            continue;
        };
        let hex =
            |t: &str| !t.is_empty() && t.len() <= 8 && t.bytes().all(|b| b.is_ascii_hexdigit());
        if !hex(pid) || !hex(count) {
            continue;
        }
        let Ok(pid) = u32::from_str_radix(pid, 16) else {
            continue;
        };
        if pid != me && pid_alive(pid) {
            continue;
        }
        // (symlink_metadata: a symlink named like a temporary file is left alone)
        if std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.file_type().is_file())
            && std::fs::remove_file(e.path()).is_ok()
        {
            n += 1;
        }
    }
    n
}

/// Whether `pid` names a running process (signal 0: EPERM still means it exists).
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for the process; no signal is sent
    let ok = unsafe { libc::kill(pid, 0) } == 0;
    ok || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// `save_branch`'s file handling: a file that is not regular or has several links is written
/// in place, anything else through a temporary file renamed over it.
fn write_branch_file(dir: &std::path::Path, name: &str, text: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(name);
    if let Ok(md) = std::fs::symlink_metadata(&path)
        && std::fs::OpenOptions::new().write(true).open(&path).is_ok()
    {
        use std::os::unix::fs::MetadataExt;
        if !md.file_type().is_file() || md.nlink() > 1 {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)?;
            return f.write_all(text).and_then(|_| fsync(&f));
        }
    }
    let pid = std::process::id();
    for count in 0u32.. {
        // (the separator lets the start's cleanup read the writer's pid back: remove_stale_temps)
        let tmp = dir.join(format!("reg{pid:x}-{count:x}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o666)
            .open(&tmp)
        {
            Ok(mut f) => {
                // crash-safe (docs/designs/registry.md): the new text is on the device before
                // the rename makes it the hive, and the rename before the save reports success,
                // so a kernel panic leaves the old file or the new one, never a torn or empty one.
                // fsync (not F_FULLFSYNC): ordering against a crash of this Mac, a few ms a save.
                let r = f
                    .write_all(text)
                    .and_then(|_| f.flush())
                    .and_then(|_| fsync(&f));
                drop(f);
                if let Err(e) = r.and_then(|_| std::fs::rename(&tmp, &path)) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
                if let Ok(d) = std::fs::File::open(dir) {
                    let _ = fsync(&d);
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---- request handlers (registry.c / handle.c / directory.c DECL_HANDLERs) ----

/// `struct object_attributes` parsed from request data (`get_req_object_attributes`).
pub struct ObjAttr<'a> {
    pub rootdir: u32,
    pub attributes: u32,
    pub sd: Option<&'a [u8]>,
    pub name: Vec<u16>,
    /// the data after the object attributes (`get_req_data_after_objattr`)
    pub after: Option<&'a [u8]>,
}

/// `get_req_object_attributes`: Err(status) on malformed data.
pub fn parse_objattr(data: &[u8]) -> Result<ObjAttr<'_>, u32> {
    use crate::proto::get32;
    if data.is_empty() {
        return Ok(ObjAttr {
            rootdir: 0,
            attributes: 0,
            sd: None,
            name: Vec::new(),
            after: None,
        });
    }
    let (Some(rootdir), Some(attributes), Some(sd_len), Some(name_len)) = (
        get32(data, 0),
        get32(data, 4),
        get32(data, 8),
        get32(data, 12),
    ) else {
        return Err(STATUS_ACCESS_VIOLATION);
    };
    let (sd_len, name_len) = (sd_len as usize, name_len as usize);
    let size = data.len();
    if size < 16 || size - 16 < sd_len || size - 16 - sd_len < name_len {
        return Err(STATUS_ACCESS_VIOLATION);
    }
    let sd = &data[16..16 + sd_len];
    if sd_len > 0 && !sec::sd_is_valid(sd) {
        return Err(sec::STATUS_INVALID_SECURITY_DESCR);
    }
    if name_len & 1 != 0 || name_len >= 65534 {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    // (Wine: name = (WCHAR *)(attr + 1) + sd_len / sizeof(WCHAR))
    let noff = 16 + (sd_len & !1);
    let name = bytes_u16s(data.get(noff..noff + name_len).unwrap_or(&[]));
    let asize = (16 + (sd_len & !1) + (name_len & !1) + 3) & !3;
    let after = if asize >= size {
        None
    } else {
        Some(&data[asize..])
    };
    Ok(ObjAttr {
        rootdir,
        attributes,
        sd: (sd_len > 0).then_some(sd),
        name,
        after,
    })
}

/// `get_req_unicode_str`
fn req_str(data: &[u8]) -> Vec<u16> {
    bytes_u16s(&data[..data.len() & !1])
}

fn g32(b: &[u8], off: usize) -> u32 {
    crate::proto::get32(b, off).unwrap_or(0)
}
fn p32(f: &mut [u8; 64], off: usize, v: u32) {
    f[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

impl Reg {
    fn need_token(&self, ctx: &Ctx, rep: &mut Reply) -> bool {
        if ctx.token.is_none() {
            rep.need_token = true;
            return true;
        }
        false
    }

    fn publish_opened(&mut self, pid: u32, key: KeyId, handle: u32) {
        if handle == 0 {
            return;
        }
        let access = self
            .get_entry(pid, handle)
            .map_or(0, |e| e.access & !RESERVED_ALL);
        if access & (KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS) != 0 {
            self.vmm_publish(key, true);
        }
    }

    /// Handle one request; returns the reply struct (error in the header). `rep.need_token`
    /// asks the bridge for the caller's token (no state changed).
    pub fn dispatch(
        &mut self,
        op: u32,
        ctx: &Ctx,
        req: &[u8],
        data: &[u8],
        extra: &[u8],
        rep: &mut Reply,
    ) -> [u8; 64] {
        use crate::proto::*;
        let mut f = [0u8; 64];
        self.clear_error();
        if (op as usize) < self.stats.requests.len() {
            self.stats.requests[op as usize] += 1;
        }
        let pid = ctx.pid;
        match op {
            OP_CREATE_KEY => 'h: {
                let mut access = g32(req, 12);
                let options = g32(req, 16);
                let oa = match parse_objattr(data) {
                    Ok(o) => o,
                    Err(e) => {
                        self.set_error(e);
                        break 'h;
                    }
                };
                if oa.sd.is_some() && self.need_token(ctx, rep) {
                    break 'h;
                }
                if !ctx.wow64 {
                    access = (access & !KEY_WOW64_32KEY) | KEY_WOW64_64KEY;
                }
                let mut parent = None;
                if oa.rootdir != 0 {
                    match self.get_hkey_obj(pid, oa.rootdir, 0) {
                        Some(p) => parent = Some(p),
                        None => break 'h,
                    }
                }
                let Some(key) = self.create_key(
                    parent,
                    &oa.name,
                    options,
                    access,
                    oa.attributes,
                    oa.sd,
                    ctx.token,
                ) else {
                    break 'h;
                };
                let existed = self.err == STATUS_OBJECT_NAME_EXISTS;
                if existed && self.k(key).sd().is_some() && ctx.token.is_none() {
                    rep.need_token = true;
                    break 'h;
                }
                if let Some(class) = oa.after {
                    let cl = class.len() & !1;
                    self.km(key).set_class(Some(bytes_u16s(&class[..cl])));
                    self.vmm_changed(key);
                }
                let h = if existed {
                    self.alloc_handle(pid, key, access, oa.attributes, ctx.token)
                        .unwrap_or(0)
                } else {
                    self.alloc_handle_no_check(pid, key, access, oa.attributes)
                };
                p32(&mut f, 8, h);
                self.publish_opened(pid, key, h);
                if existed && h != 0 {
                    // the next create of this existing key is answered by the mirror
                    let err = self.err;
                    self.publish_walk(parent, &oa.name, Self::wow_view(access));
                    self.err = err;
                }
            }
            OP_OPEN_KEY => 'h: {
                let parent_h = g32(req, 12);
                let mut access = g32(req, 16);
                let attributes = g32(req, 20);
                let name = req_str(data);
                if !ctx.wow64 {
                    access = (access & !KEY_WOW64_32KEY) | KEY_WOW64_64KEY;
                }
                let mut parent = None;
                if parent_h != 0 {
                    match self.get_hkey_obj(pid, parent_h, 0) {
                        Some(p) => parent = Some(p),
                        None => break 'h,
                    }
                }
                let Some(key) = self.open_key(parent, &name, access, attributes) else {
                    if self.err == STATUS_OBJECT_NAME_NOT_FOUND {
                        // the next open of this missing key is answered by the mirror
                        let err = self.err;
                        self.publish_walk(parent, &name, Self::wow_view(access));
                        self.err = err;
                    }
                    break 'h;
                };
                match self.alloc_handle(pid, key, access, attributes, ctx.token) {
                    Ok(h) => {
                        p32(&mut f, 8, h);
                        self.publish_opened(pid, key, h);
                        if h != 0 {
                            // only after the access check passed: a denied caller publishes
                            // nothing (and keys with a security descriptor never are)
                            let err = self.err;
                            self.publish_walk(parent, &name, Self::wow_view(access));
                            self.err = err;
                        }
                    }
                    Err(()) => rep.need_token = true,
                }
            }
            OP_DELETE_KEY => {
                if let Some(key) = self.get_handle_obj(pid, g32(req, 12), sec::DELETE) {
                    self.delete_key(key, false);
                }
            }
            OP_FLUSH_KEY => {
                self.get_hkey_obj(pid, g32(req, 12), 0);
            }
            OP_ENUM_KEY => {
                let index = g32(req, 16) as i32;
                let class = g32(req, 20) as i32;
                let access = if index == -1 {
                    0
                } else {
                    KEY_ENUMERATE_SUB_KEYS
                };
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), access) {
                    self.enum_key(key, index, class, ctx.reply_max, &mut f, &mut rep.data);
                    self.vmm_publish(key, true);
                    if index >= 0 && (index as usize) < self.k(key).subkeys.len() {
                        let s = self.k(key).subkeys[index as usize];
                        self.vmm_publish(s, false);
                    }
                }
            }
            OP_SET_KEY_VALUE => 'h: {
                let ty = g32(req, 16);
                let namelen = g32(req, 20) as usize;
                if namelen > data.len() {
                    self.set_error(STATUS_INVALID_PARAMETER);
                    break 'h;
                }
                let name = bytes_u16s(&data[..namelen & !1]);
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), KEY_SET_VALUE) {
                    self.set_value(key, &name, ty, &data[namelen..]);
                }
            }
            OP_GET_KEY_VALUE => {
                let name = req_str(data);
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), KEY_QUERY_VALUE) {
                    let (ty, total) = self.get_value(key, &name, ctx.reply_max, &mut rep.data);
                    p32(&mut f, 8, ty as u32);
                    p32(&mut f, 12, total);
                    self.vmm_publish(key, true);
                }
            }
            OP_ENUM_KEY_VALUE => {
                let index = g32(req, 16) as i32;
                let class = g32(req, 20) as i32;
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), KEY_QUERY_VALUE) {
                    self.enum_value(key, index, class, ctx.reply_max, &mut f, &mut rep.data);
                    self.vmm_publish(key, true);
                }
            }
            OP_DELETE_KEY_VALUE => {
                let name = req_str(data);
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), KEY_SET_VALUE) {
                    self.delete_value(key, &name);
                }
            }
            OP_LOAD_REGISTRY => 'h: {
                // extra: u32 file status, then the file's content
                let oa = match parse_objattr(data) {
                    Ok(o) => o,
                    Err(e) => {
                        self.set_error(e);
                        break 'h;
                    }
                };
                if self.need_token(ctx, rep) {
                    break 'h;
                }
                if !ctx
                    .token
                    .is_some_and(|t| t.has_privilege(sec::SE_RESTORE_PRIVILEGE))
                {
                    self.set_error(sec::STATUS_PRIVILEGE_NOT_HELD);
                    break 'h;
                }
                let mut parent = None;
                if oa.rootdir != 0 {
                    match self.get_hkey_obj(pid, oa.rootdir, 0) {
                        Some(p) => parent = Some(p),
                        None => break 'h,
                    }
                }
                let fst = g32(extra, 0);
                if fst != 0 {
                    // (Wine creates the key first, then fails on the file: the key stays)
                    if self
                        .create_key(parent, &oa.name, 0, KEY_WOW64_64KEY, 0, oa.sd, ctx.token)
                        .is_some()
                    {
                        self.set_error(fst);
                    }
                    break 'h;
                }
                // regf-load: a regf file is parsed before the key is made (hivefile.rs)
                let (name, sd, token) = (&oa.name, oa.sd, ctx.token);
                self.load_key_file(extra.get(4..).unwrap_or(&[]), |r| {
                    r.create_key(parent, name, 0, KEY_WOW64_64KEY, 0, sd, token)
                });
            }
            OP_UNLOAD_REGISTRY => 'h: {
                if self.need_token(ctx, rep) {
                    break 'h;
                }
                if !ctx
                    .token
                    .is_some_and(|t| t.has_privilege(sec::SE_RESTORE_PRIVILEGE))
                {
                    self.set_error(sec::STATUS_PRIVILEGE_NOT_HELD);
                    break 'h;
                }
                let parent_h = g32(req, 12);
                let attributes = g32(req, 16);
                let name = req_str(data);
                let mut parent = None;
                if parent_h != 0 {
                    match self.get_hkey_obj(pid, parent_h, 0) {
                        Some(p) => parent = Some(p),
                        None => break 'h,
                    }
                }
                if let Some(key) = self.open_key(parent, &name, KEY_WOW64_64KEY, attributes) {
                    // (a count every process's deferred closes are applied to first: dq.rs
                    // looks_at_others)
                    if self.k(key).handle_count > 0 {
                        self.set_error(STATUS_CANNOT_DELETE);
                    } else if self.k(key).permanent {
                        self.set_error(STATUS_ACCESS_DENIED);
                    } else {
                        self.delete_key(key, true);
                    }
                }
            }
            OP_SAVE_REGISTRY => 'h: {
                if self.need_token(ctx, rep) {
                    break 'h;
                }
                if !ctx
                    .token
                    .is_some_and(|t| t.has_privilege(sec::SE_BACKUP_PRIVILEGE))
                {
                    self.set_error(sec::STATUS_PRIVILEGE_NOT_HELD);
                    break 'h;
                }
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), 0) {
                    // regf-load: a regf hive (fixed offset 24: NtSaveKeyEx's format, 0 = standard)
                    rep.extra = self.save_key_file(key, g32(req, 24));
                }
            }
            OP_RESTORE_KEY => 'h: {
                // regf-load: NtRestoreKey. fixed: save_registry's (hkey 12, file 16), flags 24;
                // extra: u32 file status, then the file's content
                if self.need_token(ctx, rep) {
                    break 'h;
                }
                if !ctx
                    .token
                    .is_some_and(|t| t.has_privilege(sec::SE_RESTORE_PRIVILEGE))
                {
                    self.set_error(sec::STATUS_PRIVILEGE_NOT_HELD);
                    break 'h;
                }
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), 0) {
                    let fst = g32(extra, 0);
                    if fst != 0 {
                        self.set_error(fst);
                    } else {
                        self.restore_key(key, g32(req, 24), extra.get(4..).unwrap_or(&[]));
                    }
                }
            }
            OP_SET_REGISTRY_NOTIFICATION => {
                // extra: u32 event status, u32 shm index, u32 duplicate handle
                let hkey = g32(req, 12);
                if let Some(key) = self.get_hkey_obj(pid, hkey, KEY_NOTIFY) {
                    let est = g32(extra, 0);
                    if est != 0 {
                        self.set_error(est);
                    } else {
                        let ev = EventRef {
                            shm_idx: g32(extra, 4),
                            owner: pid,
                            dup: g32(extra, 8),
                        };
                        let i = match self
                            .k(key)
                            .notify()
                            .iter()
                            .position(|n| n.pid == pid && n.hkey == hkey)
                        {
                            Some(i) => i,
                            None => {
                                let n = Notify {
                                    events: Vec::new(),
                                    subtree: g32(req, 20) != 0,
                                    filter: g32(req, 24),
                                    hkey,
                                    pid,
                                };
                                self.km(key).notify_mut().insert(0, n);
                                0
                            }
                        };
                        self.km(key).notify_mut()[i].events.push(ev);
                        self.resets.push(ev.shm_idx);
                        self.set_error(STATUS_PENDING);
                    }
                }
            }
            OP_RENAME_KEY => {
                let name = req_str(data);
                if let Some(key) = self.get_hkey_obj(pid, g32(req, 12), KEY_WRITE) {
                    self.rename_key(key, &name);
                }
            }
            OP_CLOSE_HANDLE => {
                let e = self.close_handle(pid, g32(req, 12));
                self.set_error(e);
            }
            OP_SET_HANDLE_INFO => {
                let r = self.set_handle_flags(pid, g32(req, 12), g32(req, 20), g32(req, 16));
                p32(&mut f, 8, r as u32);
            }
            OP_DUP_HANDLE => 'h: {
                // extra: u32 src pid, u32 dst pid, u32 dst status (Wine's answer for dst_process)
                let src_handle = g32(req, 16);
                let access = g32(req, 24);
                let attributes = g32(req, 28);
                let options = g32(req, 32);
                let (src, dst, dst_status) = (g32(extra, 0), g32(extra, 4), g32(extra, 8));
                if options & 0x10000 != 0 {
                    // DUPLICATE_MAKE_GLOBAL: no global key handles here
                    self.set_error(STATUS_INVALID_PARAMETER);
                    break 'h;
                }
                let mut res = 0u32;
                if dst_status != 0 {
                    self.set_error(dst_status);
                } else {
                    match self.duplicate_handle(
                        src, src_handle, dst, access, attributes, options, ctx.token,
                    ) {
                        Ok(h) => res = h,
                        Err(()) => {
                            rep.need_token = true;
                            break 'h;
                        }
                    }
                }
                p32(&mut f, 8, res);
                if options & DUPLICATE_CLOSE_SOURCE != 0 && (src != dst || src_handle != res) {
                    let saved = self.err;
                    self.close_handle(src, src_handle);
                    self.err = saved;
                }
            }
            OP_COMPARE_OBJECTS => 'h: {
                // extra: u32 status of a handle that is not ours (0 when it is valid), u32 which
                // one it is (0 none, 1 first, 2 second)
                let (first, second) = (g32(req, 12), g32(req, 16));
                let (fst, which) = (g32(extra, 0), g32(extra, 4));
                let a = if which == 1 {
                    if fst != 0 {
                        self.set_error(fst);
                        break 'h;
                    }
                    None
                } else {
                    match self.get_handle_obj(pid, first, 0) {
                        Some(k) => Some(k),
                        None => break 'h,
                    }
                };
                let b = if which == 2 {
                    if fst != 0 {
                        self.set_error(fst);
                        break 'h;
                    }
                    None
                } else {
                    match self.get_handle_obj(pid, second, 0) {
                        Some(k) => Some(k),
                        None => break 'h,
                    }
                };
                if a.is_none() || a != b {
                    self.set_error(STATUS_NOT_SAME_OBJECT);
                }
            }
            OP_SET_OBJECT_PERMANENCE => {
                let permanent = g32(req, 16) != 0;
                let access = if permanent { 0 } else { sec::DELETE };
                if let Some(key) = self.get_handle_obj(pid, g32(req, 12), access) {
                    let k = self.km(key);
                    if permanent && !k.permanent {
                        k.permanent = true;
                        k.extra_refs += 1;
                    } else if !permanent && k.permanent {
                        k.permanent = false;
                        k.extra_refs -= 1;
                        self.maybe_destroy(key);
                    }
                }
            }
            OP_GET_OBJECT_INFO => {
                let h = g32(req, 12);
                if let Some(key) = self.get_handle_obj(pid, h, 0) {
                    let access = self
                        .get_entry(pid, h)
                        .map_or(0, |e| e.access & !RESERVED_ALL);
                    let k = self.k(key);
                    let linked = (k.name.is_some() && k.parent.is_some()) as u32;
                    p32(&mut f, 8, access);
                    // (Wine reads the count while the handler holds its own reference; every
                    // process's deferred closes are applied first: dq.rs looks_at_others)
                    p32(&mut f, 12, linked + k.handle_count + k.extra_refs + 1);
                    p32(&mut f, 16, k.handle_count);
                }
            }
            OP_GET_OBJECT_NAME => {
                if let Some(key) = self.get_handle_obj(pid, g32(req, 12), 0)
                    && let Some(name) = self.key_full_name(key)
                {
                    let total = name.len() * 2;
                    p32(&mut f, 8, total as u32);
                    if total > ctx.reply_max {
                        self.set_error(STATUS_INFO_LENGTH_MISMATCH);
                    }
                    let b = u16s_bytes(&name);
                    rep.data.extend_from_slice(&b[..total.min(ctx.reply_max)]);
                }
            }
            OP_GET_OBJECT_TYPE => {
                if self.get_handle_obj(pid, g32(req, 12), 0).is_some() {
                    let name = w("Key");
                    let size = 44 + name.len() * 2;
                    if size <= ctx.reply_max {
                        let handles: u32 = self
                            .procs
                            .values()
                            .map(|p| {
                                (p.handles.iter().flatten().count()
                                    + p.local.iter().flatten().count())
                                    as u32
                            })
                            .sum();
                        let objs = self.key_count() as u32;
                        self.type_max.0 = self.type_max.0.max(objs);
                        self.type_max.1 = self.type_max.1.max(handles);
                        let m = KEY_MAPPING;
                        for v in [
                            (name.len() * 2) as u32,
                            19,
                            objs,
                            handles,
                            self.type_max.0,
                            self.type_max.1,
                            KEY_VALID_ACCESS,
                            m.read,
                            m.write,
                            m.exec,
                            m.all,
                        ] {
                            rep.data.extend_from_slice(&v.to_le_bytes());
                        }
                        rep.data.extend_from_slice(&u16s_bytes(&name));
                    } else {
                        self.set_error(STATUS_BUFFER_OVERFLOW);
                    }
                }
            }
            OP_GET_SECURITY_OBJECT => 'h: {
                let info = g32(req, 16);
                let mut access = sec::READ_CONTROL;
                if info & sec::SACL_SECURITY_INFORMATION != 0 {
                    access |= sec::ACCESS_SYSTEM_SECURITY;
                }
                let Some(key) = self.get_handle_obj(pid, g32(req, 12), access) else {
                    break 'h;
                };
                let sd = self
                    .k(key)
                    .sd()
                    .cloned()
                    .unwrap_or_else(sec::key_default_sd);
                let Some(p) = sec::Sd::parse(&sd) else {
                    break 'h;
                };
                let control = p.control & !sec::SE_SELF_RELATIVE;
                let owner = if info & sec::OWNER_SECURITY_INFORMATION != 0 {
                    p.owner.unwrap_or(&[])
                } else {
                    &[]
                };
                let group = if info & sec::GROUP_SECURITY_INFORMATION != 0 {
                    p.group.unwrap_or(&[])
                } else {
                    &[]
                };
                let labels;
                let sacl: &[u8] = if info & sec::SACL_SECURITY_INFORMATION != 0 && p.sacl_present()
                {
                    p.sacl.unwrap_or(&[])
                } else if info & sec::LABEL_SECURITY_INFORMATION != 0
                    && p.sacl_present()
                    && p.sacl.is_some()
                {
                    labels = sec::extract_security_labels(p.sacl.unwrap_or(&[]));
                    &labels
                } else {
                    &[]
                };
                let dacl = if info & sec::DACL_SECURITY_INFORMATION != 0 && p.dacl_present() {
                    p.dacl.unwrap_or(&[])
                } else {
                    &[]
                };
                let len = 20 + owner.len() + group.len() + sacl.len() + dacl.len();
                p32(&mut f, 8, len as u32);
                if len <= ctx.reply_max {
                    for v in [
                        control,
                        owner.len() as u32,
                        group.len() as u32,
                        sacl.len() as u32,
                        dacl.len() as u32,
                    ] {
                        rep.data.extend_from_slice(&v.to_le_bytes());
                    }
                    for part in [owner, group, sacl, dacl] {
                        rep.data.extend_from_slice(part);
                    }
                } else {
                    self.set_error(STATUS_BUFFER_TOO_SMALL);
                }
            }
            OP_SET_SECURITY_OBJECT => 'h: {
                let info = g32(req, 16);
                if !sec::sd_is_valid(data) {
                    self.set_error(STATUS_ACCESS_VIOLATION);
                    break 'h;
                }
                let mut access = 0;
                if info
                    & (sec::OWNER_SECURITY_INFORMATION
                        | sec::GROUP_SECURITY_INFORMATION
                        | sec::LABEL_SECURITY_INFORMATION)
                    != 0
                {
                    access |= sec::WRITE_OWNER;
                }
                if info & sec::SACL_SECURITY_INFORMATION != 0 {
                    access |= sec::ACCESS_SYSTEM_SECURITY;
                }
                if info & sec::DACL_SECURITY_INFORMATION != 0 {
                    access |= sec::WRITE_DAC;
                }
                let Some(key) = self.get_handle_obj(pid, g32(req, 12), access) else {
                    break 'h;
                };
                if self.need_token(ctx, rep) {
                    break 'h;
                }
                let old = self.k(key).sd().cloned();
                match sec::set_sd_defaults(old.as_deref(), data, info, ctx.token) {
                    Ok(Some(new)) => {
                        self.km(key).set_sd(Some(new));
                        // its RK_SD flag is in its parent's record (local opens)
                        self.vmm_changed(key);
                    }
                    Ok(None) => {}
                    Err(e) => self.set_error(e),
                }
            }
            OP_INHERIT => {
                // extra: u32 parent pid, u32 child pid, u32 count (!0 = all), count x u32 handles
                let (parent, child, count) = (g32(extra, 0), g32(extra, 4), g32(extra, 8));
                if count == !0 {
                    self.inherit(parent, child, None);
                } else {
                    let list: Vec<u32> = (0..count as usize)
                        .map(|i| g32(extra, 12 + 4 * i))
                        .collect();
                    self.inherit(parent, child, Some(&list));
                }
            }
            OP_PING => {}
            OP_ADOPT => {
                // fixed: handle, key id, serial (lo, hi), access, attributes
                let serial = g32(req, 20) as u64 | (g32(req, 24) as u64) << 32;
                if self
                    .adopt(
                        pid,
                        g32(req, 12),
                        g32(req, 16),
                        serial,
                        g32(req, 28),
                        g32(req, 32),
                        ctx.token,
                    )
                    .is_err()
                {
                    rep.need_token = true;
                }
            }
            _ => self.set_error(STATUS_INVALID_PARAMETER),
        }
        // (before the reply; `err` is the request's, publishing changes nothing)
        let err = self.err;
        self.vmm_republish();
        f[0..4].copy_from_slice(&err.to_le_bytes());
        p32(&mut f, 4, rep.data.len() as u32);
        f
    }
}

/// ASCII case-insensitive comparison of a key name with `s` (the watched names are ASCII).
fn name_is(n: &[u16], s: &str) -> bool {
    n.len() == s.len()
        && n.iter()
            .zip(s.bytes())
            .all(|(&a, b)| a < 0x80 && (a as u8).eq_ignore_ascii_case(&b))
}

/// The run keys `wineboot` processes when a session starts (HKLM; HKCU uses the first three).
const RUN_KEYS: &[&str] = &[
    "Run",
    "RunOnce",
    "RunOnceEx",
    "RunServices",
    "RunServicesOnce",
];

/// The watched classes of a key whose names from the root (`REGISTRY`, `Machine`, ...) are `c`.
pub fn watch_class_of(c: &[&[u16]]) -> u64 {
    use crate::layout::{CHG_PFRO, CHG_RUN, CHG_SERVICES};
    let at = |i: usize, s: &str| c.get(i).is_some_and(|n| name_is(n, s));
    // `...\Software[\Wow6432Node]\Microsoft\Windows\CurrentVersion\<run key>` from `soft`
    let run_under = |soft: usize, keys: &[&str]| {
        let i = if at(soft + 1, "Wow6432Node") {
            soft + 2
        } else {
            soft + 1
        };
        at(i, "Microsoft")
            && at(i + 1, "Windows")
            && at(i + 2, "CurrentVersion")
            && keys.iter().any(|k| at(i + 3, k))
    };
    if !at(0, "REGISTRY") {
        return 0;
    }
    let mut w = 0;
    if at(1, "Machine") {
        if at(2, "Software") && run_under(2, RUN_KEYS) {
            w |= CHG_RUN;
        }
        let control_set = c.get(3).is_some_and(|n| {
            n.len() > 10 && name_is(&n[..10], "ControlSet") || name_is(n, "CurrentControlSet")
        });
        if at(2, "System") && control_set {
            if c.len() == 6 && at(4, "Control") && at(5, "Session Manager") {
                w |= CHG_PFRO;
            }
            // service creation and configuration: the Services key, a service's own key and
            // its Parameters (ServiceDll); not runtime state below it (Enum, a driver's own data)
            if at(4, "Services") && (c.len() <= 6 || at(6, "Parameters")) {
                w |= CHG_SERVICES;
            }
            // a root-enumerated device instance names a service that starts at boot whatever
            // its start type (Wine services.c, vmmate-svchost root_pnp_services)
            if at(4, "Enum") && at(5, "ROOT") {
                w |= CHG_SERVICES;
            }
        }
    } else if at(1, "User") && at(3, "Software") && run_under(3, &RUN_KEYS[..3]) {
        w |= CHG_RUN;
    }
    w
}

/// A watched key, or a key on the way to one (a prefix of a watched path), excluding the
/// expected `System\\CurrentControlSet` link.
pub fn on_watched_path(c: &[&[u16]]) -> bool {
    if watch_class_of(c) != 0 {
        return true;
    }
    let at = |i: usize, s: &str| c.get(i).is_some_and(|n| name_is(n, s));
    if c.len() < 2 || !at(0, "REGISTRY") {
        return c.len() <= 1;
    }
    // the elements after which a run key follows
    let run_prefix = |soft: usize| {
        let n = c.len();
        if n <= soft + 1 {
            return true;
        }
        let i = if at(soft + 1, "Wow6432Node") {
            soft + 2
        } else {
            soft + 1
        };
        let want = ["Microsoft", "Windows", "CurrentVersion"];
        (i..n).zip(want.iter()).all(|(j, w)| at(j, w)) && n - i <= want.len()
    };
    if at(1, "Machine") {
        match c.len() {
            2 => true,
            _ if at(2, "Software") => run_prefix(2),
            _ if at(2, "System") => {
                c.len() == 3
                    || (c.len() == 4 && !name_is(c[3], "CurrentControlSet"))
                    || (c.len() == 5 && (at(4, "Control") || at(4, "Enum")))
            }
            _ => false,
        }
    } else if at(1, "User") {
        c.len() <= 3 || (at(3, "Software") && run_prefix(3))
    } else {
        false
    }
}

/// `\\Registry\\Machine\\System\\ControlSet` followed by digits (case-insensitive).
fn is_control_set_target(t: &[u16]) -> bool {
    const P: &str = "\\Registry\\Machine\\System\\ControlSet";
    t.len() > P.len()
        && name_is(&t[..P.len()], P)
        && t[P.len()..]
            .iter()
            .all(|&c| (b'0' as u16..=b'9' as u16).contains(&c))
}
