// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The registry mirror's reader: answers `get_key_value`, `enum_key` and `enum_key_value`
//! requests in the client process, from the mapping, exactly as the wineserver's handlers
//! (`server/registry.c` `get_value`, `enum_key`, `enum_value`) would, or reports a miss so
//! the request goes to the server unchanged.
//!
//! Served only when everything is known: the handle is in this process's shadow with the
//! access the server would check, the key's record is present (published from the live key,
//! so neither deleted nor predefined), the information class is one the port covers
//! (VMMate's private tree-hash class is not), and every read validated.
//! Errors other than "no such value" / "no more entries" are always left to the server.

use crate::layout::*;
use core::sync::atomic::{Ordering, fence};

pub const OP_GET_KEY_VALUE: u32 = 1;
pub const OP_ENUM_KEY: u32 = 2;
pub const OP_ENUM_KEY_VALUE: u32 = 3;
/// `open_key` from the mirror (local opens): in `hkey` the parent (0: an absolute name in
/// `name`), `index` the access, `info_class` the attributes, `pad` the RC_* flags; out `total`
/// the new local handle
pub const OP_OPEN_KEY: u32 = 4;
/// `close_handle` of a local handle the server never saw
pub const OP_CLOSE: u32 = 5;
/// `create_key` of a key that exists (no class, no descriptor, not a link: the bridge checks the
/// request): as `OP_OPEN_KEY`, answered STATUS_OBJECT_NAME_EXISTS with a local handle; a missing
/// key is a miss (the server creates it)
pub const OP_CREATE_KEY: u32 = 6;
pub const STATUS_OBJECT_NAME_EXISTS: u32 = 0x4000_0000;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_NO_MORE_ENTRIES: u32 = 0x8000_001a;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xc000_0034;
pub const STATUS_KEY_DELETED: u32 = 0xc000_017c;

pub const KEY_QUERY_VALUE: u32 = 0x0001;
pub const KEY_ENUMERATE_SUB_KEYS: u32 = 0x0008;
pub const KEY_NOTIFY: u32 = 0x0010;
pub const KEY_CREATE_SUB_KEY: u32 = 0x0004;
pub const KEY_SET_VALUE: u32 = 0x0002;
pub const KEY_CREATE_LINK: u32 = 0x0020;
pub const KEY_WOW64_64KEY: u32 = 0x0100;
pub const KEY_WOW64_32KEY: u32 = 0x0200;
pub const KEY_ALL_ACCESS: u32 = 0xf003f;
pub const READ_CONTROL: u32 = 0x0002_0000;
pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
pub const GENERIC_ALL: u32 = 0x1000_0000;
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const GENERIC_READ: u32 = 0x8000_0000;
/// handle flags kept in the access word (`RESERVED_INHERIT | RESERVED_CLOSE_PROTECT`)
pub const RESERVED_ALL: u32 = 3 << 26;
pub const OBJ_CASE_INSENSITIVE: u32 = 0x40;
pub const OBJ_OPENIF: u32 = 0x80;

fn nbytes_of(c: &RegCall) -> usize {
    (c.namelen & !1) as usize
}
/// `pad` flag of `OP_OPEN_KEY`: the caller is a WoW64 process
pub const RC_WOW64: u32 = 1;
const MAX_NAME_LEN: usize = 256;

/// The key type's access mapping and the server's `alloc_handle` adjustments for a key without
/// a security descriptor (server/reg.rs `key_map_access`, `check_object_access`): the access a
/// handle opened with `access` gets; 0 means STATUS_ACCESS_DENIED.
pub fn key_open_access(access: u32) -> u32 {
    let mut a = access;
    if a & GENERIC_READ != 0 {
        a |= READ_CONTROL | KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE;
    }
    if a & GENERIC_WRITE != 0 {
        a |= READ_CONTROL | KEY_CREATE_SUB_KEY | KEY_SET_VALUE;
    }
    if a & GENERIC_EXECUTE != 0 {
        a |= READ_CONTROL | KEY_CREATE_LINK | KEY_NOTIFY | KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE;
    }
    if a & GENERIC_ALL != 0 {
        a |= KEY_ALL_ACCESS;
    }
    a &= !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL);
    a &= !(KEY_WOW64_64KEY | KEY_WOW64_32KEY);
    a &= !RESERVED_ALL;
    if a != 0 && a & MAXIMUM_ALLOWED != 0 {
        a = KEY_ALL_ACCESS;
    }
    a
}

// KEY_INFORMATION_CLASS / KEY_VALUE_INFORMATION_CLASS
pub const KEY_BASIC: i32 = 0;
pub const KEY_NODE: i32 = 1;
pub const KEY_FULL: i32 = 2;
pub const KEY_NAME: i32 = 3;
pub const KEY_CACHED: i32 = 4;
pub const VALUE_BASIC: i32 = 0;
pub const VALUE_FULL: i32 = 1;
pub const VALUE_PARTIAL: i32 = 2;

