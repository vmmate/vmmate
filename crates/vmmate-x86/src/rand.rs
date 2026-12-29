//! RDRAND / RDSEED values (x86-avx.md §4.2).
//!
//! RDRAND: a per-thread ChaCha20 keystream (RFC 8439's block function, 20 rounds), keyed from
//! the OS entropy source (`getentropy`) and reseeded from it every [`REKEY_DRAWS`] draws.
//! - Each refill makes 9 blocks. The first becomes the next key (fast key erasure, as in
//!   Bernstein's and OpenBSD's arc4random), so the key in memory cannot recompute the values
//!   handed out before it. The other 8 blocks are the next 64 draws, and each word is erased
//!   once drawn.
//! - A fork child reseeds before its first draw (pthread_atfork), so parent and child never
//!   share a stream.
//!
//! Intel's DRNG is itself a CTR_DRBG reseeded from its entropy source; this is the same shape.
//! RDSEED: straight from `getentropy` (seed material, not a DRBG output, as the SDM says).
//! Both succeed (CF = 1) whenever the OS source answers. If getentropy fails where a draw needs
//! it (a first key, a rekey, every RDSEED), the draw fails as on hardware: CF = 0 with a zero
//! destination, and the next draw asks again; nothing aborts the process.
//!
//! Written from RFC 8439 §2.3.

use std::cell::Cell;
use std::sync::atomic::{Ordering, compiler_fence};

/// Draws between rekeys.
pub const REKEY_DRAWS: u32 = 1 << 16;
const BLOCKS: usize = 8;
const WORDS: usize = BLOCKS * 8;

fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// The ChaCha20 block function: key (8 words), block counter, nonce (3 words).
pub fn chacha20_block(key: &[u32; 8], counter: u32, nonce: &[u32; 3]) -> [u32; 16] {
    let mut init = [0u32; 16];
    init[..4].copy_from_slice(&[0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574]);
    init[4..12].copy_from_slice(key);
    init[12] = counter;
    init[13..].copy_from_slice(nonce);
    let mut s = init;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12);
        qr(&mut s, 1, 5, 9, 13);
        qr(&mut s, 2, 6, 10, 14);
        qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15);
        qr(&mut s, 1, 6, 11, 12);
        qr(&mut s, 2, 7, 8, 13);
        qr(&mut s, 3, 4, 9, 14);
    }
    for k in 0..16 {
        s[k] = s[k].wrapping_add(init[k]);
    }
    wipe(&mut init);
    s
}

/// Zero a copy of key material on the stack in a way the optimizer keeps (a plain store to a
/// value that is not read again is a dead store).
fn wipe<T: Copy + Default, const N: usize>(x: &mut [T; N]) {
    // SAFETY: a valid, aligned, exclusive reference.
    unsafe { std::ptr::write_volatile(x, [T::default(); N]) };
    compiler_fence(Ordering::SeqCst);
}

thread_local! {
    /// Tests: getentropy fails on this thread ([`fail_entropy`]).
    static FAIL: Cell<bool> = const { Cell::new(false) };
}

/// Tests: make getentropy fail on the calling thread (`true`) or work again (`false`).
#[doc(hidden)]
pub fn fail_entropy(on: bool) {
    FAIL.with(|f| f.set(on));
}

/// `n` bytes of OS entropy; false (and `buf` zeroed) if getentropy failed, which it does only
/// for a bad buffer, n > 256 or a broken OS source.
pub fn os_entropy(buf: &mut [u8]) -> bool {
    if FAIL.with(|f| f.get()) {
        buf.fill(0);
        return false;
    }
    for chunk in buf.chunks_mut(256) {
        // SAFETY: a valid writable buffer of at most 256 bytes.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            buf.fill(0);
            return false;
        }
    }
    true
}

struct Thread {
    key: Cell<[u32; 8]>,
    buf: [Cell<u64>; WORDS],
    /// Next unread word of `buf` (WORDS: empty).
    idx: Cell<usize>,
    /// Draws since the key was seeded (reseed at REKEY_DRAWS; u32::MAX: no key yet).
    drawn: Cell<u32>,
    /// This thread's refills (tests).
    refills: Cell<u64>,
}

