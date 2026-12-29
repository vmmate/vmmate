// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.6b: the answer for sections received from another process (docs/designs/k5-sections.md §20).
//!
//! K5.2 keeps `get_mapping_info`'s answer with the handle that created or opened a section. A
//! handle another process put into this one (`DuplicateHandle` into a child or a renderer:
//! Chromium's shared memory, VSCodium ~1.5 k per start) has no kept answer, so its first map asked
//! the server. The server now publishes the answer of a data or pagefile-backed section (the
//! header alone: no image facts, no shared copy) whenever it duplicates a handle of it into another
//! process, keyed by the object's address, and withdraws it when the object goes. A process that
//! misses its kept answer reads the published one for the object its K2 mirror entry names, and
//! keeps it after checking that the mirror entry did not change meanwhile (the handle then still
//! holds that object, so the object cannot have gone and been replaced at the same address).
//!
//! An entry: a sequence word (odd while the server writes it), the object's address (48 bits; 0 =
//! free), the answer's 32 bytes. 4,096 entries, hashed by the address over a window of 16; a full
//! window publishes nothing (the request path stays). Only the server writes the area; clients map
//! it read-only. Switch `VMMATE_NT_OFF=section_received`; verify mode compares every answer used
//! with the server's (the kept-answer comparison of K5.2).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const ENTRIES: usize = 4096;
const ENTRY: usize = 64;
const HEADER: usize = 64;
pub const SIZE: usize = HEADER + ENTRIES * ENTRY;
const WINDOW: usize = 16;
/// The answer's size: `struct vmm_sec_info` alone.
pub const BLOB: usize = super::info::HEADER;

const H_MAGIC: usize = 0;
const MAGIC: u64 = u64::from_le_bytes(*b"VMMSANS1");
const E_SEQ: usize = 0;
const E_OBJ: usize = 8;
const E_BLOB: usize = 16;
const _: () = assert!(E_BLOB + BLOB <= ENTRY);

#[derive(Clone, Copy)]
pub struct Area {
    pub base: *mut u8,
}