/// One request and, when served, its reply (the fields the server's reply struct carries).
/// The C bridge (patch 0040, `dlls/ntdll/unix/server.c`) fills the request part from the
/// request it was about to send and copies the reply part into the reply it returns.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RegCall {
    /// request data (`get_key_value`: the value name)
    pub name: *const u8,
    /// the reply data buffer (`wine_server_set_reply`)
    pub reply: *mut u8,
    pub op: u32,
    pub hkey: u32,
    pub index: i32,
    pub info_class: i32,
    pub pid: u32,
    pub namelen: u32,
    pub reply_max: u32,
    // reply
    pub error: u32,
    pub reply_size: u32,
    pub type_: i32,
    pub total: u32,
    pub namelen_out: u32,
    pub subkeys: i32,
    pub max_subkey: i32,
    pub max_class: i32,
    pub values: i32,
    pub max_value: i32,
    pub max_data: i32,
    pub pad: u32,
    pub modif: i64,
}

impl RegCall {
    pub fn new(op: u32) -> RegCall {
        RegCall {
            name: core::ptr::null(),
            reply: core::ptr::null_mut(),
            op,
            hkey: 0,
            index: 0,
            info_class: 0,
            pid: 0,
            namelen: 0,
            reply_max: 0,
            error: 0,
            reply_size: 0,
            type_: 0,
            total: 0,
            namelen_out: 0,
            subkeys: 0,
            max_subkey: 0,
            max_class: 0,
            values: 0,
            max_value: 0,
            max_data: 0,
            pad: 0,
            modif: 0,
        }
    }
    fn clear_reply(&mut self) {
        self.error = 0;
        self.reply_size = 0;
        self.type_ = 0;
        self.total = 0;
        self.namelen_out = 0;
        self.subkeys = 0;
        self.max_subkey = 0;
        self.max_class = 0;
        self.values = 0;
        self.max_value = 0;
        self.max_data = 0;
        self.modif = 0;
    }
}

/// A validated look at one record.
struct Rec {
    off: usize,
    len: usize,
    slot: usize,
    seq: u32,
}

pub struct Reader {
    pub v: View,
    casemap_len: usize,
    /// cached (region, rgen) of this process, 0 = not looked up / none
    region: core::sync::atomic::AtomicU64,
}

const NO_REGION: u64 = 0;

impl Reader {
    /// Check a mapping's header. `server_start` must be the connected server's.
    pub fn new(v: View, server_start: i64) -> Option<Reader> {
        if v.size < TOTAL_SIZE || v.a64(H_MAGIC).load(Ordering::Acquire) != MAGIC {
            return None;
        }
        if v.ld32(H_VERSION) != VERSION
            || v.ld64(H_TOTAL) as usize > v.size
            || v.ld64(H_SERVER_START) as i64 != server_start
        {
            return None;
        }
        let casemap_len = v.ld32(H_CASEMAP_LEN) as usize;
        if casemap_len == 0 || casemap_len > CASEMAP_MAX {
            return None;
        }
        Some(Reader {
            v,
            casemap_len,
            region: core::sync::atomic::AtomicU64::new(NO_REGION),
        })
    }

    fn dir_lookup(&self, pid: u32) -> Option<(usize, u32)> {
        let mut i = hash_u64(pid as u64, DIR_BITS);
        for _ in 0..DIR_SLOTS {
            let d = View::dir_slot(i);
            let p = self.v.a32(d + D_PID).load(Ordering::Acquire);
            if p == PID_EMPTY {
                return None;
            }
            if p == pid {
                let rgen = self.v.ld32(d + D_GEN);
                let r = self.v.ld32(d + D_REGION) as usize;
                fence(Ordering::Acquire);
                if self.v.ld32(d + D_PID) != pid || r >= REGIONS || rgen == 0 {
                    return None;
                }
                return Some((r, rgen));
            }
            i = (i + 1) & (DIR_SLOTS - 1);
        }
        None
    }

    fn my_region(&self, pid: u32) -> Option<(usize, u32)> {
        let c = self.region.load(Ordering::Relaxed);
        if c != NO_REGION && (c >> 48) as u32 == (pid & 0xffff) {
            return Some(((c >> 32) as usize & 0xffff, c as u32));
        }
        let (r, rgen) = self.dir_lookup(pid)?;
        // A process's region does not change while it lives (it goes with its handle table).
        self.region.store(
            ((pid as u64 & 0xffff) << 48) | ((r as u64) << 32) | rgen as u64,
            Ordering::Relaxed,
        );
        Some((r, rgen))
    }