thread_local! {
    static T: Thread = const {
        Thread {
            key: Cell::new([0; 8]),
            buf: [const { Cell::new(0) }; WORDS],
            idx: Cell::new(WORDS),
            drawn: Cell::new(u32::MAX),
            refills: Cell::new(0),
        }
    };
}

/// The calling thread's buffer refills so far (tests: one per 64 draws).
pub fn refills() -> u64 {
    T.with(|t| t.refills.get())
}

/// In a fork child (one thread: the forking one): reseed before the next draw.
extern "C" fn after_fork_child() {
    // (const-initialized thread-local Cells: no allocation, async-signal-safe enough here)
    let _ = T.try_with(|t| {
        t.drawn.set(u32::MAX);
        t.idx.set(WORDS);
        for c in &t.buf {
            c.set(0);
        }
    });
}

/// Refill the buffer; false (buffer left empty) when a key was due and getentropy failed.
fn refill(t: &Thread) -> bool {
    static ATFORK: std::sync::Once = std::sync::Once::new();
    ATFORK.call_once(|| {
        // SAFETY: registers a plain extern "C" fn for the child side only.
        unsafe { libc::pthread_atfork(None, None, Some(after_fork_child)) };
    });
    if t.drawn.get() >= REKEY_DRAWS {
        let mut b = [0u8; 32];
        if !os_entropy(&mut b) {
            return false;
        }
        let mut k = [0u32; 8];
        for (i, w) in k.iter_mut().enumerate() {
            *w = u32::from_le_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
        }
        t.key.set(k);
        t.drawn.set(0);
        wipe(&mut b);
        wipe(&mut k);
    }
    let mut key = t.key.get();
    // block 0: the next key (the current one is overwritten below); blocks 1..=8: the draws.
    // A key is used for 9 blocks only, so the counter (from 0 each time) never wraps.
    let mut next = chacha20_block(&key, 0, &[0, 0, 0]);
    let mut s = [0u32; 16];
    for blk in 0..BLOCKS {
        s = chacha20_block(&key, blk as u32 + 1, &[0, 0, 0]);
        for w in 0..8 {
            t.buf[blk * 8 + w].set(s[2 * w] as u64 | (s[2 * w + 1] as u64) << 32);
        }
    }
    t.key.set(core::array::from_fn(|i| next[i]));
    t.idx.set(0);
    t.refills.set(t.refills.get() + 1);
    // the old key, the new one and the last block must not stay on the stack (fast key
    // erasure: a later disclosure of this stack could recompute or read draws)
    wipe(&mut key);
    wipe(&mut next);
    wipe(&mut s);
    true
}

/// One RDRAND value (64 bits; narrower forms take the low bits); None when getentropy failed.
pub fn rdrand() -> Option<u64> {
    T.with(|t| {
        if t.idx.get() >= WORDS && !refill(t) {
            return None;
        }
        let i = t.idx.get();
        // erase what was handed out (a later memory disclosure cannot replay it)
        let v = t.buf[i].replace(0);
        t.idx.set(i + 1);
        t.drawn.set(t.drawn.get().saturating_add(1));
        Some(v)
    })
}

/// One RDSEED value; None when getentropy failed.
pub fn rdseed() -> Option<u64> {
    let mut b = [0u8; 8];
    os_entropy(&mut b).then(|| u64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8439 §2.3.2's test vector.
    #[test]
    fn chacha20_rfc8439_block() {
        let key: [u32; 8] = core::array::from_fn(|i| {
            u32::from_le_bytes([
                4 * i as u8,
                4 * i as u8 + 1,
                4 * i as u8 + 2,
                4 * i as u8 + 3,
            ])
        });
        let s = chacha20_block(&key, 1, &[0x0900_0000, 0x4a00_0000, 0]);
        assert_eq!(
            s,
            [
                0xe4e7_f110,
                0x1559_3bd1,
                0x1fdd_0f50,
                0xc471_20a3,
                0xc7f4_d1c7,
                0x0368_c033,
                0x9aaa_2204,
                0x4e6c_d4c3,
                0x4664_82d2,
                0x09aa_9f07,
                0x05d7_c214,
                0xa202_8bd9,
                0xd19c_12b5,
                0xb94e_16de,
                0xe883_d0cb,
                0x4e3c_50a2
            ]
        );
    }
}