fn slot_of(obj: u64) -> usize {
    ((obj >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as usize % ENTRIES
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
    fn e(i: usize) -> usize {
        HEADER + (i % ENTRIES) * ENTRY
    }

    pub fn format(&self) {
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }
    pub fn valid(&self) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    fn write(&self, i: usize, obj: u64, blob: &[u8; BLOB]) {
        let e = Self::e(i);
        let seq = self.a32(e + E_SEQ);
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        self.a64(e + E_OBJ).store(obj, Ordering::Relaxed);
        for k in 0..BLOB / 8 {
            let v = u64::from_le_bytes(blob[k * 8..k * 8 + 8].try_into().unwrap_or([0; 8]));
            self.a64(e + E_BLOB + k * 8).store(v, Ordering::Relaxed);
        }
        seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    /// Server: publishes `blob` for `obj` (replacing its earlier entry). False: no room.
    pub fn publish(&self, obj: u64, blob: &[u8; BLOB]) -> bool {
        let h = slot_of(obj);
        let mut free = None;
        for p in 0..WINDOW {
            let o = self.a64(Self::e(h + p) + E_OBJ).load(Ordering::Relaxed);
            if o == obj {
                self.write(h + p, obj, blob);
                return true;
            }
            if o == 0 && free.is_none() {
                free = Some(h + p);
            }
        }
        free.map(|i| self.write(i, obj, blob)).is_some()
    }

    /// Server: withdraws `obj`'s entry (the object goes).
    pub fn withdraw(&self, obj: u64) {
        let h = slot_of(obj);
        for p in 0..WINDOW {
            if self.a64(Self::e(h + p) + E_OBJ).load(Ordering::Relaxed) == obj {
                self.write(h + p, 0, &[0; BLOB]);
            }
        }
    }

    /// Client: the answer published for `obj`, or None (none, or a write raced the read).
    pub fn lookup(&self, obj: u64) -> Option<[u8; BLOB]> {
        let h = slot_of(obj);
        (0..WINDOW).find_map(|p| {
            let e = Self::e(h + p);
            let seq = self.a32(e + E_SEQ);
            let s1 = seq.load(Ordering::Acquire);
            if s1 & 1 != 0 || self.a64(e + E_OBJ).load(Ordering::Relaxed) != obj {
                return None;
            }
            let mut out = [0u8; BLOB];
            for k in 0..BLOB / 8 {
                let v = self.a64(e + E_BLOB + k * 8).load(Ordering::Relaxed);
                out[k * 8..k * 8 + 8].copy_from_slice(&v.to_le_bytes());
            }
            fence(Ordering::Acquire);
            (seq.load(Ordering::Relaxed) == s1).then_some(out)
        })
    }
}

fn server_area() -> Option<Area> {
    let base = super::views::server_base()?;
    let a = Area {
        // SAFETY: the area lies inside the server's mapping of USED bytes.
        base: unsafe { base.add(super::views::ANS_OFF) },
    };
    a.valid().then_some(a)
}

fn client_area() -> Option<Area> {
    let base = super::views::client_base()?;
    let a = Area {
        // SAFETY: the area lies inside the client's mapping of USED bytes.
        base: unsafe { base.add(super::views::ANS_OFF) },
    };
    a.valid().then_some(a)
}

/// Whether `blob` is an answer that may be published: a header alone, no image, no shared copy.
pub fn publishable(blob: &[u8]) -> bool {
    blob.len() == BLOB
        && super::info::parse(blob)
            .is_some_and(|h| h.total == 0 && !h.shared && h.flags & 0x0100_0000 == 0)
}

/// Server: a handle of section object `obj`, whose answer is `blob` (`len` bytes), went into
/// another process. Publishes it when it qualifies.
///
/// # Safety
/// `blob` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_secans_publish(obj: u64, blob: *const u8, len: u32) {
    if blob.is_null() || len as usize != BLOB {
        return;
    }
    let Some(a) = server_area() else { return };
    // SAFETY: caller contract.
    let b = unsafe { core::slice::from_raw_parts(blob, BLOB) };
    if !publishable(b) {
        return;
    }
    let mut copy = [0u8; BLOB];
    copy.copy_from_slice(b);
    a.publish(obj & crate::obj::layout::OBJ_MASK, &copy);
}

/// Server: section object `obj` is destroyed.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_secans_withdraw(obj: u64) {
    if let Some(a) = server_area() {
        a.withdraw(obj & crate::obj::layout::OBJ_MASK);
    }
}

/// Client: the published answer for the section object `obj` (K5.2's miss path).
pub fn lookup(obj: u64) -> Option<[u8; BLOB]> {
    if super::vmm_sec_features() & super::SEC_RECEIVED == 0 {
        return None;
    }
    let b = client_area()?.lookup(obj & crate::obj::layout::OBJ_MASK)?;
    publishable(&b).then_some(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> (Vec<u64>, Area) {
        let mut mem = vec![0u64; SIZE / 8];
        let a = Area {
            base: mem.as_mut_ptr().cast(),
        };
        a.format();
        (mem, a)
    }

    fn blob(size: u64) -> [u8; BLOB] {
        let mut b = [0u8; BLOB];
        super::super::data::build_blob(size, &mut b).unwrap();
        b
    }

    #[test]
    fn publish_lookup_withdraw() {
        let (_m, a) = area();
        assert!(a.valid());
        let o1 = 0x7f00_1234_5670u64;
        assert!(a.lookup(o1).is_none());
        assert!(a.publish(o1, &blob(100)));
        assert_eq!(a.lookup(o1), Some(blob(100)));
        assert!(a.publish(o1, &blob(200)), "republished in place");
        assert_eq!(a.lookup(o1), Some(blob(200)));
        a.withdraw(o1);
        assert!(a.lookup(o1).is_none());
    }

    #[test]
    fn a_full_window_publishes_nothing() {
        let (_m, a) = area();
        // objects that hash to the same slot fill its window
        let base = 0x6000_0000_0000u64;
        let h = slot_of(base);
        let same: Vec<u64> = (1..2_000_000u64)
            .map(|k| base + k * 16)
            .filter(|&o| slot_of(o) == h)
            .take(WINDOW + 1)
            .collect();
        assert_eq!(same.len(), WINDOW + 1);
        for &o in &same[..WINDOW] {
            assert!(a.publish(o, &blob(o)));
        }
        assert!(!a.publish(same[WINDOW], &blob(1)));
        for &o in &same[..WINDOW] {
            assert_eq!(a.lookup(o), Some(blob(o)));
        }
        a.withdraw(same[3]);
        assert!(
            a.publish(same[WINDOW], &blob(1)),
            "a withdrawn entry is reused"
        );
        assert_eq!(a.lookup(same[WINDOW]), Some(blob(1)));
        assert!(a.lookup(same[3]).is_none());
    }

    #[test]
    fn only_plain_answers_are_published() {
        assert!(publishable(&blob(4096)));
        let mut img = blob(4096);
        img[4..8].copy_from_slice(&0x0180_0000u32.to_le_bytes());
        assert!(!publishable(&img), "an image");
        let mut shared = blob(4096);
        shared[24] = 1;
        assert!(!publishable(&shared), "a shared copy");
        assert!(!publishable(&[0u8; BLOB]), "no magic");
    }
}
