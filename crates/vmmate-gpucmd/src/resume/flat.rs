//! The tracker's stores (`VMMATE_GPU_DRAWCOST` `er1flat`): [`Store`] names the id maps
//! and the binding table of one tracker. [`Tree`] keeps them in B-trees (the kill switch's path);
//! [`Flat`] keeps the bindings as one array of slots per table with a mask of the bound slots, and
//! the id maps as open-addressing hash maps, so a binding is one store and a lookup a probe or two
//! instead of a B-tree descent. Both hold the same entries and walk the bindings in the same order
//! (table, then slot), so every decision is the same (tests: `flat_matches_tree`).

use super::{STALE, Table};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

/// The id maps and the binding table of one tracker.
pub(super) trait Store: Default {
    type Map<V: Copy>: IdMap<V>;
    type Bound: Bindings;
}

#[derive(Default)]
pub(super) struct Tree;

impl Store for Tree {
    type Map<V: Copy> = BTreeMap<u32, V>;
    type Bound = BTreeMap<(Table, u32), u32>;
}

#[derive(Default)]
pub(super) struct Flat;

impl Store for Flat {
    type Map<V: Copy> = HashMap<V>;
    type Bound = FlatBound;
}

/// A map from producer ids.
pub(super) trait IdMap<V: Copy>: Default {
    fn get(&self, k: u32) -> Option<V>;
    /// The value `k` had before.
    fn insert(&mut self, k: u32, v: V) -> Option<V>;
    fn remove(&mut self, k: u32) -> Option<V>;
    fn contains(&self, k: u32) -> bool {
        self.get(k).is_some()
    }
    /// Sets the map's hash seed, rehashing any existing entries (a no-op for ordered maps).
    fn seed(&mut self, _seed: u64) {}
}

/// The bound ids by table and slot (slots below [`Table::MAX_SLOT`]; 0 is never bound).
pub(super) trait Bindings: Default {
    fn get(&self, t: Table, slot: u32) -> Option<u32>;
    /// Binds `id` (0 unbinds); the id bound before.
    fn set(&mut self, t: Table, slot: u32, id: u32) -> Option<u32>;
    /// Every binding's table and id, by table then slot.
    fn iter(&self) -> impl Iterator<Item = (Table, u32)> + '_;
    /// Table `t`'s bound ids, by slot.
    fn table(&self, t: Table) -> impl Iterator<Item = u32> + '_;
    /// Unbinds every table that is pass state ([`Table::pass_state`]).
    fn new_pass(&mut self);
    /// Unbinds only `Table::Attachment` (used at `BeginPass` under `Ext::PersistPass`).
    fn clear_attachments(&mut self);
    /// The bindings of `id` go [`STALE`].
    fn stale(&mut self, id: u32);
}

impl<V: Copy> IdMap<V> for BTreeMap<u32, V> {
    fn get(&self, k: u32) -> Option<V> {
        BTreeMap::get(self, &k).copied()
    }

    fn insert(&mut self, k: u32, v: V) -> Option<V> {
        BTreeMap::insert(self, k, v)
    }

    fn remove(&mut self, k: u32) -> Option<V> {
        BTreeMap::remove(self, &k)
    }
}

impl Bindings for BTreeMap<(Table, u32), u32> {
    fn get(&self, t: Table, slot: u32) -> Option<u32> {
        BTreeMap::get(self, &(t, slot)).copied()
    }

    fn set(&mut self, t: Table, slot: u32, id: u32) -> Option<u32> {
        if id == 0 {
            BTreeMap::remove(self, &(t, slot))
        } else {
            BTreeMap::insert(self, (t, slot), id)
        }
    }

    fn iter(&self) -> impl Iterator<Item = (Table, u32)> + '_ {
        BTreeMap::iter(self).map(|(&(t, _), &id)| (t, id))
    }

    fn table(&self, t: Table) -> impl Iterator<Item = u32> + '_ {
        BTreeMap::iter(self)
            .filter(move |((x, _), _)| *x == t)
            .map(|(_, &id)| id)
    }

    fn new_pass(&mut self) {
        self.retain(|(t, _), _| !t.pass_state());
    }

    fn clear_attachments(&mut self) {
        self.retain(|(t, _), _| *t != Table::Attachment);
    }

    fn stale(&mut self, id: u32) {
        for v in self.values_mut().filter(|v| **v == id) {
            *v = STALE;
        }
    }
}