    /// (serial, access, entry offset, seq) of handle `hkey` in this process; a local handle
    /// (local.rs) has no shadow entry (offset 0).
    fn handle(&self, pid: u32, hkey: u32) -> Option<(u64, u32, usize, u32)> {
        if crate::local::index_of(hkey).is_some() {
            let i = crate::local::get(hkey)?;
            // Only a handle the server never saw: an adopted one has no shadow, so a close the
            // server made (another process's DUPLICATE_CLOSE_SOURCE) would go unseen here; its
            // requests are the server's (a write or a notification adopted it anyway).
            if i.state != crate::local::LOCAL {
                return None;
            }
            return Some((i.serial, i.access, 0, 0));
        }
        // vmmate-server's key handles (proto.rs range), or the wineserver's handle_to_index
        let idx = match crate::proto::native_index(hkey) {
            Some(i) => i as usize,
            // (a mirror the native server writes shadows only its own handles: a wineserver
            // handle there would alias a key handle of the same index)
            None if self.v.ld64(H_ROOT_SERIAL) != 0 => return None,
            None => (hkey >> 2).checked_sub(1)? as usize,
        };
        if idx >= REGION_ENTRIES {
            return None;
        }
        let (r, rgen) = self.my_region(pid)?;
        let e = View::shadow(r, idx);
        let seq = self.v.a32(e + S_SEQ).load(Ordering::Acquire);
        if seq & 1 != 0 {
            return None;
        }
        let g = self.v.ld32(e + S_GEN);
        let access = self.v.ld32(e + S_ACCESS);
        let serial = self.v.ld64(e + S_SERIAL);
        fence(Ordering::Acquire);
        if self.v.ld32(e + S_SEQ) != seq || g != rgen || serial == 0 {
            return None;
        }
        Some((serial, access, e, seq))
    }

    fn record(&self, serial: u64, epoch: u64) -> Option<Rec> {
        let ep = epoch as u32;
        let mut i = hash_u64(serial, INDEX_BITS);
        for _ in 0..INDEX_SLOTS {
            let s = View::slot(i);
            let seq = self.v.a32(s + I_SEQ).load(Ordering::Acquire);
            if self.v.ld32(s + I_EPOCH) != ep {
                return None;
            }
            if seq & 1 == 0 && self.v.ld64(s + I_SERIAL) == serial {
                let off = self.v.ld32(s + I_OFF) as usize;
                let len = self.v.ld32(s + I_LEN) as usize;
                fence(Ordering::Acquire);
                if self.v.ld32(s + I_SEQ) != seq || len == 0 {
                    return None;
                }
                if off < HEAP_OFF
                    || len < R_FIXED
                    || !self.v.ok(off, len)
                    || off + len > HEAP_OFF + HEAP_SIZE
                {
                    return None;
                }
                if self.v.rd64(off + R_SERIAL)? != serial {
                    return None;
                }
                return Some(Rec {
                    off,
                    len,
                    slot: s,
                    seq,
                });
            }
            i = (i + 1) & (INDEX_SLOTS - 1);
        }
        None
    }

    fn still(&self, r: &Rec) -> bool {
        self.v.ld32(r.slot + I_SEQ) == r.seq
    }

    /// A field of a record at a checked offset.
    fn f32(&self, r: &Rec, at: usize) -> Option<u32> {
        if at + 4 > r.len {
            return None;
        }
        self.v.rd32(r.off + at)
    }

    /// (offset in the mapping, length) of `len` bytes at record offset `at`, checked.
    fn span(&self, r: &Rec, at: u32, len: u32) -> Option<usize> {
        let (at, len) = (at as usize, len as usize);
        if at.checked_add(len)? > r.len {
            return None;
        }
        Some(r.off + at)
    }

    /// `server/unicode.c` `memicmp_strW` over `len` bytes.
    fn memicmp(&self, a: usize, b: *const u8, len: usize) -> Option<i32> {
        for i in 0..len / 2 {
            let ca = self.v.rd16(a + i * 2)?;
            // SAFETY: `b` is the request's name, valid for `len` bytes.
            let cb = u16::from_le_bytes(unsafe {
                core::ptr::read_unaligned(b.add(i * 2) as *const [u8; 2])
            });
            let d = to_lower(&self.v, self.casemap_len, ca)? as i32
                - to_lower(&self.v, self.casemap_len, cb)? as i32;
            if d != 0 {
                return Some(d);
            }
        }
        Some(0)
    }

    /// Serve one request. True when `c` holds the reply (the request must not go to the
    /// server); false for a miss (nothing in `c` is meaningful, the reply buffer may have
    /// been written).
    pub fn serve(&self, c: &mut RegCall) -> bool {
        match c.op {
            OP_OPEN_KEY | OP_CREATE_KEY => return self.open_key(c),
            OP_CLOSE => {
                if crate::local::close_local(c.hkey) {
                    c.clear_reply();
                    c.error = STATUS_SUCCESS;
                    return true;
                }
                return false;
            }
            _ => {}
        }
        let epoch = self.v.epoch();
        let Some((serial, access, sh, sh_seq)) = self.handle(c.pid, c.hkey) else {
            return false;
        };
        let need = match c.op {
            OP_GET_KEY_VALUE | OP_ENUM_KEY_VALUE => KEY_QUERY_VALUE,
            OP_ENUM_KEY if c.index == -1 => 0,
            OP_ENUM_KEY => KEY_ENUMERATE_SUB_KEYS,
            _ => return false,
        };
        if access & need != need {
            return false; // the server answers STATUS_ACCESS_DENIED
        }
        let Some(rec) = self.record(serial, epoch) else {
            return false;
        };
        c.clear_reply();
        let served = match c.op {
            OP_GET_KEY_VALUE => self.get_value(&rec, c),
            OP_ENUM_KEY_VALUE => self.enum_value(&rec, c),
            _ => self.enum_key(&rec, c, epoch),
        };
        if served.is_none() {
            return false;
        }
        fence(Ordering::Acquire);
        self.still(&rec)
            && (sh == 0 || self.v.ld32(sh + S_SEQ) == sh_seq)
            && self.v.ld64(H_EPOCH) == epoch
    }

