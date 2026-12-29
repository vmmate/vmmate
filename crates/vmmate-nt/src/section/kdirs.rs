// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.5: names that are not in an object directory, answered in the process
//! (docs/designs/k5-sections.md §18).
//!
//! The loader looks every DLL it loads up in KnownDlls first (`NtOpenSection(\KnownDlls\<name>)`)
//! and searches the path when the name is not there. K5.4f answers the names that are there
//! ([`super::kobj`]); every other name still cost a request that answered
//! `STATUS_OBJECT_NAME_NOT_FOUND` (about 12 per process start, one per `LoadLibrary` of a DLL
//! outside KnownDlls).
//!
//! So the server also publishes, for each directory that holds a published section, the set of
//! all its names (every object type, the `KnownDllPath` link included): 64-bit hashes of the names
//! with ASCII letters folded, sorted. It rewrites a directory's set whenever a name is linked into
//! it or unlinked from it, inside the request that does so, before that request's reply: a process
//! that read a set without the name made its open before the name existed. A name that hashes like
//! a present one only takes the request path; a directory with a name outside ASCII (where Wine's
//! case folding goes beyond ASCII's) or with more than [`CAP`] names publishes no set.
//!
//! The process answers "not found" itself only for a leaf name relative to a live handle of such a
//! directory, with no attribute but `OBJ_CASE_INSENSITIVE` (absent folded means absent either way).
//! Switch: `VMMATE_NT_OFF=kobj_negative`; verify mode compares with the server's answer.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const SLOTS: usize = 8;
/// Names per directory (wineboot's KnownDlls holds about 70).
pub const CAP: usize = 1024;
// K9b: the server (directory.c) counts names against VMM_KDIR_CAP in engine/nt/vmmate_nt.h, the same number
const _: () = assert!(CAP == 1024);
const HEADER: usize = 64;
const SLOT: usize = 64 + CAP * 8;
pub const SIZE: usize = HEADER + SLOTS * SLOT;

const H_MAGIC: usize = 0;
const MAGIC: u64 = u64::from_le_bytes(*b"VMMKDIR1");
const S_SEQ: usize = 0;
const S_STATE: usize = 4;
const S_DIR: usize = 8;
const S_COUNT: usize = 16;
const S_HASHES: usize = 64;

/// Slot states.
const FREE: u32 = 0;
const USABLE: u32 = 1;
/// The directory is tracked but its set is not usable (a name outside ASCII, too many names).
const UNUSABLE: u32 = 2;