/// Default Fibonacci multiplier for [`HashMap`] (deterministic until [`IdMap::seed`] is called).
const FIB_MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// Derives an odd multiplier from `seed` through the SplitMix64 finaliser so seeds with zero upper
/// bits still spread small ids across buckets.
fn seed_mul(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    z | 1
}

/// An open-addressing map from ids: linear probing, at most 3/4 full, removal by backward shift
/// (no tombstones).
pub(super) struct HashMap<V> {
    /// A power of two long (or empty).
    slots: Vec<Option<(u32, V)>>,
    len: usize,
    /// 64 minus log2 of the slot count (Fibonacci hashing takes the product's top bits).
    shift: u32,
    /// Odd multiplier for multiplicative hashing (default [`FIB_MUL`], seeded by [`IdMap::seed`]).
    mul: u64,
}

impl<V> Default for HashMap<V> {
    fn default() -> HashMap<V> {
        HashMap {
            slots: Vec::new(),
            len: 0,
            shift: 64,
            mul: FIB_MUL,
        }
    }
}

impl<V: Copy> HashMap<V> {
    fn home(&self, k: u32) -> usize {
        (u64::from(k).wrapping_mul(self.mul) >> self.shift) as usize
    }

    /// The slot holding `k` (Ok), or the empty slot that ends its probe (Err); `slots` is not
    /// empty.
    fn find(&self, k: u32) -> Result<usize, usize> {
        let mask = self.slots.len() - 1;
        let mut i = self.home(k);
        loop {
            match self.slots[i] {
                None => return Err(i),
                Some((x, _)) if x == k => return Ok(i),
                Some(_) => i = (i + 1) & mask,
            }
        }
    }

    fn rehash(&mut self, n: usize) {
        debug_assert!(n.is_power_of_two() && n > self.len);
        let old = core::mem::replace(&mut self.slots, vec![None; n]);
        self.shift = 64 - n.trailing_zeros();
        for (k, v) in old.into_iter().flatten() {
            if let Err(i) = self.find(k) {
                self.slots[i] = Some((k, v));
            }
        }
    }

    fn grow(&mut self) {
        self.rehash((self.slots.len() * 2).max(16));
    }
}

impl<V: Copy> IdMap<V> for HashMap<V> {
    fn get(&self, k: u32) -> Option<V> {
        if self.len == 0 {
            return None;
        }
        let i = self.find(k).ok()?;
        self.slots[i].map(|(_, v)| v)
    }

    fn insert(&mut self, k: u32, v: V) -> Option<V> {
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        match self.find(k) {
            Ok(i) => self.slots[i].replace((k, v)).map(|(_, old)| old),
            Err(i) => {
                self.slots[i] = Some((k, v));
                self.len += 1;
                None
            }
        }
    }

    fn remove(&mut self, k: u32) -> Option<V> {
        if self.len == 0 {
            return None;
        }
        let mut hole = self.find(k).ok()?;
        let (_, v) = self.slots[hole].take()?;
        self.len -= 1;
        let mask = self.slots.len() - 1;
        let mut j = hole;
        loop {
            j = (j + 1) & mask;
            let Some((x, _)) = self.slots[j] else {
                return Some(v);
            };
            // x moves into the hole when its probe from home passed through it
            if (j.wrapping_sub(self.home(x)) & mask) >= (j.wrapping_sub(hole) & mask) {
                self.slots[hole] = self.slots[j].take();
                hole = j;
            }
        }
    }

    fn seed(&mut self, seed: u64) {
        self.mul = seed_mul(seed);
        if self.len != 0 {
            self.rehash(self.slots.len());
        }
    }
}

/// Graphics binding tables: SRVs of stages 0-4, constant buffers of stages 0-4, then vertex,
/// index, UAV, stream-output and attachment (`Table`'s order).
const TABLES: usize = 15;
const SLOTS: usize = Table::MAX_SLOT as usize;
const WORDS: usize = SLOTS / 64;

