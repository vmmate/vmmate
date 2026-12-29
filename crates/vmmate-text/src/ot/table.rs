// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
//! A GSUB or GPOS table: the raw bytes plus its lookups, each compiled on first use.

use std::sync::OnceLock;

use super::layout::{Budget, Rd, SCANS_PER_OP, Shared, take_ops};

/// One layout table (GSUB or GPOS) with lazily compiled lookups of type `L`.
///
/// Wine reads `Lookup[index]` for any WORD index, inside LookupCount or not. Lookup indices
/// whose offset word lies inside the table get a cache cell each: inside LookupCount in
/// `lookups`, past it in `overflow` (made on first use; such an index was compiled
/// again at every application). Every index whose word lies past the table's end reads offset
/// 0, so they share one cell, `zero` (a 4-byte table declaring 65535 lookups allocates no
/// 65535 cells).
pub(crate) struct Table<L> {
    pub data: Box<[u8]>,
    /// Absolute offset of the LookupList.
    pub lookup_list: i64,
    lookups: Box<[OnceLock<L>]>,
    /// Lookup indices whose offset word lies in the table (at most 65536).
    words: usize,
    overflow: OnceLock<Option<Box<[OnceLock<L>]>>>,
    zero: OnceLock<L>,
    pub budget: Budget,
    /// Coverage/ClassDef tables compiled so far, by offset.
    pub shared: Shared,
}

impl<L> Table<L> {
    /// Compiles every lookup inside LookupCount; (lookups, compile bytes left) (tests).
    #[cfg(test)]
    pub fn compile_all(&self, compile: impl Fn(&Self, i64) -> L) -> (usize, i64) {
        for i in 0..self.lookups.len() {
            let _ = self.lookup_ref(i as u32, &compile);
        }
        (self.lookups.len(), self.budget.left())
    }

    pub fn new(data: Vec<u8>) -> Self {
        let rd = Rd(&data);
        let lookup_list = i64::from(rd.u16(8));
        let words = rd.fit(lookup_list + 2, usize::from(u16::MAX) + 1, 2);
        let n = usize::from(rd.u16(lookup_list)).min(words);
        let budget = Budget::new(data.len());
        // allocated whatever the allowance says (at most one per two table bytes): counted
        let _ = budget.take(n * size_of::<OnceLock<L>>());
        Self {
            lookup_list,
            lookups: (0..n).map(|_| OnceLock::new()).collect(),
            words,
            overflow: OnceLock::new(),
            zero: OnceLock::new(),
            budget,
            shared: Shared::default(),
            data: data.into_boxed_slice(),
        }
    }

    #[inline]
    pub fn rd(&self) -> Rd<'_> {
        Rd(&self.data)
    }

    /// Absolute offset of lookup `index` (`lookup->Lookup[index]`, read even past LookupCount
    /// like Wine).
    #[inline]
    pub fn lookup_offset(&self, index: u32) -> i64 {
        self.lookup_list + i64::from(self.rd().u16(self.lookup_list + 2 + 2 * i64::from(index)))
    }

    /// The lookup type with Wine's extension resolution (`ext` is 7 for GSUB, 9 for GPOS): an
    /// extension lookup takes its type from the first subtable when that is format 1.
    pub fn lookup_type(&self, look: i64, ext: u16) -> u16 {
        let rd = self.rd();
        let ty = rd.u16(look);
        if ty == ext && rd.u16(look + 4) != 0 {
            let e = look + i64::from(rd.u16(look + 6));
            if rd.u16(e) == 1 {
                return rd.u16(e + 2);
            }
        }
        ty
    }

    /// Absolute offsets of the subtables of the lookup at `look` (`GSUB_get_subtable`).
    pub fn subtables(&self, look: i64, ext: u16) -> impl Iterator<Item = i64> + '_ {
        let rd = self.rd();
        let ext_lookup = rd.u16(look) == ext;
        let n = rd.u16(look + 4);
        (0..i64::from(n)).map(move |j| {
            let mut off = i64::from(rd.u16(look + 6 + 2 * j));
            if ext_lookup {
                let e = look + off;
                if rd.u16(e) == 1 {
                    off += i64::from(rd.u32(e + 4));
                }
            }
            look + off
        })
    }

    /// The cache cell of lookup `index` (inside LookupCount, or an overflow cell); None when
    /// the overflow cells did not fit the compile allowance or `index` is past any WORD index.
    fn cell(&self, index: u32) -> Option<&OnceLock<L>> {
        let n = self.lookups.len();
        let i = index as usize;
        if i < n {
            return self.lookups.get(i);
        }
        if i > usize::from(u16::MAX) {
            return None;
        }
        if i >= self.words {
            return Some(&self.zero);
        }
        let cells = self
            .overflow
            .get_or_init(|| {
                let len = self.words - n;
                self.budget
                    .take(len * size_of::<OnceLock<L>>())
                    .then(|| (0..len).map(|_| OnceLock::new()).collect())
            })
            .as_deref()?;
        cells.get(i - n)
    }

    /// The cached compiled lookup `index` (None when it cannot be cached).
    #[inline]
    pub fn lookup_ref(&self, index: u32, compile: impl FnOnce(&Self, i64) -> L) -> Option<&L> {
        let cell = self.cell(index)?;
        Some(cell.get_or_init(|| compile(self, self.lookup_offset(index))))
    }

    /// Runs `f` on compiled lookup `index` (cached, unless the cache did not fit the compile
    /// allowance: then compiled for this call, its subtables charged to the operation budget).
    #[inline]
    pub fn with_lookup<R>(
        &self,
        index: u32,
        compile: impl FnOnce(&Self, i64) -> L,
        f: impl FnOnce(&L) -> R,
    ) -> R {
        let look = self.lookup_offset(index);
        match self.cell(index) {
            Some(cell) => {
                let l = cell.get_or_init(|| compile(self, look));
                // a table whose compile allowance ran out may have compiled this lookup short:
                // checked after the cell is ready (another thread may have compiled it while this
                // one waited, spending the allowance)
                self.budget.check_spent();
                f(l)
            }
            None => {
                self.budget.check_spent();
                take_ops(usize::from(self.rd().u16(look + 4)) / SCANS_PER_OP);
                f(&compile(self, look))
            }
        }
    }
}