    /// Binary search of a record's subkey entries (`nsub` at mapping offset `subs`) for the name
    /// at `want` (`wbytes` bytes, outside the mapping): `None` unreadable, `Some(None)` absent.
    fn find_sub(
        &self,
        rec: &Rec,
        nsub: u32,
        subs: usize,
        want: *const u8,
        wbytes: usize,
    ) -> Option<Option<usize>> {
        let (mut lo, mut hi) = (0i64, nsub as i64 - 1);
        while lo <= hi {
            let i = ((lo + hi) / 2) as usize;
            let e = subs + i * SUB_SIZE;
            let noff = self.v.rd32(e + SUB_NAME_OFF)?;
            let nlen = self.v.rd32(e + SUB_NAMELEN)?;
            let nm = self.span(rec, noff, nlen)?;
            let r = self.name_cmp(nm, nlen as usize, want, wbytes)?;
            if r == 0 {
                return Some(Some(e));
            }
            if r > 0 {
                hi = i as i64 - 1;
            } else {
                lo = i as i64 + 1;
            }
        }
        Some(None)
    }

    /// (serial, key id, RK flags) of the `Wow6432Node` child of a key with RK_WOW, from its
    /// record (content and names needed).
    fn wow_child(&self, rec: &Rec, flags: u32) -> Option<(u64, u32, u32)> {
        if flags & (RF_CONTENT | RF_NAMES) != (RF_CONTENT | RF_NAMES) {
            return None;
        }
        let nsub = self.f32(rec, R_NSUB)?;
        let subs = self.span(
            rec,
            self.f32(rec, R_SUB_OFF)?,
            nsub.checked_mul(SUB_SIZE as u32)?,
        )?;
        let name: [u8; 22] = WOW6432NODE_LE;
        let e = self.find_sub(rec, nsub, subs, name.as_ptr(), name.len())??;
        Some((
            self.v.rd64(e + SUB_SERIAL)?,
            self.v.rd32(e + SUB_KEYID)?,
            self.v.rd32(e + SUB_KFLAGS)?,
        ))
    }

    /// The first local handle index this process may use (process directory, `D_FLOOR`);
    /// `LOCAL_MAX` (no local opens) when it has no directory slot and the server once could
    /// not record a floor (`H_FLOOR_LOST`).
    pub fn local_floor(&self, pid: u32) -> u32 {
        let mut i = hash_u64(pid as u64, DIR_BITS);
        for _ in 0..DIR_SLOTS {
            let d = View::dir_slot(i);
            let p = self.v.a32(d + D_PID).load(Ordering::Acquire);
            if p == PID_EMPTY {
                break;
            }
            if p == pid {
                return self.v.a32(d + D_FLOOR).load(Ordering::Acquire);
            }
            i = (i + 1) & (DIR_SLOTS - 1);
        }
        if self.v.a32(H_FLOOR_LOST).load(Ordering::Acquire) != 0 {
            crate::local::LOCAL_MAX
        } else {
            0
        }
    }

    /// `name_cmp` of a name in the mapping (`a`, `alen` bytes) with the request's (`b`, `blen`
    /// bytes): case-insensitive with the server's table, then the shorter first.
    fn name_cmp(&self, a: usize, alen: usize, b: *const u8, blen: usize) -> Option<i32> {
        let r = self.memicmp(a, b, alen.min(blen))?;
        Some(if r != 0 {
            r
        } else {
            (alen / 2) as i32 - (blen / 2) as i32
        })
    }

