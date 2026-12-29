//! The face slab (W3b owns it): the guest-visible memory the i686 DLL reserves and hands over at
//! the probe, in which the provider places every native object's faces and its public count word,
//! and the lock words of devices and factories. Guest code reads faces and counts there (the
//! thunks' inline AddRef/Release); native code writes faces through [Guest] and touches only count
//! and lock words in place, atomically.
//!
//! Layout of one object: n 16-byte faces back to back (the object's [crate::faces::faces] order),
//! then one 16-byte cell whose first word is the public count. A lock word takes one cell and is
//! never freed (domains are never freed). The provider's area starts at [Slab::new]'s base (after
//! the contract's slab header, rev 2: the vtable directory at 0 and the wait slots at 0x1000).
//!
//! Freed objects: every face's kind word gets DEAD, and the cells wait in a FIFO quarantine of
//! QUARANTINE frees before reuse, like handle slots: a stale interface pointer an app keeps calling
//! reaches a DEAD face (E_INVALIDARG), never another object's face.

use std::collections::VecDeque;

use vmmate_d3d_w64abi::{Face32, QUARANTINE, face_flags};

use crate::faces::faces;
use crate::guest::{Fault, Guest};
use crate::table::{Faces, Handle, Kind};

const CELL: u32 = 16;
/// The most cells one object takes (faces + its count cell): Texture2D has 3 faces.
const MAX_CELLS: usize = 8;

pub struct Slab {
    /// Guest range of the provider's cells.
    base: u32,
    end: u32,
    next: u32,
    /// Free ranges by cell count, reusable now.
    free: [Vec<u32>; MAX_CELLS + 1],
    /// Freed ranges (address, cells) waiting for reuse.
    quarantine: VecDeque<(u32, u32)>,
    quarantine_len: usize,
    /// Each VTABLES entry's guest vtable (the vtable directory), 0 when absent.
    vtbls: Vec<u32>,
}

impl Slab {
    /// The provider's area [base, base + len) of a slab, with the vtable directory read from it.
    pub fn new(base: u32, len: u32, vtbls: Vec<u32>) -> Option<Slab> {
        Slab::with_quarantine(base, len, vtbls, QUARANTINE as usize)
    }

    pub fn with_quarantine(
        base: u32,
        len: u32,
        vtbls: Vec<u32>,
        quarantine: usize,
    ) -> Option<Slab> {
        let end = base.checked_add(len)? & !(CELL - 1);
        let base = base.checked_next_multiple_of(CELL)?;
        if end < base {
            return None;
        }
        Some(Slab {
            base,
            end,
            next: base,
            free: Default::default(),
            quarantine: VecDeque::new(),
            quarantine_len: quarantine,
            vtbls,
        })
    }

    /// Whether vtbl is one of ours (an app object passed in is accepted only then).
    pub fn is_ours(&self, vtbl: u32) -> bool {
        vtbl != 0 && self.vtbls.contains(&vtbl)
    }

    fn take(&mut self, cells: u32) -> Option<u32> {
        if let Some(a) = self.free[cells as usize].pop() {
            return Some(a);
        }
        let a = self.next;
        let n = a.checked_add(cells * CELL)?;
        if n > self.end {
            return None;
        }
        self.next = n;
        Some(a)
    }

    /// Room for one object of kind: its faces and count cell. Write them with [Slab::write] once
    /// the handle exists. None when the slab is full (E_OUTOFMEMORY).
    pub fn reserve(&mut self, g: &impl Guest, kind: Kind) -> Option<Faces> {
        let n = faces(kind).len() as u32;
        let cells = n + 1;
        assert!(cells as usize <= MAX_CELLS, "{kind:?} has too many faces");
        let first = self.take(cells)?;
        Some(Faces {
            first,
            n,
            count: g.host(first + n * CELL),
        })
    }

    /// A lock word (one cell, zero), for a new device or factory: (guest address, host address).
    pub fn lock_word(&mut self, g: &impl Guest) -> Option<(u32, u64)> {
        let a = self.take(1)?;
        g.write(a, &[0; CELL as usize]).ok()?;
        Some((a, g.host(a)))
    }

    /// Write f's faces for handle h and set the public count to count. Err when the slab itself
    /// faults (the i686 side released it: the creation fails with E_OUTOFMEMORY).
    pub fn write(
        &self,
        g: &impl Guest,
        f: &Faces,
        kind: Kind,
        h: Handle,
        count: u32,
    ) -> Result<(), Fault> {
        let count_addr = f.first + f.n * CELL;
        let mut cell = [0u8; CELL as usize];
        cell[..4].copy_from_slice(&count.to_le_bytes());
        g.write(count_addr, &cell)?;
        self.write_faces(g, f, kind, h, count_addr)
    }