const ORDER: [Table; TABLES] = [
    Table::Srv(0),
    Table::Srv(1),
    Table::Srv(2),
    Table::Srv(3),
    Table::Srv(4),
    Table::Cb(0),
    Table::Cb(1),
    Table::Cb(2),
    Table::Cb(3),
    Table::Cb(4),
    Table::Vertex,
    Table::Index,
    Table::Uav,
    Table::StreamOut,
    Table::Attachment,
];

/// `t`'s place in [`ORDER`] (stages come from `graphics`: 0-4).
fn index(t: Table) -> usize {
    match t {
        Table::Srv(s) => {
            debug_assert!(s < 5, "Srv stage out of graphics range: {s}");
            usize::from(s)
        }
        Table::Cb(s) => {
            debug_assert!(s < 5, "Cb stage out of graphics range: {s}");
            5 + usize::from(s)
        }
        Table::Vertex => 10,
        Table::Index => 11,
        Table::Uav => 12,
        Table::StreamOut => 13,
        Table::Attachment => 14,
    }
}

/// The bindings as `TABLES` arrays of `SLOTS` ids (0 unbound), with a mask of the bound slots
/// per table.
pub(super) struct FlatBound {
    ids: Vec<u32>,
    bound: Box<[[u64; WORDS]; TABLES]>,
}

impl Default for FlatBound {
    fn default() -> FlatBound {
        FlatBound {
            ids: vec![0; TABLES * SLOTS],
            bound: Box::new([[0; WORDS]; TABLES]),
        }
    }
}

/// The set bits of a word, lowest first.
struct Bits(u64);

impl Iterator for Bits {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let b = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(b)
    }
}

impl FlatBound {
    /// Table `ti`'s bound slots, ascending, as indexes into `ids`.
    fn slots(&self, ti: usize) -> impl Iterator<Item = usize> + '_ {
        self.bound[ti]
            .iter()
            .enumerate()
            .flat_map(move |(w, &m)| Bits(m).map(move |b| ti * SLOTS + w * 64 + b))
    }
}

impl Bindings for FlatBound {
    fn get(&self, t: Table, slot: u32) -> Option<u32> {
        if slot >= Table::MAX_SLOT {
            return None;
        }
        let id = self.ids[index(t) * SLOTS + slot as usize];
        (id != 0).then_some(id)
    }

    fn set(&mut self, t: Table, slot: u32, id: u32) -> Option<u32> {
        if slot >= Table::MAX_SLOT {
            return None;
        }
        let (ti, s) = (index(t), slot as usize);
        let was = core::mem::replace(&mut self.ids[ti * SLOTS + s], id);
        let (word, bit) = (&mut self.bound[ti][s / 64], 1u64 << (s % 64));
        if id == 0 {
            *word &= !bit;
        } else {
            *word |= bit;
        }
        (was != 0).then_some(was)
    }