    /// `open_key` (server/reg.rs `open_key` + `lookup_named_object` + `alloc_handle`), answered
    /// from the mirror with a local handle (local.rs). A WoW64 process's open without
    /// KEY_WOW64_64KEY walks the 32-bit view as the server does: the parent's redirect to its
    /// `Wow6432Node` (`get_wow6432node`, known from the record: RK_WOW, RK_W64SELF), each step
    /// into a `Wow6432Node` child (`key_lookup_name`), the 64-bit parent of a shared key when it
    /// is the key the walk came from, and the final `grab_wow6432node`. Served only
    /// when the whole walk is plain: every key on the way published with its subkey names, no
    /// symbolic link, the key found without a security descriptor and not predefined, and
    /// (for a handle that reads) the key's own content published; a missing key is answered
    /// STATUS_OBJECT_NAME_NOT_FOUND, as the server does. Everything else is a miss.
    fn open_key(&self, c: &mut RegCall) -> bool {
        const BS: u16 = b'\\' as u16;
        let create = c.op == OP_CREATE_KEY;
        if self.v.a32(H_LOCAL_OPENS).load(Ordering::Acquire) == 0 {
            return false;
        }
        // (64-bit processes: the server adds KEY_WOW64_64KEY)
        let wow = c.pad & RC_WOW64 != 0 && c.index as u32 & KEY_WOW64_64KEY == 0;
        let wow32 = c.index as u32 & KEY_WOW64_32KEY != 0;
        let mut attr = c.info_class as u32;
        if create {
            // create_key_object -> create_named_object: OBJ_OPENIF finds an existing key
            if attr & OBJ_OPENIF == 0 || nbytes_of(c) == 0 {
                return false;
            }
            attr &= !OBJ_OPENIF;
        }
        if attr & !OBJ_CASE_INSENSITIVE != 0 {
            return false; // OBJ_OPENLINK, OBJ_INHERIT, ...: the server
        }
        let access = key_open_access(c.index as u32);
        if access == 0 {
            return false;
        }
        let nbytes = (c.namelen & !1) as usize;
        if nbytes >= 65534 || (nbytes > 0 && c.name.is_null()) {
            return false;
        }
        let ch = |i: usize| -> u16 {
            // SAFETY: i < nbytes / 2, and the request's name holds nbytes bytes.
            u16::from_le_bytes(unsafe {
                core::ptr::read_unaligned(c.name.add(i * 2) as *const [u8; 2])
            })
        };
        let n = nbytes / 2;
        let epoch = self.v.epoch();
        // records read on the way (slot, seq), validated at the end
        let mut seen: [(usize, u32); 40] = [(0, 0); 40];
        let mut nseen = 0usize;
        let mut sh_check = (0usize, 0u32);
        let mut serial;
        let mut keyid = 0;
        let mut kflags = 0;
        let mut from_entry = false;
        let mut pos;
        if c.hkey != 0 {
            let Some((s, _, sh, sh_seq)) = self.handle(c.pid, c.hkey) else {
                return false;
            };
            if n > 0 && ch(0) == BS {
                return false; // STATUS_OBJECT_PATH_SYNTAX_BAD: the server's
            }
            sh_check = (sh, sh_seq);
            serial = s;
            pos = 0;
        } else {
            const REG: [u8; 8] = *b"REGISTRY";
            let rs = self.v.ld64(H_ROOT_SERIAL);
            if rs == 0 || n < 9 || ch(0) != BS {
                return false;
            }
            for (i, &b) in REG.iter().enumerate() {
                let x = ch(1 + i);
                let ok = if attr & OBJ_CASE_INSENSITIVE != 0 {
                    x < 128 && (x as u8).to_ascii_uppercase() == b
                } else {
                    x == b as u16
                };
                if !ok {
                    return false;
                }
            }
            pos = 9;
            if pos < n {
                if ch(pos) != BS {
                    return false;
                }
                pos += 1;
                if pos >= n || ch(pos) == BS {
                    return false; // "\REGISTRY\" and "\REGISTRY\\x": the server's
                }
            }
            serial = rs;
        }
        // the 32-bit view (`wow`): the parent's redirect at the first record, a step into the
        // Wow6432Node child at the next, the final grab once; `prev` the serial of the parent of
        // the key read next (0 unknown)
        let mut redirect = wow && c.hkey != 0 && is_wow_name(&ch, 0, n) == Some(false);
        if wow && c.hkey != 0 && !redirect && is_wow_name(&ch, 0, n).is_none() {
            return false;
        }
        let mut jump = false;
        let mut grabbed = false;
        let mut prev = 0u64;
        let mut found = true;
        loop {
            let Some(rec) = self.record(serial, epoch) else {
                return false;
            };
            if nseen == seen.len() {
                return false;
            }
            seen[nseen] = (rec.slot, rec.seq);
            nseen += 1;
            let Some(flags) = self.f32(&rec, R_FLAGS) else {
                return false;
            };
            if !from_entry {
                let (Some(id), Some(kf)) = (self.f32(&rec, R_KEYID), self.f32(&rec, R_KFLAGS))
                else {
                    return false;
                };
                keyid = id;
                kflags = kf;
            }
            if kflags & RK_SYMLINK != 0 {
                return false; // followed (or opened as a link) by the server
            }
            if redirect || jump {
                // get_wow6432node (the redirect: to the child when KEY_WOW64_32KEY or a shared
                // child; the parent stays when its 32-bit view is itself) / key_lookup_name
                let to = if kflags & RK_WOW != 0 {
                    let Some(w) = self.wow_child(&rec, flags) else {
                        return false;
                    };
                    (jump || wow32 || w.2 & RK_WOWSHARE != 0).then_some(w)
                } else if jump || kflags & RK_W64SELF == 0 {
                    return false; // its 32-bit view is another key: the server
                } else {
                    None
                };
                redirect = false;
                jump = false;
                if let Some((s, id, kf)) = to {
                    prev = serial;
                    (serial, keyid, kflags, from_entry) = (s, id, kf, true);
                    continue;
                }
            }
            if pos >= n && wow && !grabbed && kflags & RK_WOW != 0 {
                // grab_wow6432node: the child unless it is shared
                grabbed = true;
                let Some(w) = self.wow_child(&rec, flags) else {
                    return false;
                };
                if w.2 & RK_WOWSHARE == 0 {
                    prev = serial;
                    (serial, keyid, kflags, from_entry) = (w.0, w.1, w.2, true);
                    continue;
                }
            }
            if pos >= n {
                if access & (KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS) != 0
                    && flags & RF_CONTENT == 0
                {
                    return false; // reads would miss: the server opens (and publishes) it
                }
                break;
            }
            if flags & (RF_CONTENT | RF_NAMES) != (RF_CONTENT | RF_NAMES) {
                return false;
            }
            // get_path_element, then skip the backslashes after it
            let mut elem = 0;
            while pos + elem < n && ch(pos + elem) != BS {
                elem += 1;
            }
            if elem == 0 || elem > MAX_NAME_LEN {
                return false;
            }
            let mut next = pos + elem;
            while next < n && ch(next) == BS {
                next += 1;
            }
            let (Some(nsub), Some(sub_off)) = (self.f32(&rec, R_NSUB), self.f32(&rec, R_SUB_OFF))
            else {
                return false;
            };
            let Some(subs) = nsub
                .checked_mul(SUB_SIZE as u32)
                .and_then(|l| self.span(&rec, sub_off, l))
            else {
                return false;
            };
            // SAFETY: pos < n: the element is inside the request's name.
            let want = unsafe { c.name.add(pos * 2) };
            let Some(hit) = self.find_sub(&rec, nsub, subs, want, elem * 2) else {
                return false;
            };
            let mut parent_of_hit = serial;
            let e = match hit {
                Some(e) => e,
                None if wow && kflags & RK_WOWSHARE != 0 => {
                    // key_lookup_name: a shared key's missing subkey is looked up in its 64-bit
                    // parent (known here when the walk came from it)
                    if prev == 0 || nseen == seen.len() {
                        return false;
                    }
                    let Some(prec) = self.record(prev, epoch) else {
                        return false;
                    };
                    seen[nseen] = (prec.slot, prec.seq);
                    nseen += 1;
                    let Some(pflags) = self.f32(&prec, R_FLAGS) else {
                        return false;
                    };
                    let (Some(pn), Some(po)) =
                        (self.f32(&prec, R_NSUB), self.f32(&prec, R_SUB_OFF))
                    else {
                        return false;
                    };
                    let Some(psubs) = pn
                        .checked_mul(SUB_SIZE as u32)
                        .and_then(|l| self.span(&prec, po, l))
                    else {
                        return false;
                    };
                    if pflags & (RF_CONTENT | RF_NAMES) != (RF_CONTENT | RF_NAMES) {
                        return false;
                    }
                    match self.find_sub(&prec, pn, psubs, want, elem * 2) {
                        Some(Some(e)) => {
                            parent_of_hit = prev;
                            e
                        }
                        Some(None) => {
                            found = false;
                            break;
                        }
                        None => return false,
                    }
                }
                None => {
                    found = false; // key_lookup_name: STATUS_OBJECT_NAME_NOT_FOUND either way
                    break;
                }
            };
            let (Some(s), Some(id), Some(kf)) = (
                self.v.rd64(e + SUB_SERIAL),
                self.v.rd32(e + SUB_KEYID),
                self.v.rd32(e + SUB_KFLAGS),
            ) else {
                return false;
            };
            serial = s;
            keyid = id;
            kflags = kf;
            from_entry = true;
            prev = parent_of_hit;
            pos = next;
            if wow && pos < n && kflags & RK_WOW != 0 {
                // key_lookup_name: on into its Wow6432Node unless that is the next element
                match is_wow_name(&ch, pos, n) {
                    Some(false) => jump = true,
                    Some(true) => {}
                    None => return false,
                }
            }
            if pos >= n
                && access & (KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS) == 0
                && !(wow && kflags & RK_WOW != 0)
            {
                break; // a handle that does not read: the key's own record is not needed
            }
        }
        if found && kflags & (RK_SD | RK_PREDEF | RK_SYMLINK) != 0 {
            return false; // the access check needs the token; predefined; a link
        }
        fence(Ordering::Acquire);
        if self.v.ld64(H_EPOCH) != epoch
            || seen[..nseen]
                .iter()
                .any(|&(slot, seq)| self.v.ld32(slot + I_SEQ) != seq)
            || (sh_check.0 != 0 && self.v.ld32(sh_check.0 + S_SEQ) != sh_check.1)
        {
            return false;
        }
        if !found && create {
            return false; // the server creates it
        }
        c.clear_reply();
        if !found {
            c.error = STATUS_OBJECT_NAME_NOT_FOUND;
            return true;
        }
        let floor = crate::local::set_floor_once(|| self.local_floor(c.pid));
        let Some(h) = crate::local::alloc(floor, serial, keyid, access, attr) else {
            return false;
        };
        c.total = h;
        c.error = if create {
            STATUS_OBJECT_NAME_EXISTS
        } else {
            STATUS_SUCCESS
        };
        true
    }