    /// Write f's faces for h with their count field naming count_addr (another object's count
    /// word for a D3D9 texture level, which shares its texture's count); f's own count cell is
    /// left as it is.
    pub fn write_faces(
        &self,
        g: &impl Guest,
        f: &Faces,
        kind: Kind,
        h: Handle,
        count_addr: u32,
    ) -> Result<(), Fault> {
        for (i, def) in faces(kind).iter().enumerate() {
            let face = Face32 {
                vtbl: self.vtbls.get(def.vtable as usize).copied().unwrap_or(0),
                count: count_addr,
                handle: h.0,
                kind: face_flags::NATIVE | u32::from(def.vtable) << 16,
            };
            let mut b = [0u8; 16];
            for (j, w) in [face.vtbl, face.count, face.handle, face.kind]
                .iter()
                .enumerate()
            {
                b[4 * j..4 * j + 4].copy_from_slice(&w.to_le_bytes());
            }
            g.write(f.first + i as u32 * CELL, &b)?;
        }
        Ok(())
    }

    /// The object behind f is destroyed: mark its faces DEAD and quarantine its cells.
    pub fn release(&mut self, g: &impl Guest, f: &Faces) {
        if f.first == 0 {
            return;
        }
        for i in 0..f.n {
            let kind_at = f.first + i * CELL + 12;
            if let Ok(k) = g.read_u32(kind_at) {
                let _ = g.write_u32(kind_at, k | face_flags::DEAD);
            }
        }
        self.quarantine.push_back((f.first, f.n + 1));
        while self.quarantine.len() > self.quarantine_len {
            let Some((a, cells)) = self.quarantine.pop_front() else {
                break;
            };
            self.free[cells as usize].push(a);
        }
    }

    /// Cells used (bump pointer), for tests and the census.
    pub fn used(&self) -> u32 {
        (self.next - self.base) / CELL
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faces::vtable_index;
    use crate::guest::Arena;

    #[test]
    fn faces_are_written_with_their_vtables_and_one_count_word() {
        let g = Arena::new(0x10_0000, 0x1000);
        let dir: Vec<u32> = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
        let mut s = Slab::new(0x10_0008, 0x400, dir).unwrap();
        let f = s.reserve(&g, Kind::Texture2D).unwrap();
        assert_eq!((f.first, f.n), (0x10_0010, 3), "aligned up to a cell");
        let h = Handle::new(5, 2);
        s.write(&g, &f, Kind::Texture2D, h, 1).unwrap();
        let count = 0x10_0010 + 3 * 16;
        for i in 0..3u32 {
            let at = 0x10_0010 + 16 * i;
            let vt = faces(Kind::Texture2D)[i as usize].vtable;
            assert_eq!(g.peek_u32(at), 0x7000_0000 + 4 * u32::from(vt));
            assert_eq!(g.peek_u32(at + 4), count, "one shared count word");
            assert_eq!(g.peek_u32(at + 8), h.0);
            assert_eq!(
                g.peek_u32(at + 12),
                face_flags::NATIVE | u32::from(vt) << 16
            );
        }
        assert_eq!(g.peek_u32(count), 1);
        assert_eq!(f.count, g.host(count));
        assert!(s.is_ours(0x7000_0000 + 4 * u32::from(vtable_index("ID3D11Texture2D1").unwrap())));
        assert!(!s.is_ours(0x6000_0000));
        assert!(!s.is_ours(0));
    }

    #[test]
    fn freed_cells_are_dead_and_quarantined() {
        let g = Arena::new(0x10_0000, 0x1000);
        let mut s = Slab::with_quarantine(0x10_0000, 0x1000, vec![1; 200], 2).unwrap();
        let a = s.reserve(&g, Kind::Buffer).unwrap();
        s.write(&g, &a, Kind::Buffer, Handle::new(1, 0), 1).unwrap();
        s.release(&g, &a);
        assert_ne!(g.peek_u32(a.first + 12) & face_flags::DEAD, 0);
        let b = s.reserve(&g, Kind::Buffer).unwrap();
        let c = s.reserve(&g, Kind::Buffer).unwrap();
        assert_ne!(b.first, a.first);
        s.release(&g, &b);
        s.release(&g, &c);
        let d = s.reserve(&g, Kind::Buffer).unwrap();
        assert_eq!(d.first, a.first, "a's cells come back after 2 later frees");
    }

    #[test]
    fn a_full_slab_refuses() {
        let g = Arena::new(0x10_0000, 0x1000);
        let mut s = Slab::new(0x10_0000, 0x40, vec![]).unwrap();
        assert!(s.reserve(&g, Kind::Buffer).is_some(), "3 cells of 4");
        assert!(s.reserve(&g, Kind::Buffer).is_none());
        assert!(s.lock_word(&g).is_some());
        assert!(s.lock_word(&g).is_none());
        assert!(Slab::new(u32::MAX - 4, 0x40, vec![]).is_none(), "no wrap");
    }
}