/// The hash of a UTF-16 name with ASCII letters folded; None for an empty or odd-length name
/// or one with a code unit outside ASCII.
pub fn name_hash(name: &[u8]) -> Option<u64> {
    if name.is_empty() || !name.len().is_multiple_of(2) {
        return None;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in name.chunks(2) {
        let mut u = u16::from_le_bytes([c[0], c[1]]);
        if u >= 0x80 {
            return None;
        }
        if (b'A' as u16..=b'Z' as u16).contains(&u) {
            u += 32;
        }
        for b in u.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    Some(h)
}

#[derive(Clone, Copy)]
pub struct Area {
    pub base: *mut u8,
}

impl Area {
    fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= SIZE && off.is_multiple_of(4));
        // SAFETY: inside the area, aligned; the mapping lives for the process.
        unsafe { &*self.base.add(off).cast::<AtomicU32>() }
    }
    fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= SIZE && off.is_multiple_of(8));
        // SAFETY: as a32.
        unsafe { &*self.base.add(off).cast::<AtomicU64>() }
    }
    fn s(i: usize) -> usize {
        HEADER + i * SLOT
    }
    #[cfg(test)]
    fn seq_even(&self, i: usize) -> bool {
        self.a32(Self::s(i) + S_SEQ).load(Ordering::Relaxed) & 1 == 0
    }

    pub fn format(&self) {
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }
    pub fn valid(&self) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    /// Server: slot `i` holds directory `dir`'s names (`hashes`, None: not usable), or is freed
    /// (`dir` 0).
    pub fn write(&self, i: usize, dir: u64, hashes: Option<&[u64]>) {
        let s = Self::s(i);
        let seq = self.a32(s + S_SEQ);
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        self.a64(s + S_DIR).store(dir, Ordering::Relaxed);
        match hashes {
            Some(h) if dir != 0 && h.len() <= CAP => {
                for (k, &v) in h.iter().enumerate() {
                    self.a64(s + S_HASHES + k * 8).store(v, Ordering::Relaxed);
                }
                self.a32(s + S_COUNT)
                    .store(h.len() as u32, Ordering::Relaxed);
                self.a32(s + S_STATE).store(USABLE, Ordering::Relaxed);
            }
            _ => {
                self.a32(s + S_COUNT).store(0, Ordering::Relaxed);
                self.a32(s + S_STATE)
                    .store(if dir != 0 { UNUSABLE } else { FREE }, Ordering::Relaxed);
            }
        }
        seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    /// Server, K9a: one name linked into (`add`) or unlinked from slot `i`'s usable set of directory `dir`, in place
    /// (a sorted insert or the removal of one copy, under the slot's seqlock). False: the caller republishes the
    /// whole set (the slot is not usable, holds another directory, is full, or the hash is not there).
    pub fn update(&self, i: usize, dir: u64, h: u64, add: bool) -> bool {
        let s = Self::s(i);
        if self.a64(s + S_DIR).load(Ordering::Relaxed) != dir
            || self.a32(s + S_STATE).load(Ordering::Relaxed) != USABLE
        {
            return false;
        }
        let n = self.a32(s + S_COUNT).load(Ordering::Relaxed) as usize;
        if n > CAP || (add && n == CAP) {
            return false;
        }
        let at = |k: usize| self.a64(s + S_HASHES + k * 8);
        // the first index whose hash is >= h
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if at(mid).load(Ordering::Relaxed) < h {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if !add && (lo == n || at(lo).load(Ordering::Relaxed) != h) {
            return false;
        }
        let seq = self.a32(s + S_SEQ);
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        if add {
            for k in (lo..n).rev() {
                at(k + 1).store(at(k).load(Ordering::Relaxed), Ordering::Relaxed);
            }
            at(lo).store(h, Ordering::Relaxed);
            self.a32(s + S_COUNT).store(n as u32 + 1, Ordering::Relaxed);
        } else {
            for k in lo..n - 1 {
                at(k).store(at(k + 1).load(Ordering::Relaxed), Ordering::Relaxed);
            }
            self.a32(s + S_COUNT).store(n as u32 - 1, Ordering::Relaxed);
        }
        seq.store(odd.wrapping_add(1), Ordering::Release);
        true
    }

    /// Is the name with hash `h` absent from directory `dir`? Some(true): absent; Some(false):
    /// maybe present; None: no usable set for `dir` (or a write raced the read).
    pub fn absent(&self, dir: u64, h: u64) -> Option<bool> {
        (0..SLOTS).find_map(|i| {
            let s = Self::s(i);
            let seq = self.a32(s + S_SEQ);
            let s1 = seq.load(Ordering::Acquire);
            if s1 & 1 != 0 || self.a64(s + S_DIR).load(Ordering::Relaxed) != dir {
                return None;
            }
            let state = self.a32(s + S_STATE).load(Ordering::Relaxed);
            let n = self.a32(s + S_COUNT).load(Ordering::Relaxed) as usize;
            if state != USABLE || n > CAP {
                return None;
            }
            // the hashes are sorted: binary search
            let (mut lo, mut hi) = (0usize, n);
            let mut found = false;
            while lo < hi {
                let mid = (lo + hi) / 2;
                let v = self.a64(s + S_HASHES + mid * 8).load(Ordering::Relaxed);
                if v == h {
                    found = true;
                    break;
                }
                if v < h {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            fence(Ordering::Acquire);
            (seq.load(Ordering::Relaxed) == s1).then_some(!found)
        })
    }
}

// ---------------------------------------------------------------- wineserver side

fn server_area() -> Option<Area> {
    let base = super::views::server_base()?;
    let a = Area {
        // SAFETY: the area lies inside the server's mapping of USED bytes.
        base: unsafe { base.add(super::views::KDIRS_OFF) },
    };
    a.valid().then_some(a)
}

/// Sorted, deduplicated hashes of the names (`names`: their UTF-16 bytes one after another,
/// `lens[i]` bytes each) into `out`; their number, or None when one has no hash or there are more
/// than [`CAP`].
pub fn hash_set(names: &[u8], lens: &[u32], out: &mut [u64; CAP]) -> Option<usize> {
    if lens.len() > CAP {
        return None;
    }
    let mut at = 0usize;
    for (k, &l) in lens.iter().enumerate() {
        let end = at.checked_add(l as usize)?;
        out[k] = name_hash(names.get(at..end)?)?;
        at = end;
    }
    let v = &mut out[..lens.len()];
    v.sort_unstable();
    // K9a: duplicates stay (names equal once folded each count), so one name's unlink removes one copy
    Some(v.len())
}

/// Publishes slot `slot` as directory `dir`'s set of `count` names (`names`: their UTF-16 bytes
/// one after another, `lens[i]` bytes each). A set that cannot be made marks the slot not
/// usable. Returns 1 when the set is usable.
///
/// # Safety
/// `names` points to the sum of `lens` readable bytes and `lens` to `count` u32s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kdir_publish(
    slot: u32,
    dir: u64,
    names: *const u8,
    lens: *const u32,
    count: u32,
) -> i32 {
    let Some(a) = server_area() else { return 0 };
    let slot = slot as usize;
    if slot >= SLOTS || dir == 0 {
        return 0;
    }
    let dir = dir & crate::obj::layout::OBJ_MASK;
    let mut buf = [0u64; CAP];
    let n = if count as usize > CAP || (count != 0 && (names.is_null() || lens.is_null())) {
        None
    } else if count == 0 {
        Some(0)
    } else {
        // SAFETY: caller contract.
        let lens = unsafe { core::slice::from_raw_parts(lens, count as usize) };
        let total: usize = lens.iter().map(|&l| l as usize).sum();
        // SAFETY: caller contract.
        let names = unsafe { core::slice::from_raw_parts(names, total) };
        hash_set(names, lens, &mut buf)
    };
    a.write(slot, dir, n.map(|n| &buf[..n]));
    n.is_some() as i32
}

/// K9a: name `name` (`len` UTF-16 bytes) was linked into (`add` != 0) or unlinked from the directory of slot
/// `slot`, inside the request that does so. Returns 1 when the published set was updated in place; 0: the caller
/// republishes the whole set ([`vmm_kdir_publish`]), which also marks a set with a name outside ASCII not usable.
/// A whole rewrite costs a hash of every name plus a sort (~65 µs per change at 1,000 names: namebench churn9).
///
/// # Safety
/// `name` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kdir_update(
    slot: u32,
    dir: u64,
    name: *const u8,
    len: u32,
    add: i32,
) -> i32 {
    let Some(a) = server_area() else { return 0 };
    if slot as usize >= SLOTS || dir == 0 || name.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let name = unsafe { core::slice::from_raw_parts(name, len as usize) };
    let Some(h) = name_hash(name) else { return 0 };
    a.update(
        slot as usize,
        dir & crate::obj::layout::OBJ_MASK,
        h,
        add != 0,
    ) as i32
}

/// Frees slot `slot` (its directory went or stopped being tracked).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kdir_clear(slot: u32) {
    if let Some(a) = server_area()
        && (slot as usize) < SLOTS
    {
        a.write(slot as usize, 0, None);
    }
}