    /// Copy `len` bytes at mapping offset `src` into the reply buffer at `at`, which must stay
    /// inside the `reply_max` bytes the caller gave.
    fn out(&self, c: &RegCall, at: u32, src: usize, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        if c.reply.is_null() || at.checked_add(len).is_none_or(|e| e > c.reply_max) {
            return false;
        }
        // SAFETY: the reply buffer holds reply_max bytes (RegCall contract), checked above.
        unsafe { self.v.copy_out(src, c.reply.add(at as usize), len as usize) }
    }

    fn content(&self, r: &Rec) -> Option<()> {
        (self.f32(r, R_FLAGS)? & RF_CONTENT != 0).then_some(())
    }

    /// `get_value`: binary search as `find_value` does.
    fn get_value(&self, r: &Rec, c: &mut RegCall) -> Option<()> {
        self.content(r)?;
        let nval = self.f32(r, R_NVAL)? as i32;
        let vals = self.f32(r, R_VAL_OFF)?;
        self.span(r, vals, (nval as u32).checked_mul(V_SIZE as u32)?)?;
        let namelen = (c.namelen / 2) * 2; // get_req_unicode_str
        c.total = 0;
        let (mut min, mut max) = (0i32, nval - 1);
        while min <= max {
            let i = (min + max) / 2;
            let e = vals as usize + i as usize * V_SIZE;
            let vlen = self.f32(r, e + V_NAMELEN)?;
            let len = vlen.min(namelen);
            let name = self.span(r, self.f32(r, e + V_NAME_OFF)?, vlen)?;
            let mut res = self.memicmp(name, c.name, len as usize)?;
            if res == 0 {
                res = vlen.wrapping_sub(namelen) as i32;
            }
            if res == 0 {
                let dlen = self.f32(r, e + V_LEN)?;
                let data = self.span(r, self.f32(r, e + V_DATA_OFF)?, dlen)?;
                c.type_ = self.f32(r, e + V_TYPE)? as i32;
                c.total = dlen;
                let n = dlen.min(c.reply_max);
                if n > 0 && !self.out(c, 0, data, n) {
                    return None;
                }
                c.reply_size = n;
                c.error = STATUS_SUCCESS;
                return Some(());
            }
            if res > 0 {
                max = i - 1;
            } else {
                min = i + 1;
            }
        }
        c.type_ = -1;
        c.error = STATUS_OBJECT_NAME_NOT_FOUND;
        Some(())
    }