    fn iter(&self) -> impl Iterator<Item = (Table, u32)> + '_ {
        ORDER
            .iter()
            .enumerate()
            .flat_map(move |(ti, &t)| self.slots(ti).map(move |i| (t, self.ids[i])))
    }

    fn table(&self, t: Table) -> impl Iterator<Item = u32> + '_ {
        self.slots(index(t)).map(move |i| self.ids[i])
    }

    fn new_pass(&mut self) {
        let FlatBound { ids, bound } = self;
        for (ti, (t, words)) in ORDER.iter().zip(bound.iter_mut()).enumerate() {
            if !t.pass_state() {
                continue;
            }
            for (w, m) in words.iter_mut().enumerate() {
                for b in Bits(core::mem::take(m)) {
                    ids[ti * SLOTS + w * 64 + b] = 0;
                }
            }
        }
    }

    fn clear_attachments(&mut self) {
        let FlatBound { ids, bound } = self;
        let ti = index(Table::Attachment);
        for (w, m) in bound[ti].iter_mut().enumerate() {
            for b in Bits(core::mem::take(m)) {
                ids[ti * SLOTS + w * 64 + b] = 0;
            }
        }
    }

    fn stale(&mut self, id: u32) {
        let FlatBound { ids, bound } = self;
        for (ti, words) in bound.iter().enumerate() {
            for (w, &m) in words.iter().enumerate() {
                for b in Bits(m) {
                    let v = &mut ids[ti * SLOTS + w * 64 + b];
                    if *v == id {
                        *v = STALE;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng() -> impl FnMut(u32) -> u32 {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        move |n| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(n)) as u32
        }
    }

    #[test]
    fn order_is_the_tables_order() {
        for (i, t) in ORDER.iter().enumerate() {
            assert_eq!(index(*t), i);
            if i > 0 {
                assert!(ORDER[i - 1] < *t);
            }
        }
    }

    /// The hash map holds what a B-tree holds through random inserts and removes of small,
    /// clustered and huge ids (growth, long probes, backward shifts across the wrap), both with
    /// the default multiplier and with random seeds.
    #[test]
    fn hash_map_matches_btree() {
        let mut next = rng();
        let mut run = |rounds: usize, seed: Option<u64>| {
            for round in 0..rounds {
                let (mut h, mut b) = (HashMap::<u32>::default(), BTreeMap::<u32, u32>::default());
                if let Some(s) = seed {
                    h.seed(s);
                    b.seed(s);
                }
                let span = [8, 64, 4096][round % 3];
                for step in 0..4000 {
                    let k = match next(4) {
                        0 => u32::MAX - next(span),
                        1 => next(span) << 16,
                        _ => next(span),
                    };
                    let ctx = alloc::format!("seed {seed:?} round {round} step {step} key {k}");
                    if next(3) == 0 {
                        assert_eq!(IdMap::remove(&mut h, k), IdMap::remove(&mut b, k), "{ctx}");
                    } else {
                        let v = next(1000);
                        assert_eq!(
                            IdMap::insert(&mut h, k, v),
                            IdMap::insert(&mut b, k, v),
                            "{ctx}"
                        );
                    }
                    assert_eq!(h.len, b.len(), "{ctx}");
                    if step % 64 == 0 {
                        for (&k, &v) in &b {
                            assert_eq!(IdMap::get(&h, k), Some(v), "{ctx}");
                        }
                        let live = h.slots.iter().flatten().count();
                        assert_eq!(live, b.len(), "{ctx}");
                    }
                    assert_eq!(IdMap::get(&h, k), IdMap::get(&b, k), "{ctx}");
                }
            }
        };
        run(40, None);
        for seed in [
            0u64,
            1,
            0x1234_5678_9abc_def0,
            0xd1b5_4a32_d192_ed03,
            u64::MAX - 1,
        ] {
            run(6, Some(seed));
        }
    }

    /// The flat bindings hold and walk what the B-tree holds, through random binds, unbinds,
    /// passes and stale ids.
    #[test]
    fn flat_bindings_match_btree() {
        let mut next = rng();
        for round in 0..50 {
            let (mut f, mut b) = (
                FlatBound::default(),
                BTreeMap::<(Table, u32), u32>::default(),
            );
            for step in 0..2000 {
                let t = ORDER[next(TABLES as u32) as usize];
                let slot = [next(4), next(Table::MAX_SLOT)][next(2) as usize];
                let id = [0, 1 + next(6), u32::MAX - 1][next(3) as usize];
                let ctx = alloc::format!("round {round} step {step}");
                match next(40) {
                    0 => {
                        f.new_pass();
                        b.new_pass();
                    }
                    1 | 2 => {
                        f.stale(id);
                        b.stale(id);
                    }
                    _ => assert_eq!(f.set(t, slot, id), b.set(t, slot, id), "{ctx}"),
                }
                assert_eq!(f.get(t, slot), Bindings::get(&b, t, slot), "{ctx}");
                assert!(Bindings::iter(&f).eq(Bindings::iter(&b)), "{ctx}");
                assert!(f.table(t).eq(b.table(t)), "{ctx}");
            }
        }
    }

    /// Seeding a map that already holds entries rehashes them in place: every existing entry stays
    /// findable and subsequent inserts and removes match a B-tree.
    #[test]
    fn seed_rehashes_non_empty_map() {
        let mut next = rng();
        let seeds = [0u64, 1, 1 << 20, 0x1234_5678_9abc_def0, u64::MAX];
        for (round, &span) in [8u32, 64, 512, 4096].iter().enumerate() {
            let (mut h, mut b) = (HashMap::<u32>::default(), BTreeMap::<u32, u32>::default());
            for (phase, &s) in seeds.iter().enumerate() {
                for step in 0..400 {
                    let k = match next(4) {
                        0 => u32::MAX - next(span),
                        1 => next(span) << 16,
                        _ => next(span),
                    };
                    let ctx = alloc::format!("round {round} phase {phase} step {step} key {k}");
                    if next(3) == 0 {
                        assert_eq!(IdMap::remove(&mut h, k), IdMap::remove(&mut b, k), "{ctx}");
                    } else {
                        let v = next(1000);
                        assert_eq!(
                            IdMap::insert(&mut h, k, v),
                            IdMap::insert(&mut b, k, v),
                            "{ctx}"
                        );
                    }
                    assert_eq!(h.len, b.len(), "{ctx}");
                    assert_eq!(IdMap::get(&h, k), IdMap::get(&b, k), "{ctx}");
                }
                if h.len == 0 {
                    IdMap::insert(&mut h, 1, 42);
                    IdMap::insert(&mut b, 1, 42);
                }
                let slots_before = h.slots.len();
                h.seed(s);
                b.seed(s);
                assert_eq!(h.slots.len(), slots_before);
                assert_eq!(h.len, b.len());
                assert_eq!(h.slots.iter().flatten().count(), b.len());
                for (&k, &v) in &b {
                    assert_eq!(
                        IdMap::get(&h, k),
                        Some(v),
                        "lost key {k} after seed {s:#x} in round {round} phase {phase}"
                    );
                }
            }
            for step in 0..400 {
                let k = match next(4) {
                    0 => u32::MAX - next(span),
                    1 => next(span) << 16,
                    _ => next(span),
                };
                let ctx = alloc::format!("round {round} post step {step} key {k}");
                if next(3) == 0 {
                    assert_eq!(IdMap::remove(&mut h, k), IdMap::remove(&mut b, k), "{ctx}");
                } else {
                    let v = next(1000);
                    assert_eq!(
                        IdMap::insert(&mut h, k, v),
                        IdMap::insert(&mut b, k, v),
                        "{ctx}"
                    );
                }
                assert_eq!(h.len, b.len(), "{ctx}");
                assert_eq!(IdMap::get(&h, k), IdMap::get(&b, k), "{ctx}");
            }
            let keys: Vec<u32> = b.keys().copied().collect();
            for k in keys {
                assert_eq!(IdMap::remove(&mut h, k), IdMap::remove(&mut b, k));
            }
            assert_eq!(h.len, 0);
            h.seed(0xdead_beef);
            assert_eq!(IdMap::insert(&mut h, 7, 99), None);
            assert_eq!(IdMap::get(&h, 7), Some(99));
        }
    }

    /// Seeds with zero upper bits still spread small ids across buckets (SplitMix64 finaliser
    /// before taking the top bits).
    #[test]
    fn low_bit_seeds_spread_small_ids() {
        assert_eq!(HashMap::<u32>::default().mul, FIB_MUL);
        for seed in [0u64, 1, 1 << 20] {
            let mut h = HashMap::<u32>::default();
            h.seed(seed);
            for k in 0..64u32 {
                assert_eq!(IdMap::insert(&mut h, k, k), None);
            }
            let mut seen = vec![false; h.slots.len()];
            for k in 0..64u32 {
                seen[h.home(k)] = true;
                assert_eq!(IdMap::get(&h, k), Some(k));
            }
            let distinct = seen.into_iter().filter(|&b| b).count();
            assert!(
                distinct > 1,
                "seed {seed:#x} mapped 0..64 to only {distinct} bucket(s)"
            );
            assert!(
                h.slots[..64].iter().any(Option::is_none),
                "seed {seed:#x} packed 0..64 into one contiguous run at slot 0"
            );
        }
    }
}