/// K9a: whether the server tracks the BaseNamedObjects directories (patches-arm64ec/0036 `vmm_names_on`): by
/// default ([`crate::config::DEFAULT_ON`]); off with `VMMATE_NT_OFF=names` (or `VMMATE_NT_SECTION=0`,
/// `VMMATE_NT=0`) in the wineserver's environment. Read once: the glue asks on every link and lookup.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_names_srv_on() -> i32 {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => 0,
        2 => 1,
        _ => {
            let on = crate::config().opted_in(b"names", crate::family::Family::Section);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on as i32
        }
    }
}

// ---------------------------------------------------------------- server: name counts (K9b, k9b review)

/// K9b: the server's (directory.c) per-slot name counts, so a link or unlink into a set that must stay unusable
/// (a name without a hash, more than [`CAP`] names) only counts instead of rewriting the set. `known` = 0 means
/// the counts are not trusted (the recount failed or a count would wrap): every change recounts the directory.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmmKdirCount {
    pub total: u32,
    pub bad: u32,
    pub known: u32,
    /// The published set is usable (the server sets it from [`vmm_kdir_publish`]'s return).
    pub usable: u32,
}

/// [`vmm_kdir_count_step`]'s answers.
pub const KDIR_STEP_RECOUNT: i32 = 0;
pub const KDIR_STEP_UNUSABLE: i32 = 1;
pub const KDIR_STEP_COUNT: i32 = 2;
pub const KDIR_STEP_UPDATE: i32 = 3;