    /// `enum_value`.
    fn enum_value(&self, r: &Rec, c: &mut RegCall) -> Option<()> {
        self.content(r)?;
        let nval = self.f32(r, R_NVAL)? as i32;
        if !matches!(c.info_class, VALUE_BASIC | VALUE_FULL | VALUE_PARTIAL) {
            return None; // the server answers STATUS_INVALID_PARAMETER
        }
        if c.index < 0 || c.index >= nval {
            c.error = STATUS_NO_MORE_ENTRIES;
            return Some(());
        }
        let vals = self.f32(r, R_VAL_OFF)?;
        let e = self.span(r, vals, (nval as u32).checked_mul(V_SIZE as u32)?)? - r.off
            + c.index as usize * V_SIZE;
        let vnamelen = self.f32(r, e + V_NAMELEN)?;
        let dlen = self.f32(r, e + V_LEN)?;
        let name = self.span(r, self.f32(r, e + V_NAME_OFF)?, vnamelen)?;
        let data = self.span(r, self.f32(r, e + V_DATA_OFF)?, dlen)?;
        c.type_ = self.f32(r, e + V_TYPE)? as i32;
        let mut namelen = vnamelen;
        c.total = match c.info_class {
            VALUE_BASIC => namelen,
            VALUE_FULL => namelen.checked_add(dlen)?,
            _ => {
                namelen = 0;
                dlen
            }
        };
        let maxlen = c.total.min(c.reply_max);
        if maxlen > 0 {
            if maxlen > namelen {
                c.namelen_out = namelen;
                if !self.out(c, 0, name, namelen) || !self.out(c, namelen, data, maxlen - namelen) {
                    return None;
                }
            } else {
                c.namelen_out = maxlen;
                if !self.out(c, 0, name, maxlen) {
                    return None;
                }
            }
            c.reply_size = maxlen;
        }
        c.error = STATUS_SUCCESS;
        Some(())
    }

