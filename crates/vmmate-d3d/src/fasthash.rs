//! A cheap hasher for maps keyed by VMMate's own object ids and small state keys.
//!
//! std's default SipHash-1-3 works on 64-bit words: in the 32-bit DLL every rotate and shift
//! is a SHLD/SHRD pair (about 32 per hash), and the recorder looked up the inline constant
//! buffer map for each of 42 binding slots per draw. Under the native engine's x86-32
//! emulator those instructions go through its interpreter: about 1,300 per draw, most of a
//! 37 us draw call. The keys here are ids we hand out ourselves, so there
//! is nothing to defend against; this hasher mixes 32-bit words with two multiplies and
//! produces the 64-bit result without any 64-bit shift.

use std::hash::{BuildHasherDefault, Hasher};

/// Two 32-bit multiplicative lanes.
#[derive(Clone, Copy, Default)]
pub struct FastHasher(u32, u32);

impl FastHasher {
    #[inline]
    fn word(&mut self, w: u32) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x9e37_79b9);
        self.1 = (self.1 ^ w).wrapping_mul(0x85eb_ca6b).rotate_left(13);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // hashbrown takes its control byte from the top bits and the bucket from the low ones
        // (murmur3's 32-bit finalizer on the low word: 32-bit shifts only)
        let mut l = self.1 ^ self.0.rotate_left(16);
        l ^= l >> 16;
        l = l.wrapping_mul(0x85eb_ca6b);
        l ^= l >> 13;
        l = l.wrapping_mul(0xc2b2_ae35);
        l ^= l >> 16;
        (u64::from(self.0 ^ l) << 32) | u64::from(l)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, r) = bytes.as_chunks::<4>();
        for w in words {
            self.word(u32::from_le_bytes(*w));
        }
        if !r.is_empty() {
            let mut b = [0u8; 4];
            b[..r.len()].copy_from_slice(r);
            self.word(u32::from_le_bytes(b) ^ ((r.len() as u32) << 24));
        }
    }

    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.word(u32::from(n));
    }

    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.word(u32::from(n));
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.word(n);
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.word(n as u32);
        self.word((n >> 32) as u32);
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

pub type FastBuild = BuildHasherDefault<FastHasher>;
pub type FastMap<K, V> = std::collections::HashMap<K, V, FastBuild>;
pub type FastSet<K> = std::collections::HashSet<K, FastBuild>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_work_and_ids_spread() {
        let mut m: FastMap<u32, u32> = FastMap::default();
        for i in 0..10_000u32 {
            m.insert(i, i * 2);
        }
        assert!((0..10_000u32).all(|i| m[&i] == i * 2));
        let mut s: FastSet<(u32, u32)> = FastSet::default();
        s.insert((1, 2));
        assert!(s.contains(&(1, 2)) && !s.contains(&(2, 1)));
        // sequential ids land in different buckets of a small table (low bits differ)
        let low: std::collections::HashSet<u64> = (1..=64u32)
            .map(|i| {
                let mut h = FastHasher::default();
                h.write_u32(i);
                h.finish() & 63
            })
            .collect();
        assert!(low.len() > 32, "{}", low.len());
    }
}