impl VmmKdirCount {
    /// After a whole recount: `n` names (the server's `vmm_namespace_names`, negative = failed), `bad` of them
    /// without a hash. Returns whether the set may be published usable. `usable` is cleared (the caller sets it).
    pub fn reset(&mut self, n: i32, bad: u32) -> bool {
        *self = VmmKdirCount::default();
        let Ok(n) = u32::try_from(n) else {
            return false; // not known: the next change recounts (no ~0 total to wrap or count down from)
        };
        self.total = n;
        self.bad = bad;
        self.known = 1;
        n as usize <= CAP && bad == 0
    }

    /// One name linked (`add`) or unlinked; `unhashed`: the name has no hash. Returns a `KDIR_STEP_*`.
    pub fn step(&mut self, add: bool, unhashed: bool) -> i32 {
        if self.known == 0 {
            return KDIR_STEP_RECOUNT;
        }
        let total = if add {
            self.total.checked_add(1)
        } else {
            self.total.checked_sub(1)
        };
        let bad = match (unhashed, add) {
            (false, _) => Some(self.bad),
            (true, true) => self.bad.checked_add(1),
            (true, false) => self.bad.checked_sub(1),
        };
        let (Some(total), Some(bad)) = (total, bad) else {
            self.known = 0; // a count would go below 0 or wrap: they are wrong, recount
            return KDIR_STEP_RECOUNT;
        };
        self.total = total;
        self.bad = bad;
        if bad != 0 || total as usize > CAP {
            if self.usable != 0 {
                self.usable = 0; // it just became unusable: one O(1) write
                return KDIR_STEP_UNUSABLE;
            }
            return KDIR_STEP_COUNT;
        }
        if self.usable != 0 {
            KDIR_STEP_UPDATE
        } else {
            KDIR_STEP_RECOUNT // usable again: rewritten whole
        }
    }
}

/// See [`VmmKdirCount::reset`]; 1 = the set may be published usable.
///
/// # Safety
/// `c` is null or points to a writable [`VmmKdirCount`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kdir_count_reset(c: *mut VmmKdirCount, n: i32, bad: u32) -> i32 {
    // SAFETY: caller contract.
    match unsafe { c.as_mut() } {
        Some(c) => c.reset(n, bad) as i32,
        None => 0,
    }
}

/// See [`VmmKdirCount::step`]; a `KDIR_STEP_*` (`VMM_KDIR_STEP_*` in vmmate_nt.h).
///
/// # Safety
/// `c` is null or points to a writable [`VmmKdirCount`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_kdir_count_step(c: *mut VmmKdirCount, add: i32, unhashed: i32) -> i32 {
    // SAFETY: caller contract.
    match unsafe { c.as_mut() } {
        Some(c) => c.step(add != 0, unhashed != 0),
        None => KDIR_STEP_RECOUNT,
    }
}

// ---------------------------------------------------------------- client side

fn client_area() -> Option<Area> {
    let base = super::views::client_base()?;
    let a = Area {
        // SAFETY: the area lies inside the client's mapping of USED bytes.
        base: unsafe { base.add(super::views::KDIRS_OFF) },
    };
    a.valid().then_some(a)
}

const OBJ_CASE_INSENSITIVE: u32 = 0x40;

/// Would the process answer "not found" for `name` relative to `root` with `attributes`?
/// The longest name answered here (bytes). K9a (ntdll:om): the server answers a name of 65,534 bytes with
/// `STATUS_OBJECT_NAME_INVALID`, not "not found"; real names are short, so long ones take the request path.
pub const NAME_MAX_LOCAL: usize = 512;