    /// `enum_key` (`index` -1: the key itself, else its `index`th subkey).
    fn enum_key(&self, parent: &Rec, c: &mut RegCall, epoch: u64) -> Option<()> {
        if !matches!(
            c.info_class,
            KEY_BASIC | KEY_NODE | KEY_FULL | KEY_NAME | KEY_CACHED
        ) {
            return None; // VMMate's tree hash (patch 0023), invalid classes
        }
        let child;
        let r = if c.index == -1 {
            parent
        } else {
            self.content(parent)?;
            let nsub = self.f32(parent, R_NSUB)? as i32;
            if c.index < 0 || c.index >= nsub {
                c.error = STATUS_NO_MORE_ENTRIES;
                return Some(());
            }
            let subs = self.span(
                parent,
                self.f32(parent, R_SUB_OFF)?,
                (nsub as u32).checked_mul(SUB_SIZE as u32)?,
            )?;
            let serial = self
                .v
                .rd64(subs + c.index as usize * SUB_SIZE + SUB_SERIAL)?;
            child = self.record(serial, epoch)?;
            &child
        };
        let mut namelen = self.f32(r, R_NAMELEN)?;
        let mut classlen = self.f32(r, R_CLASSLEN)?;
        let name = self.span(r, self.f32(r, R_NAME_OFF)?, namelen)?;
        let class = self.span(r, self.f32(r, R_CLASS_OFF)?, classlen)?;
        let mut path = 0;
        match c.info_class {
            KEY_BASIC | KEY_NODE | KEY_NAME => {
                if c.info_class == KEY_NAME {
                    namelen = self.f32(r, R_PATHLEN)?;
                    path = self.span(r, self.f32(r, R_PATH_OFF)?, namelen)?;
                }
                if c.info_class != KEY_NODE {
                    classlen = 0;
                }
            }
            _ => {
                c.max_subkey = self.f32(r, R_MAX_SUBKEY)? as i32;
                c.max_class = self.f32(r, R_MAX_CLASS)? as i32;
                c.max_value = self.f32(r, R_MAX_VALUE)? as i32;
                c.max_data = self.f32(r, R_MAX_DATA)? as i32;
                c.namelen_out = namelen;
                if c.info_class == KEY_CACHED {
                    classlen = 0;
                }
                namelen = 0;
            }
        }
        c.subkeys = self.f32(r, R_NSUB)? as i32;
        c.values = self.f32(r, R_NVAL)? as i32;
        c.modif = self.v.rd64(r.off + R_MODIF)? as i64;
        c.total = namelen.checked_add(classlen)?;
        let len = c.total.min(c.reply_max);
        if len > 0 {
            if len > namelen {
                c.namelen_out = namelen;
                if !self.out(c, 0, name, namelen) || !self.out(c, namelen, class, len - namelen) {
                    return None;
                }
            } else if c.info_class == KEY_NAME {
                c.namelen_out = namelen;
                if !self.out(c, 0, path, len) {
                    return None;
                }
            } else {
                c.namelen_out = len;
                if !self.out(c, 0, name, len) {
                    return None;
                }
            }
            c.reply_size = len;
        }
        c.error = STATUS_SUCCESS;
        if !core::ptr::eq(r, parent) && !self.still(r) {
            return None;
        }
        Some(())
    }
}

// The C header (engine/server/vmmate_server.h) has the same layouts.
const _: () = assert!(core::mem::size_of::<RegCall>() == 104);
const _: () = assert!(
    core::mem::offset_of!(RegCall, error) == 44 && core::mem::offset_of!(RegCall, modif) == 96
);

/// "Wow6432Node", UTF-16LE.
const WOW6432NODE_LE: [u8; 22] = {
    let a = *b"Wow6432Node";
    let mut o = [0u8; 22];
    let mut i = 0;
    while i < a.len() {
        o[i * 2] = a[i];
        i += 1;
    }
    o
};

/// `is_wow6432node` of the name from element start `pos` (`ch` its characters, `n` of them):
/// whether its first path element is "Wow6432Node" (ASCII case-insensitive); `None` when a
/// non-ASCII character in an element of that length leaves it to the server's case table.
fn is_wow_name(ch: &impl Fn(usize) -> u16, pos: usize, n: usize) -> Option<bool> {
    const W: &[u8; 11] = b"WOW6432NODE";
    let mut len = 0;
    while pos + len < n && ch(pos + len) != b'\\' as u16 {
        len += 1;
    }
    if len != W.len() {
        return Some(false);
    }
    for (i, &w) in W.iter().enumerate() {
        let x = ch(pos + i);
        if x >= 0x80 {
            return None;
        }
        if (x as u8).to_ascii_uppercase() != w {
            return Some(false);
        }
    }
    Some(true)
}