fn absent(root: u32, name: &[u8], attributes: u32) -> bool {
    if root == 0
        || name.len() > NAME_MAX_LOCAL
        || attributes & !OBJ_CASE_INSENSITIVE != 0
        || name.chunks(2).any(|c| c == b"\\\0")
    {
        return false;
    }
    let Some(h) = name_hash(name) else {
        return false;
    };
    let Some(d) = crate::obj::live(root) else {
        return false;
    };
    if d.ty != crate::obj::layout::ty::DIRECTORY_OBJECT {
        return false;
    }
    client_area().and_then(|a| a.absent(d.obj, h)) == Some(true)
}

/// `NtOpenSection` of `name` relative to `root`: 1 when the name is surely not in that directory
/// (the caller answers `STATUS_OBJECT_NAME_NOT_FOUND`), 0: the request path.
///
/// # Safety
/// `name` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_kobj_absent(
    root: u32,
    name: *const u8,
    len: u32,
    attributes: u32,
) -> i32 {
    let f = super::vmm_sec_features();
    if f & super::SEC_KOBJ_NEG == 0 || f & super::SEC_VERIFY != 0 || name.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let name = unsafe { core::slice::from_raw_parts(name, len as usize) };
    if absent(root, name, attributes) {
        super::bump(super::ctr::KOBJ_NEG);
        return 1;
    }
    0
}

/// Verify mode: after the server answered `status` for this open, compare with what the process
/// would have answered (it may say "not found" only when the server did).
///
/// # Safety
/// `name` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_kobj_absent_check(
    root: u32,
    name: *const u8,
    len: u32,
    attributes: u32,
    status: u32,
) {
    const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
    let f = super::vmm_sec_features();
    if f & super::SEC_KOBJ_NEG == 0 || name.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let name = unsafe { core::slice::from_raw_parts(name, len as usize) };
    if !absent(root, name, attributes) {
        return;
    }
    let same = status == STATUS_OBJECT_NAME_NOT_FOUND;
    if !same {
        crate::log::line(format_args!(
            "verify kobj: the process would answer {} not found, the server answered {status:#x}",
            crate::log::Utf16(name),
        ));
    }
    super::vmm_sec_count(super::ctr::VERIFY as u32, same as i32);
    super::bump(if same {
        super::ctr::KOBJ_NEG_SAME
    } else {
        super::ctr::KOBJ_NEG_DIFF
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    fn utf16(s: &str) -> std::vec::Vec<u8> {
        s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
    }

    fn area(v: &mut std::vec::Vec<u64>) -> Area {
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        a
    }

    fn set(names: &[&str]) -> Option<std::vec::Vec<u64>> {
        let mut bytes = std::vec::Vec::new();
        let mut lens = std::vec::Vec::new();
        for n in names {
            let b = utf16(n);
            lens.push(b.len() as u32);
            bytes.extend(b);
        }
        let mut out = std::boxed::Box::new([0u64; CAP]);
        hash_set(&bytes, &lens, &mut out).map(|n| out[..n].to_vec())
    }

    #[test]
    fn hashes_fold_ascii_letters_only() {
        assert_eq!(
            name_hash(&utf16("KERNEL32.DLL")),
            name_hash(&utf16("kernel32.dll"))
        );
        assert_ne!(
            name_hash(&utf16("kernel32.dll")),
            name_hash(&utf16("kernel33.dll"))
        );
        // '[' (0x5b) and '{' (0x7b) differ by 32 but are not letters
        assert_ne!(name_hash(&utf16("[")), name_hash(&utf16("{")));
        assert_eq!(name_hash(&utf16("é.dll")), None, "outside ASCII");
        assert_eq!(name_hash(&utf16("ſ")), None, "folds to an ASCII S in Wine");
        assert_eq!(name_hash(b""), None);
        assert_eq!(name_hash(b"a"), None, "odd length");
    }

    #[test]
    fn updates_in_place_keep_the_set_sorted_and_counted() {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = area(&mut v);
        let h = |s: &str| name_hash(&utf16(s)).unwrap();
        let s = set(&["b", "d"]).unwrap();
        a.write(1, 0x9000, Some(&s));
        assert!(a.update(1, 0x9000, h("c"), true));
        assert!(
            a.update(1, 0x9000, h("C"), true),
            "a folded twin is a second copy"
        );
        assert!(a.update(1, 0x9000, h("a"), true));
        let n = a.a32(Area::s(1) + S_COUNT).load(Ordering::Relaxed) as usize;
        let got: std::vec::Vec<u64> = (0..n)
            .map(|k| a.a64(Area::s(1) + S_HASHES + k * 8).load(Ordering::Relaxed))
            .collect();
        let mut want = std::vec![h("a"), h("b"), h("c"), h("c"), h("d")];
        want.sort_unstable();
        assert_eq!(got, want);
        assert_eq!(a.absent(0x9000, h("c")), Some(false));
        assert!(a.update(1, 0x9000, h("c"), false));
        assert_eq!(
            a.absent(0x9000, h("c")),
            Some(false),
            "its twin is still there"
        );
        assert!(a.update(1, 0x9000, h("C"), false));
        assert_eq!(a.absent(0x9000, h("c")), Some(true));
        assert!(!a.update(1, 0x9000, h("zz"), false), "not there: republish");
        assert!(!a.update(1, 0x9001, h("e"), true), "another directory");
        a.write(1, 0x9000, None);
        assert!(!a.update(1, 0x9000, h("e"), true), "not usable");
        let full: std::vec::Vec<u64> = (0..CAP as u64).collect();
        a.write(2, 0x9002, Some(&full));
        assert!(!a.update(2, 0x9002, 5000, true), "full");
        assert!(a.update(2, 0x9002, 7, false));
        assert!(a.seq_even(2));
    }

    #[test]
    fn long_names_take_the_request_path() {
        // (the server answers 65,534 bytes with STATUS_OBJECT_NAME_INVALID: ntdll:om)
        let long = utf16(&"a".repeat(NAME_MAX_LOCAL / 2 + 1));
        assert!(!absent(4, &long, OBJ_CASE_INSENSITIVE));
        assert!(!absent(4, &utf16(&"a".repeat(32767)), 0));
    }

    #[test]
    fn absent_only_from_a_usable_set_of_that_directory() {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = area(&mut v);
        let h = |s: &str| name_hash(&utf16(s)).unwrap();
        assert_eq!(
            a.absent(0x7000, h("msimg32.dll")),
            None,
            "nothing published"
        );
        let s = set(&["kernel32.dll", "KnownDllPath", "user32.dll", "USER32.dll"]).unwrap();
        assert_eq!(
            s.len(),
            4,
            "folded duplicates each count (K9a: one unlink removes one)"
        );
        a.write(2, 0x7000, Some(&s));
        assert_eq!(a.absent(0x7000, h("msimg32.dll")), Some(true));
        assert_eq!(a.absent(0x7000, h("KERNEL32.DLL")), Some(false));
        assert_eq!(
            a.absent(0x7000, h("knowndllpath")),
            Some(false),
            "links count"
        );
        assert_eq!(
            a.absent(0x7001, h("msimg32.dll")),
            None,
            "another directory"
        );
        // a name linked later: the rewritten set has it
        let s2 = set(&["kernel32.dll", "KnownDllPath", "user32.dll", "msimg32.dll"]).unwrap();
        a.write(2, 0x7000, Some(&s2));
        assert_eq!(a.absent(0x7000, h("msimg32.dll")), Some(false));
        // not usable: never absent
        a.write(2, 0x7000, None);
        assert_eq!(a.absent(0x7000, h("other.dll")), None);
        // freed
        a.write(2, 0, None);
        assert_eq!(a.absent(0, h("other.dll")), None);
        // a write in progress is never read
        a.write(3, 0x7000, Some(&s));
        a.a32(Area::s(3) + S_SEQ).store(9, Ordering::Relaxed);
        assert_eq!(a.absent(0x7000, h("other.dll")), None);
    }

    #[test]
    fn sets_that_cannot_be_made() {
        assert!(set(&["café.dll"]).is_none(), "a name outside ASCII");
        let many: std::vec::Vec<std::string::String> =
            (0..CAP + 1).map(|i| std::format!("n{i}")).collect();
        let refs: std::vec::Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        assert!(set(&refs).is_none(), "more than CAP names");
        assert_eq!(set(&[]).unwrap().len(), 0, "an empty directory");
        let mut out = std::boxed::Box::new([0u64; CAP]);
        assert!(
            hash_set(&utf16("ab"), &[6], &mut out).is_none(),
            "lengths past the bytes"
        );
    }

    #[test]
    fn every_hash_is_found_among_many() {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = area(&mut v);
        let names: std::vec::Vec<std::string::String> =
            (0..CAP).map(|i| std::format!("dll{i}.dll")).collect();
        let refs: std::vec::Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        a.write(SLOTS - 1, 0x42, Some(&set(&refs).unwrap()));
        for n in &names {
            assert_eq!(a.absent(0x42, name_hash(&utf16(n)).unwrap()), Some(false));
        }
        assert_eq!(
            a.absent(0x42, name_hash(&utf16("dll1024.dll")).unwrap()),
            Some(true)
        );
    }

    #[test]
    fn counts_after_a_failed_recount_recount_again() {
        // k9b review: a negative vmm_namespace_names used to leave total = ~0u, which a link wrapped to 0
        // (usable with a wrong count) and an unlink counted down from forever (never usable again)
        let mut c = VmmKdirCount::default();
        assert!(!c.reset(-1, 0));
        assert_eq!(c.known, 0);
        assert_eq!(c.step(true, false), KDIR_STEP_RECOUNT);
        assert_eq!(c.step(false, false), KDIR_STEP_RECOUNT);
        assert_eq!(c.total, 0, "no ~0 total");
        // the recount that follows works: counting resumes
        assert!(c.reset(3, 0));
        c.usable = 1;
        assert_eq!(c.step(true, false), KDIR_STEP_UPDATE);
        assert_eq!(c.total, 4);
        // the C entry points: null is a recount, never a write
        // SAFETY: null and a live local.
        unsafe {
            assert_eq!(vmm_kdir_count_reset(core::ptr::null_mut(), 1, 0), 0);
            assert_eq!(
                vmm_kdir_count_step(core::ptr::null_mut(), 1, 0),
                KDIR_STEP_RECOUNT
            );
            assert_eq!(vmm_kdir_count_reset(&mut c, i32::MIN, 0), 0);
            assert_eq!(vmm_kdir_count_step(&mut c, 0, 0), KDIR_STEP_RECOUNT);
        }
    }

    #[test]
    fn counts_follow_links_and_unlinks() {
        let mut c = VmmKdirCount::default();
        assert!(c.reset(CAP as i32, 0));
        c.usable = 1;
        // one over the cap: unusable once, then only counted
        assert_eq!(c.step(true, false), KDIR_STEP_UNUSABLE);
        assert_eq!(c.step(true, false), KDIR_STEP_COUNT);
        assert_eq!(c.step(false, false), KDIR_STEP_COUNT);
        // back under the cap: rewritten whole
        assert_eq!(c.step(false, false), KDIR_STEP_RECOUNT);
        assert!(c.reset(CAP as i32 - 1, 0));
        c.usable = 1;
        // a name without a hash
        assert_eq!(c.step(true, true), KDIR_STEP_UNUSABLE);
        assert_eq!(c.bad, 1);
        assert_eq!(c.step(false, true), KDIR_STEP_RECOUNT);
        assert_eq!(c.bad, 0);
        // a count that would go below 0 is not trusted
        assert!(c.reset(0, 0));
        assert_eq!(c.step(false, false), KDIR_STEP_RECOUNT);
        assert_eq!(c.known, 0);
        assert!(c.reset(1, 0));
        assert_eq!(c.step(false, true), KDIR_STEP_RECOUNT, "bad below 0");
        assert_eq!(c.known, 0);
        // a total at u32::MAX would wrap
        c = VmmKdirCount {
            total: u32::MAX,
            bad: 0,
            known: 1,
            usable: 0,
        };
        assert_eq!(c.step(true, false), KDIR_STEP_RECOUNT);
        assert_eq!(c.known, 0);
    }
}
